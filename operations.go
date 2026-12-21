package main

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"os/exec"
	"path/filepath"
	"strconv"
	"time"
)

func (s *service) execute(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Cmd     json.RawMessage `json:"cmd"`
		Timeout int             `json:"timeout_ms"`
	}
	if !decode(w, r, &body) {
		return
	}
	req := guestRequest{Op: "exec", TimeoutMS: body.Timeout}
	if req.TimeoutMS == 0 {
		req.TimeoutMS = 30000
	}
	if req.TimeoutMS < 100 || req.TimeoutMS > 300000 {
		fail(w, 400, "invalid_timeout", "Use 100–300000 ms")
		return
	}
	var script string
	if json.Unmarshal(body.Cmd, &req.Cmd) != nil {
		if json.Unmarshal(body.Cmd, &script) != nil {
			fail(w, 400, "invalid_command", "Expected a command string or argv")
			return
		}
		req.Cmd = []string{"/bin/sh", "-c", script}
	}
	if len(req.Cmd) == 0 || req.Cmd[0] == "" {
		fail(w, 400, "invalid_command", "Expected a command string or argv")
		return
	}
	s.guest(w, r, req)
}

func (s *service) files(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	req := guestRequest{Path: q.Get("path"), Op: r.PathValue("op"), Recurse: q.Get("recurse") == "true" || q.Get("recurse") == "1"}
	var err error
	if q.Has("offset") {
		req.Offset, err = strconv.ParseInt(q.Get("offset"), 10, 64)
	}
	if err == nil && q.Has("limit") {
		req.Limit, err = strconv.ParseInt(q.Get("limit"), 10, 64)
	}
	if err != nil {
		fail(w, 400, "invalid_range", "Invalid file range")
		return
	}
	if q.Has("mode") {
		mode, err := strconv.ParseUint(q.Get("mode"), 8, 12)
		if err != nil {
			fail(w, 400, "invalid_mode", "Expected octal permissions")
			return
		}
		req.Mode = uint32(mode) | 010000
	}
	switch r.Method + "/" + req.Op {
	case "GET/":
		req.Op = "get"
	case "GET/stat", "GET/list", "POST/mkdir":
	case "PUT/", "PUT/atomic":
		if req.Op == "" {
			req.Op = "put"
		}
		req.Data, err = io.ReadAll(http.MaxBytesReader(w, r.Body, guestMaxFile))
		if err != nil {
			writeJSON(w, 413, map[string]any{"code": "payload_too_large", "error": "Maximum file size per request is 16 MiB", "max_bytes": guestMaxFile})
			return
		}
	case "DELETE/":
		req.Op = "delete"
		if filepath.Clean(req.Path) == "/" || filepath.Clean(req.Path) == "." {
			fail(w, 400, "invalid_path", "Cannot remove the guest root")
			return
		}
	default:
		unsupported(w, r)
		return
	}
	s.guest(w, r, req)
}

func (s *service) guest(w http.ResponseWriter, r *http.Request, req guestRequest) {
	s.mu.Lock()
	b := s.find(w, r.PathValue("id"))
	if b != nil && b.State != "running" && req.Op == "exec" && r.URL.Query().Get("resume") == "true" {
		if b.start() != nil || s.save(b) != nil {
			s.mu.Unlock()
			fail(w, 503, "unavailable", "Cannot resume sandbox")
			return
		}
	}
	if b == nil || !b.ready(w) {
		s.mu.Unlock()
		return
	}
	b.Last = time.Now().UTC()
	ctx, cancel := context.WithTimeout(b.ctx, time.Duration(max(req.TimeoutMS, 30000)+5000)*time.Millisecond)
	defer cancel()
	defer context.AfterFunc(r.Context(), cancel)()
	var cmd *exec.Cmd
	if b.Backend == "docker" {
		cmd = exec.CommandContext(ctx, "docker", "exec", "-i", b.container(), "/.sandport", "--guest")
	} else {
		cmd = localCommand(ctx, filepath.Join(s.path(b.ID), "workspace"), b.Env, []string{"/.sandport", "--guest"})
	}
	s.mu.Unlock()
	data, _ := json.Marshal(req)
	cmd.Stdin = bytes.NewReader(data)
	pipe, err := cmd.StdoutPipe()
	if err != nil || cmd.Start() != nil {
		fail(w, 503, "unavailable", "Cannot start guest helper")
		return
	}
	out, err := io.ReadAll(io.LimitReader(pipe, 24<<20))
	if err != nil || len(out) == 24<<20 {
		cancel()
	}
	wait := cmd.Wait()
	if ctx.Err() != nil {
		fail(w, 504, "timeout", "Guest operation did not complete")
		return
	}
	var result guestReply
	if wait != nil || json.Unmarshal(out, &result) != nil || result.Status < 200 || result.Status > 599 {
		fail(w, 502, "guest_failed", "Guest helper failed. Use a static Linux build and a running sandbox.")
		return
	}
	if req.Op == "get" && result.Status == 200 {
		w.Header().Set("Content-Type", "application/octet-stream")
		w.Header().Set("X-Total-Bytes", strconv.FormatInt(result.Total, 10))
		w.Header().Set("X-Pt-Eof", strconv.FormatBool(req.Offset >= result.Total-int64(len(result.Data))))
		w.Write(result.Data)
		return
	}
	writeJSON(w, result.Status, result.Body)
}
