package main

import (
	"context"
	"crypto/rand"
	"crypto/subtle"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"time"
)

type config struct {
	backend, dir, origin, key, image, template string
	builds, internet                           bool
}

type service struct {
	config
	mu        sync.Mutex
	boxes     map[string]*box
	templates *templates
	volumes   *volumes
}

func randomID() string {
	var b [16]byte
	rand.Read(b[:])
	return hex.EncodeToString(b[:])
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}

func fail(w http.ResponseWriter, status int, code, message string) {
	writeJSON(w, status, map[string]string{"code": code, "error": message})
}

func decode(w http.ResponseWriter, r *http.Request, target any) bool {
	d := json.NewDecoder(http.MaxBytesReader(w, r.Body, 2<<20))
	if d.Decode(target) != nil || d.Decode(new(any)) != io.EOF {
		fail(w, 400, "invalid_request", "Expected a single JSON body up to 2 MiB")
		return false
	}
	return true
}

func newService(c config) (*service, error) {
	if len(c.key) < 24 {
		return nil, errors.New("set SANDPORT_KEY to a random secret of at least 24 characters")
	}
	if c.backend != "docker" && c.backend != "local" {
		return nil, errors.New("backend must be docker or local")
	}
	if c.backend == "local" && (c.builds || c.internet) {
		return nil, errors.New("local does not support builds or internet access")
	}
	u, err := url.Parse(c.origin)
	if err != nil || u.Hostname() == "" || (u.Scheme != "http" && u.Scheme != "https") || u.User != nil || u.Path != "" || u.RawQuery != "" || u.Fragment != "" {
		return nil, errors.New("origin must be an absolute HTTP(S) origin with no path")
	}
	if err := os.MkdirAll(c.dir, 0700); err != nil {
		return nil, err
	}
	info, err := os.Stat(c.dir)
	if err != nil || !info.IsDir() || info.Mode().Perm()&0077 != 0 {
		return nil, errors.New("data directory must be private (mode 0700)")
	}
	s := &service{config: c, boxes: make(map[string]*box)}
	if err = s.load(); err != nil {
		return nil, err
	}
	s.templates, err = newTemplates(filepath.Join(c.dir, "templates"), c.origin, c.builds)
	if err != nil {
		return nil, err
	}
	if c.backend == "local" {
		clear(s.templates.rows)
	}
	s.templates.preloaded = c.template
	s.templates.image = c.image
	var imageErr error
	if c.backend == "docker" {
		_, imageErr = docker("", "image", "inspect", "--format", "{{.Id}}", c.image)
	}
	if imageErr == nil {
		s.templates.rows[c.template] = templateRow{ID: c.template, Name: c.template, State: "ready", Created: time.Now().UTC()}
	}
	s.volumes, err = newVolumes(filepath.Join(c.dir, "volumes"), func(name string) bool {
		s.mu.Lock()
		defer s.mu.Unlock()
		return s.busy(name, false)
	})
	if err != nil {
		return nil, err
	}
	return s, nil
}

func (s *service) handler() http.Handler {
	api := http.NewServeMux()
	api.HandleFunc("POST /v1/sandboxes", s.create)
	api.HandleFunc("GET /v1/sandboxes", s.list)
	api.HandleFunc("GET /v1/sandboxes/{id}", s.manage)
	api.HandleFunc("PATCH /v1/sandboxes/{id}", s.manage)
	api.HandleFunc("DELETE /v1/sandboxes/{id}", s.manage)
	api.HandleFunc("POST /v1/sandboxes/{id}/{action}", s.manage)
	api.HandleFunc("DELETE /v1/sandboxes/{id}/expose/{port}", s.manage)
	api.HandleFunc("POST /v1/sandboxes/{id}/expose/revoke", s.manage)
	api.HandleFunc("POST /v1/sandboxes/{id}/exec", s.execute)
	for _, method := range []string{"GET", "PUT", "DELETE", "POST"} {
		api.HandleFunc(method+" /v1/sandboxes/{id}/files", s.files)
	}
	api.HandleFunc("/v1/sandboxes/{id}/files/{op}", s.files)
	api.HandleFunc("GET /v1/sandboxes/{id}/volumes", s.manage)
	api.HandleFunc("GET /v1/runtimes", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, 200, []string{s.backend})
	})
	api.HandleFunc("GET /v1/regions", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, 200, []map[string]any{{"region": "local", "label": "Local", "gpuAvailable": false, "api_url": s.origin}})
	})
	if s.backend == "docker" {
		s.templates.register(api)
		s.volumes.register(api)
	} else {
		api.HandleFunc("GET /v1/templates", s.templates.list)
		api.HandleFunc("GET /v1/templates/{id}", s.templates.detail)
	}
	api.HandleFunc("/", unsupported)
	root := http.NewServeMux()
	root.HandleFunc("GET /healthz", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, 200, map[string]string{"status": "ok", "backend": s.backend})
	})
	// Keep capability routes separate from the management API, even after path normalization.
	if s.backend == "docker" {
		root.Handle("PUT /upload/{id}", api)
		root.HandleFunc("/preview/{id}/{port}/{rest...}", s.preview)
		root.HandleFunc("/preview/{id}/{port}", s.preview)
	}
	root.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		if subtle.ConstantTimeCompare([]byte(r.Header.Get("Authorization")), []byte("Bearer "+s.key)) != 1 {
			fail(w, 401, "unauthorized", "A valid bearer token is required")
			return
		}
		w.Header().Set("Cache-Control", "no-store")
		api.ServeHTTP(w, r)
	})
	return root
}

func unsupported(w http.ResponseWriter, _ *http.Request) {
	fail(w, 501, "unsupported", "This operation is unavailable on this backend")
}

func main() {
	var c config
	var addr, cert, key string
	flag.StringVar(&addr, "listen", "127.0.0.1:8787", "HTTP listen address")
	flag.StringVar(&c.origin, "origin", "", "origin reachable by Kortix, including scheme")
	flag.StringVar(&c.dir, "data", "./sandport-data", "private persistent directory")
	flag.StringVar(&c.backend, "backend", "docker", "docker or local")
	flag.StringVar(&c.image, "image", "alpine:3.22", "preloaded Docker image for the default template")
	flag.StringVar(&c.template, "template", "default", "name of the preloaded template")
	flag.BoolVar(&c.builds, "builds", false, "allow authenticated Docker builds from trusted clients")
	flag.BoolVar(&c.internet, "internet", false, "allow sandbox outbound network access, including private networks")
	flag.StringVar(&cert, "tls-cert", "", "TLS certificate chain")
	flag.StringVar(&key, "tls-key", "", "TLS private key")
	flag.Parse()
	if flag.NArg() != 0 {
		log.Fatal("unexpected positional argument")
	}
	if (cert == "") != (key == "") {
		log.Fatal("set both TLS options")
	}
	host, _, err := net.SplitHostPort(addr)
	if err != nil {
		log.Fatal(err)
	}
	if c.origin == "" {
		if !net.ParseIP(host).IsLoopback() {
			log.Fatal("specify -origin for non-loopback listeners")
		}
		scheme := "http"
		if cert != "" {
			scheme = "https"
		}
		c.origin = scheme + "://" + addr
	}
	c.origin = strings.TrimSuffix(c.origin, "/")
	c.key = os.Getenv("SANDPORT_KEY")
	os.Unsetenv("SANDPORT_KEY")
	c.dir, err = filepath.Abs(c.dir)
	if err != nil {
		log.Fatal(err)
	}
	if err = os.MkdirAll(c.dir, 0700); err != nil {
		log.Fatal(err)
	}
	lock, err := os.Open(c.dir)
	if err != nil {
		log.Fatal(err)
	}
	defer lock.Close()
	if err = syscall.Flock(int(lock.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != nil {
		log.Fatal("data directory is locked: ", err)
	}
	s, err := newService(c)
	if err != nil {
		log.Fatal(err)
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	srv := &http.Server{Addr: addr, Handler: s.handler(), ReadHeaderTimeout: 10 * time.Second, IdleTimeout: 60 * time.Second}
	go s.reap(ctx)
	go func() {
		<-ctx.Done()
		_ = srv.Close()
	}()
	fmt.Printf("Sandport (%s) listening at %s\n", c.backend, addr)
	if cert != "" {
		err = srv.ListenAndServeTLS(cert, key)
	} else {
		err = srv.ListenAndServe()
	}
	if !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
}
