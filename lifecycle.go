package main

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"os"
	"strconv"
	"strings"
	"time"
)

func (b *box) running() {
	if b.cancel != nil {
		b.cancel()
	}
	b.ctx, b.cancel = context.WithCancel(context.Background())
	b.State = "running"
	b.Started = time.Now().UTC()
	b.Last = b.Started
}

func (b *box) start() error {
	if b.State == "running" {
		return nil
	}
	if b.State != "stopped" && b.State != "archived" {
		return errors.New("unavailable sandbox")
	}
	if b.Backend == "docker" {
		if err := b.startContainer(); err != nil {
			return err
		}
	}
	b.running()
	return nil
}

func (b *box) stop() error {
	if b.Paused {
		if err := b.start(); err != nil {
			return err
		}
	}
	if b.State != "running" {
		return nil
	}
	if b.Backend == "docker" {
		if _, err := docker("", "stop", "-t", "5", b.container()); err != nil {
			return err
		}
	}
	b.cancel()
	b.State, b.IP = "stopped", ""
	return nil
}

func (s *service) remove(b *box) error {
	if b.cancel != nil {
		b.cancel()
	}
	b.State = "deleting"
	if err := s.save(b); err != nil {
		return err
	}
	if b.Backend == "docker" {
		if err := b.cleanup(); err != nil {
			return err
		}
	}
	if err := os.RemoveAll(s.path(b.ID)); err != nil {
		return err
	}
	delete(s.boxes, b.ID)
	return nil
}

func (s *service) reap(ctx context.Context) {
	ticker := time.NewTicker(10 * time.Second)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case now := <-ticker.C:
			s.sweep(now)
		}
	}
}
func (s *service) sweep(now time.Time) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, b := range s.boxes {
		if b.State == "deleting" || (!b.Expires.IsZero() && !now.Before(b.Expires)) {
			_ = s.remove(b)
		} else if b.State == "running" && b.AutoStop > 0 && now.Sub(b.Last) >= time.Duration(b.AutoStop)*time.Minute {
			if b.stop() == nil {
				_ = s.save(b)
			}
		}
	}
}

func (s *service) find(w http.ResponseWriter, id string) *box {
	b := s.boxes[id]
	if b == nil {
		fail(w, 404, "sandbox_not_found", "No such sandbox")
	}
	return b
}
func (b *box) ready(w http.ResponseWriter) bool {
	if b.State == "running" {
		return true
	}
	fail(w, 409, "sandbox_not_running", "Sandbox not running")
	return false
}

func (s *service) manage(w http.ResponseWriter, r *http.Request) {
	var patch struct {
		Name     json.RawMessage `json:"name"`
		Resume   *bool           `json:"auto_resume"`
		AutoStop *int            `json:"auto_stop_minutes"`
		TTL      *int            `json:"ttl_seconds"`
	}
	var revoke struct {
		Token string `json:"token"`
	}
	if strings.HasSuffix(r.Pattern, "/expose/revoke") && !decode(w, r, &revoke) {
		return
	}
	var p exposure
	action := r.PathValue("action")
	if action == "expose" {
		if !decode(w, r, &p) {
			return
		}
		if !p.valid() || s.backend != "docker" {
			unsupported(w, r)
			return
		}
	}
	if r.Method == "PATCH" && !decode(w, r, &patch) {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	b := s.find(w, r.PathValue("id"))
	if b == nil {
		return
	}
	var err error
	var body any
	switch {
	case r.Method == "GET":
		if b.Backend == "docker" && b.State != "deleting" {
			if err = b.inspect(); err != nil {
				fail(w, 503, "unavailable", "Cannot inspect container")
				return
			}
		}
		if strings.HasSuffix(r.Pattern, "/volumes") {
			writeJSON(w, 200, map[string]any{"mounts": b.Mounts})
			return
		}
		writeJSON(w, 200, s.view(b))
		return
	case r.Method == "DELETE" && r.Pattern == "DELETE /v1/sandboxes/{id}":
		if err = s.remove(b); err != nil {
			fail(w, 503, "unavailable", "Sandbox removal incomplete")
			return
		}
		writeJSON(w, 200, map[string]string{"id": b.ID, "state": "deleted"})
		return
	case r.Method == "PATCH":
		if patch.TTL != nil && (*patch.TTL < 60 || *patch.TTL > 86400) {
			fail(w, 400, "invalid_ttl", "Invalid lifetime")
			return
		}
		if patch.AutoStop != nil && (*patch.AutoStop < 0 || *patch.AutoStop > 43200) {
			fail(w, 400, "invalid_request", "Invalid auto-stop interval")
			return
		}
		if patch.Name != nil {
			var name string
			if json.Unmarshal(patch.Name, &name) != nil || (name != "" && !validName.MatchString(name)) {
				fail(w, 400, "invalid_name", "Invalid sandbox name")
				return
			}
			if name != "" && name != b.Name && s.named(name) {
				fail(w, 409, "name_taken", "Sandbox name in use")
				return
			}
			b.Name = name
		}
		if patch.Resume != nil {
			b.Resume = *patch.Resume
		}
		if patch.AutoStop != nil {
			b.AutoStop = *patch.AutoStop
		}
		if patch.TTL != nil {
			b.Expires = time.Now().UTC().Add(time.Duration(*patch.TTL) * time.Second)
		}
	case action == "pause" && b.Backend == "docker":
		if b.State == "running" {
			_, err = docker("", "pause", b.container())
			if err == nil {
				b.cancel()
				b.State, b.IP, b.Paused = "stopped", "", true
			}
		} else if !b.Paused {
			b.ready(w)
			return
		}
	case action == "stop":
		err = b.stop()
	case action == "archive":
		if err = b.stop(); err == nil && b.State == "stopped" {
			b.State = "archived"
		}
	case action == "start" || action == "resume":
		wasRunning, paused := b.State == "running", b.Paused
		err = b.start()
		if err == nil {
			res := s.view(b)
			res["restore"] = "disk_only"
			if wasRunning {
				res["restore"] = "running"
			} else if paused {
				res["restore"] = "memory"
			}
			res["ram_restored"] = paused
			body = res
		}
	case action == "restart":
		if err = b.stop(); err == nil {
			err = b.start()
		}
	case action == "expose":
		if !b.ready(w) {
			return
		}
		body = s.expose(b, p)
	case r.Method == "DELETE" && r.PathValue("port") != "":
		port, _ := strconv.Atoi(r.PathValue("port"))
		if _, ok := b.Ports[port]; !ok {
			fail(w, 404, "not_exposed", "No such port")
			return
		}
		delete(b.Ports, port)
		body = map[string]bool{"ok": true}
	case strings.HasSuffix(r.Pattern, "/expose/revoke"):
		port, expiry, nonce := s.verifyToken(b, revoke.Token)
		if port == 0 {
			fail(w, 400, "invalid_preview_token", "Expected a current preview token for this sandbox")
			return
		}
		if b.Revoked == nil {
			b.Revoked = map[string]int64{}
		}
		for k, expires := range b.Revoked {
			if expires <= time.Now().Unix() {
				delete(b.Revoked, k)
			}
		}
		b.Revoked[nonce] = expiry
		body = map[string]bool{"ok": true}
	default:
		unsupported(w, r)
		return
	}
	if err != nil {
		fail(w, 503, "unavailable", "Backend operation failed")
		return
	}
	if s.save(b) != nil {
		fail(w, 500, "storage_error", "Could not save sandbox state")
		return
	}
	if body == nil {
		body = s.view(b)
	}
	writeJSON(w, 200, body)
}
