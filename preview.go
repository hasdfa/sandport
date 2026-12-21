package main

import (
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"strconv"
	"strings"
	"time"
)

type exposure struct {
	Port     int    `json:"port"`
	Public   bool   `json:"public"`
	TTL      int    `json:"ttl_seconds"`
	Protocol string `json:"protocol"`
	Direct   bool   `json:"direct"`
}

func (p exposure) valid() bool {
	return p.Port > 0 && p.Port <= 65535 && !p.Public && !p.Direct && (p.Protocol == "" || p.Protocol == "http") && p.TTL >= 0 && p.TTL <= 31536000
}
func (s *service) token(b *box, port int, expiry int64, nonce string) string {
	mac := hmac.New(sha256.New, []byte(s.key))
	payload := fmt.Sprintf("%d.%d.%s", port, expiry, nonce)
	fmt.Fprintf(mac, "preview/%s/%s/%s", b.ID, b.Ports[port], payload)
	return payload + "." + hex.EncodeToString(mac.Sum(nil))
}

func (s *service) verifyToken(b *box, token string) (int, int64, string) {
	if b == nil || len(token) > 120 {
		return 0, 0, ""
	}
	parts := strings.Split(token, ".")
	if len(parts) != 4 {
		return 0, 0, ""
	}
	port, _ := strconv.Atoi(parts[0])
	expiry, _ := strconv.ParseInt(parts[1], 10, 64)
	nonce := parts[2]
	if b.Ports[port] == "" || expiry <= time.Now().Unix() || b.Revoked[nonce] != 0 ||
		!hmac.Equal([]byte(token), []byte(s.token(b, port, expiry, nonce))) {
		return 0, 0, ""
	}
	return port, expiry, nonce
}
func (s *service) expose(b *box, p exposure) map[string]any {
	if b.Ports[p.Port] == "" {
		b.Ports[p.Port] = randomID()
	}
	if p.TTL == 0 {
		p.TTL = 86400
	}
	token := s.token(b, p.Port, time.Now().Unix()+int64(p.TTL), randomID())
	link := fmt.Sprintf("%s/preview/%s/%d?t=%s", s.origin, b.ID, p.Port, token)
	return map[string]any{"port": p.Port, "url": link, "token": token, "public": false, "protocol": "http"}
}

var previewTransport = &http.Transport{
	DialContext:           (&net.Dialer{Timeout: 5 * time.Second}).DialContext,
	DisableCompression:    true,
	IdleConnTimeout:       30 * time.Second,
	ResponseHeaderTimeout: 2 * time.Minute,
}

func (s *service) preview(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	token := q.Get("t")
	if !q.Has("t") {
		token = r.Header.Get("X-Pt-Token")
		if token == "" {
			token = r.Header.Get("X-Pt-Preview-Token")
		}
	}
	port, _ := strconv.Atoi(r.PathValue("port"))
	s.mu.Lock()
	b := s.boxes[r.PathValue("id")]
	if signed, _, _ := s.verifyToken(b, token); signed == 0 || signed != port {
		s.mu.Unlock()
		fail(w, 403, "invalid_preview_token", "Preview access denied")
		return
	}
	if b.State != "running" && b.Resume {
		if b.start() != nil || s.save(b) != nil {
			s.mu.Unlock()
			fail(w, 503, "unavailable", "Cannot resume sandbox")
			return
		}
	}
	if !b.ready(w) {
		s.mu.Unlock()
		return
	}
	b.Last = time.Now().UTC()
	dest := net.JoinHostPort(b.IP, strconv.Itoa(port))
	s.mu.Unlock()
	q.Del("t")
	proxy := httputil.ReverseProxy{
		Transport: previewTransport,
		Rewrite: func(p *httputil.ProxyRequest) {
			raw := strings.SplitN(r.URL.EscapedPath(), "/", 5)
			p.Out.URL = &url.URL{Scheme: "http", Host: dest, Path: "/" + r.PathValue("rest"), RawQuery: q.Encode()}
			if len(raw) == 5 {
				p.Out.URL.RawPath = "/" + raw[4]
			}
			p.Out.Host = dest
			p.Out.Header.Del("X-Pt-Preview-Token")
			p.Out.Header.Del("X-Pt-Token")
			p.Out.Header.Del("Referer")
			if p.Out.Header.Get("Authorization") == "Bearer "+s.key {
				p.Out.Header.Del("Authorization")
			}
		},
		ModifyResponse: func(resp *http.Response) error {
			resp.Header.Set("Referrer-Policy", "no-referrer")
			resp.Header.Set("Cache-Control", "no-store")
			return nil
		},
		ErrorHandler: func(w http.ResponseWriter, _ *http.Request, _ error) {
			fail(w, 502, "unavailable", "Preview upstream unreachable")
		},
	}
	proxy.ServeHTTP(w, r)
}
