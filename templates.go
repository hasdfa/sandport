package main

import (
	"archive/tar"
	"compress/gzip"
	"context"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
)

type templateRow struct {
	ID         string    `json:"id"`
	Name       string    `json:"name"`
	State      string    `json:"state"`
	Entrypoint string    `json:"entrypoint,omitempty"`
	Created    time.Time `json:"created_at"`
	Logs       string    `json:"build_logs,omitempty"`
	CPU        int       `json:"default_cpu,omitempty"`
	RAM        int       `json:"default_ram_mb,omitempty"`
	Disk       int       `json:"default_disk_gb,omitempty"`
}

func (row templateRow) image() string {
	return "sandport-template:" + strings.TrimPrefix(row.ID, "tpl_")
}

type templateUpload struct {
	signature string
	file      *os.File
	timer     *time.Timer
}

type templates struct {
	dir, origin      string
	preloaded, image string
	enabled          bool
	mu               sync.Mutex
	rows             map[string]templateRow
	uploads          map[string]*templateUpload
	builds           chan struct{}
}

func newTemplates(dir, origin string, enabled bool) (*templates, error) {
	if err := os.MkdirAll(dir, 0700); err != nil {
		return nil, err
	}
	t := &templates{dir: dir, origin: origin, enabled: enabled, rows: make(map[string]templateRow),
		uploads: make(map[string]*templateUpload), builds: make(chan struct{}, 2)}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return nil, err
	}
	valid := regexp.MustCompile(`^tpl_[0-9a-f]{32}\.json$`)
	for _, entry := range entries {
		if !valid.MatchString(entry.Name()) {
			continue
		}
		data, err := os.ReadFile(filepath.Join(dir, entry.Name()))
		if err != nil {
			return nil, err
		}
		var row templateRow
		if json.Unmarshal(data, &row) != nil || row.ID+".json" != entry.Name() {
			return nil, fmt.Errorf("invalid template record %s", entry.Name())
		}
		if row.State == "building" {
			row.State, row.Logs = "failed", "[build failed] server restarted during build"
			if err := t.save(row); err != nil {
				return nil, err
			}
		}
		t.rows[row.ID] = row
	}
	return t, nil
}

func (t *templates) save(row templateRow) error {
	f, err := os.CreateTemp(t.dir, ".record-*")
	if err != nil {
		return err
	}
	defer os.Remove(f.Name())
	err = json.NewEncoder(f).Encode(row)
	if closeErr := f.Close(); err == nil {
		err = closeErr
	}
	if err != nil {
		return err
	}
	return os.Rename(f.Name(), filepath.Join(t.dir, row.ID+".json"))
}

func (t *templates) register(mux *http.ServeMux) {
	mux.HandleFunc("GET /v1/templates", t.list)
	mux.HandleFunc("GET /v1/templates/{id}", t.detail)
	mux.HandleFunc("DELETE /v1/templates/{id}", t.remove)
	mux.HandleFunc("POST /v1/templates/{id}/prepare", t.prepare)
	mux.HandleFunc("POST /v1/templates/from-build/presign", t.presign)
	mux.HandleFunc("PUT /upload/{id}", t.upload)
	mux.HandleFunc("POST /v1/templates/from-build", t.fromBuild)
	mux.HandleFunc("POST /v1/templates/from-patch", func(w http.ResponseWriter, r *http.Request) {
		// Release the patch uploads so Kortix can immediately retry with a full build.
		var req struct {
			Files []struct {
				Key string `json:"s3_key"`
			} `json:"files"`
		}
		if r.ContentLength != 0 && !decode(w, r, &req) {
			return
		}
		for _, file := range req.Files {
			t.discard(file.Key)
		}
		fail(w, 501, "not_supported", "Template patching is unavailable. Use a full build.")
	})
}

func (t *templates) resolve(ref string) (templateRow, bool) {
	t.mu.Lock()
	defer t.mu.Unlock()
	var found templateRow
	for _, row := range t.rows {
		if row.State != "ready" {
			continue
		}
		if row.ID == ref {
			return row, true
		}
		if row.Name == ref && row.Created.After(found.Created) {
			found = row
		}
	}
	if found.ID == "" {
		return templateRow{}, false
	}
	return found, true
}

func (t *templates) list(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	limit, _ := strconv.Atoi(q.Get("limit"))
	offset, _ := strconv.Atoi(q.Get("offset"))
	if limit <= 0 {
		limit = 50
	}
	rows := []templateRow{}
	t.mu.Lock()
	for _, row := range t.rows {
		if name := q.Get("name"); name != "" && row.Name != name {
			continue
		}
		row.Logs = ""
		rows = append(rows, row)
	}
	t.mu.Unlock()
	sort.Slice(rows, func(i, j int) bool { return rows[i].Created.After(rows[j].Created) })
	rows = rows[min(max(0, offset), len(rows)):]
	writeJSON(w, 200, rows[:min(len(rows), limit, 200)])
}

func (t *templates) get(w http.ResponseWriter, r *http.Request) (templateRow, bool) {
	t.mu.Lock()
	row, ok := t.rows[r.PathValue("id")]
	t.mu.Unlock()
	if !ok {
		fail(w, 404, "template_not_found", "Template not found")
	}
	return row, ok
}

func (t *templates) detail(w http.ResponseWriter, r *http.Request) {
	if row, ok := t.get(w, r); ok {
		writeJSON(w, 200, row)
	}
}

func (t *templates) prepare(w http.ResponseWriter, r *http.Request) {
	row, ok := t.get(w, r)
	if !ok {
		return
	}
	var req struct {
		Region string `json:"region"`
	}
	if !decode(w, r, &req) {
		return
	}
	if req.Region != "local" {
		fail(w, 400, "invalid_region", "Only the local region is available")
		return
	}
	ctx, cancel := context.WithTimeout(r.Context(), 10*time.Second)
	defer cancel()
	image := row.image()
	if row.ID == t.preloaded {
		image = t.image
	}
	if row.State != "ready" || exec.CommandContext(ctx, "docker", "image", "inspect", image).Run() != nil {
		fail(w, 409, "template_not_ready", "Template is not available on this host")
		return
	}
	writeJSON(w, 200, map[string]string{"template_id": row.ID, "region": req.Region, "state": "ready", "status": "ready"})
}

func (t *templates) remove(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if id == t.preloaded {
		fail(w, 409, "template_in_use", "The configured template belongs to the operator")
		return
	}
	t.mu.Lock()
	row, ok := t.rows[id]
	if ok && (row.State == "ready" || row.State == "failed") {
		pending := row
		pending.State = "deleting"
		t.rows[id] = pending
	}
	t.mu.Unlock()
	if !ok {
		fail(w, 404, "template_not_found", "Template not found")
		return
	}
	if row.State != "ready" && row.State != "failed" {
		fail(w, 409, "build_in_progress", "Template is building")
		return
	}
	removed := false
	defer func() {
		t.mu.Lock()
		defer t.mu.Unlock()
		if removed {
			delete(t.rows, id)
		} else {
			t.rows[id] = row
		}
	}()
	if row.State == "ready" {
		ctx, cancel := context.WithTimeout(r.Context(), 20*time.Second)
		defer cancel()
		out, err := exec.CommandContext(ctx, "docker", "ps", "-aq", "--filter", "ancestor="+row.image()).Output()
		if err != nil {
			fail(w, 502, "docker_error", "Cannot check template usage")
			return
		}
		if n := len(strings.Fields(string(out))); n > 0 {
			writeJSON(w, 409, map[string]any{"error": "Template in use", "code": "template_in_use", "in_use": n})
			return
		}
		if exec.CommandContext(ctx, "docker", "image", "rm", "--no-prune", row.image()).Run() != nil {
			fail(w, 502, "docker_error", "Cannot remove template image")
			return
		}
	}
	if os.Remove(filepath.Join(t.dir, row.ID+".json")) != nil {
		fail(w, 500, "storage_error", "Cannot remove template record")
		return
	}
	removed = true
	writeJSON(w, 200, map[string]any{"id": id, "ok": true})
}

const maxUpload = 1 << 30

func (t *templates) discard(key string) {
	t.mu.Lock()
	defer t.mu.Unlock()
	if u := t.uploads[key]; u != nil {
		u.timer.Stop()
		if u.file != nil {
			u.file.Close()
		}
		delete(t.uploads, key)
	}
}

func (t *templates) presign(w http.ResponseWriter, r *http.Request) {
	if !t.enabled {
		fail(w, 501, "builds_disabled", "Docker template builds are disabled")
		return
	}
	var req struct {
		Region string `json:"region"`
	}
	if r.ContentLength != 0 && !decode(w, r, &req) {
		return
	}
	if req.Region != "" && req.Region != "local" {
		fail(w, 400, "invalid_region", "Only the local region is available")
		return
	}
	key, signature := randomID(), randomID()
	t.mu.Lock()
	if len(t.uploads) >= 4 {
		t.mu.Unlock()
		fail(w, 429, "rate_limited", "Too many pending uploads")
		return
	}
	t.uploads[key] = &templateUpload{signature: signature, timer: time.AfterFunc(15*time.Minute, func() { t.discard(key) })}
	t.mu.Unlock()
	w.Header().Set("Cache-Control", "no-store")
	writeJSON(w, 200, map[string]string{"upload_url": t.origin + "/upload/" + key + "?signature=" + signature, "context_s3_key": key})
}

func (t *templates) upload(w http.ResponseWriter, r *http.Request) {
	key := r.PathValue("id")
	t.mu.Lock()
	u := t.uploads[key]
	if u == nil || u.signature == "" || subtle.ConstantTimeCompare([]byte(u.signature), []byte(r.URL.Query().Get("signature"))) != 1 {
		t.mu.Unlock()
		fail(w, 403, "invalid_upload", "Missing, expired or consumed upload signature")
		return
	}
	u.signature = ""
	t.mu.Unlock()
	var f *os.File
	defer func() {
		t.mu.Lock()
		defer t.mu.Unlock()
		if u.file == nil {
			u.timer.Stop()
			delete(t.uploads, key)
			if f != nil {
				f.Close()
			}
		}
	}()
	if r.ContentLength > maxUpload {
		fail(w, 413, "upload_too_large", "Maximum upload size is 1 GiB")
		return
	}
	// Unlink immediately so an interrupted upload or process exit cannot leave a context behind.
	var err error
	f, err = os.CreateTemp(t.dir, ".context-*")
	if err != nil || os.Remove(f.Name()) != nil {
		fail(w, 500, "storage_error", "Cannot create upload file")
		return
	}
	_ = http.NewResponseController(w).SetReadDeadline(time.Now().Add(10 * time.Minute))
	_, err = io.Copy(f, http.MaxBytesReader(w, r.Body, maxUpload))
	if err != nil {
		var tooLarge *http.MaxBytesError
		if errors.As(err, &tooLarge) {
			fail(w, 413, "upload_too_large", "Maximum upload size is 1 GiB")
		} else {
			fail(w, 400, "upload_error", "Could not read upload")
		}
		return
	}
	var magic [2]byte
	if _, err = f.ReadAt(magic[:], 0); err != nil || magic != [2]byte{0x1f, 0x8b} {
		fail(w, 400, "invalid_context", "Expected a gzip upload")
		return
	}
	t.mu.Lock()
	if t.uploads[key] == nil {
		t.mu.Unlock()
		fail(w, 403, "invalid_upload", "Upload expired")
		return
	}
	u.file = f
	t.mu.Unlock()
	w.WriteHeader(200)
}

var templateName = regexp.MustCompile(`^[a-z0-9][a-z0-9._-]{0,127}$`)
var dockerfileName = regexp.MustCompile(`^[a-zA-Z0-9_.][a-zA-Z0-9_.-]{0,254}$`)

func (t *templates) fromBuild(w http.ResponseWriter, r *http.Request) {
	if !t.enabled {
		fail(w, 501, "builds_disabled", "Docker template builds are disabled")
		return
	}
	var req struct {
		Name       string `json:"name"`
		Key        string `json:"context_s3_key"`
		Dockerfile string `json:"dockerfile"`
		Entrypoint string `json:"entrypoint"`
		CPU        int    `json:"default_cpu"`
		RAM        int    `json:"default_ram_mb"`
		Disk       int    `json:"default_disk_gb"`
		Region     string `json:"region"`
	}
	if !decode(w, r, &req) {
		return
	}
	if req.CPU < 0 || req.CPU > 8 || req.RAM < 0 || req.RAM > 16384 || req.Disk < 0 {
		fail(w, 400, "invalid_resources", "Unsupported template resources")
		return
	}
	if req.Dockerfile == "" {
		req.Dockerfile = "Dockerfile"
	}
	if req.Region != "" && req.Region != "local" {
		fail(w, 400, "invalid_region", "Only the local region is available")
		return
	}
	if req.Name == t.preloaded || !templateName.MatchString(req.Name) || !dockerfileName.MatchString(req.Dockerfile) || req.Dockerfile == "." || req.Dockerfile == ".." || len(req.Entrypoint) > 4096 || strings.ContainsRune(req.Entrypoint, 0) {
		fail(w, 400, "invalid_template", "Invalid template name, Dockerfile basename or entrypoint")
		return
	}
	select {
	case t.builds <- struct{}{}:
	default:
		fail(w, 429, "rate_limited", "Too many concurrent builds")
		return
	}
	t.mu.Lock()
	u := t.uploads[req.Key]
	if u == nil || u.file == nil {
		t.mu.Unlock()
		<-t.builds
		fail(w, 400, "invalid_context", "Upload a fresh build context first")
		return
	}
	delete(t.uploads, req.Key)
	u.timer.Stop()
	t.mu.Unlock()
	row := templateRow{ID: "tpl_" + randomID(), Name: req.Name, State: "building", Entrypoint: req.Entrypoint, CPU: req.CPU, RAM: req.RAM, Disk: req.Disk, Created: time.Now().UTC()}
	if err := t.save(row); err != nil {
		u.file.Close()
		<-t.builds
		fail(w, 500, "storage_error", "Cannot save template")
		return
	}
	t.mu.Lock()
	t.rows[row.ID] = row
	t.mu.Unlock()
	go t.build(row, u.file, req.Dockerfile)
	writeJSON(w, 200, row)
}

func (t *templates) build(row templateRow, f *os.File, dockerfile string) {
	defer func() { f.Close(); <-t.builds }()
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Minute)
	defer cancel()
	row.State = "failed"
	row.Logs = "[build failed] invalid or oversized tar.gz context, or missing Dockerfile"
	if validBuildContext(f, dockerfile) {
		cmd := exec.CommandContext(ctx, "docker", "build", "--load", "--tag", row.image(), "--label", "sandport.template="+row.ID, "--file", dockerfile, "-")
		cmd.Stdin = f
		// Keep relative Dockerfile lookups away from the application's files.
		empty, err := os.MkdirTemp(t.dir, ".build-*")
		if err == nil {
			cmd.Dir = empty
			err = cmd.Run()
			os.Remove(empty)
		}
		if err != nil {
			// Docker output may include credentials expanded by a RUN instruction.
			row.Logs = "[build failed] Docker build failed. Check the Dockerfile and Docker daemon."
			if ctx.Err() != nil {
				row.Logs = "[build failed] Docker build deadline exceeded"
			}
		} else {
			row.State, row.Logs = "ready", ""
		}
	}
	if err := t.save(row); err != nil {
		row.State, row.Logs = "failed", "[build failed] cannot persist template"
	}
	t.mu.Lock()
	t.rows[row.ID] = row
	t.mu.Unlock()
}

func validBuildContext(f *os.File, dockerfile string) bool {
	if _, err := f.Seek(0, io.SeekStart); err != nil {
		return false
	}
	z, err := gzip.NewReader(f)
	if err != nil {
		return false
	}
	defer z.Close()
	limited := &io.LimitedReader{R: z, N: (4 << 30) + 1}
	tr := tar.NewReader(limited)
	found := false
	for {
		h, err := tr.Next()
		if err == io.EOF {
			break
		}
		if err != nil || h.Size > 4<<30 {
			return false
		}
		name := path.Clean(h.Name)
		if path.IsAbs(name) || name == ".." || strings.HasPrefix(name, "../") {
			return false
		}
		if name == dockerfile {
			found = h.Typeflag == tar.TypeReg
		}
	}
	if _, err = io.Copy(io.Discard, limited); err != nil || limited.N == 0 || !found {
		return false
	}
	_, err = f.Seek(0, io.SeekStart)
	return err == nil
}
