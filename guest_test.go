//go:build linux

package main

import (
	"bytes"
	"context"
	"encoding/json"
	"path/filepath"
	"syscall"
	"testing"
	"time"
)

func TestGuestTransport(t *testing.T) {
	dir := t.TempDir()
	call := func(req guestRequest) guestReply {
		t.Helper()
		ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
		defer cancel()
		cmd := localCommand(ctx, dir, nil, []string{"/.sandport", "--guest"})
		body, err := json.Marshal(req)
		if err != nil {
			t.Fatal(err)
		}
		cmd.Stdin = bytes.NewReader(body)
		data, err := cmd.CombinedOutput()
		var reply guestReply
		if err != nil || json.Unmarshal(data, &reply) != nil || reply.Status != 200 {
			t.Fatalf("guest %s failed: %v, %q", req.Op, err, data)
		}
		return reply
	}
	path := "/workspace/sub/file"
	call(guestRequest{Op: "put", Path: path, Mode: 0600, Data: []byte("old")})
	call(guestRequest{Op: "atomic", Path: path, Data: []byte{10, 0, 255, 31}})
	if data := call(guestRequest{Op: "get", Path: path, Offset: 1, Limit: 2}).Data; !bytes.Equal(data, []byte{0, 255}) {
		t.Fatalf("binary range: %v", data)
	}
	if mode := call(guestRequest{Op: "stat", Path: path}).Body.(map[string]any)["mode"]; mode != float64(0600) {
		t.Fatalf("lost mode: %v", mode)
	}
	reply := call(guestRequest{Op: "exec", Cmd: []string{"sh", "-c", "echo yes; echo no >&2; exit 7"}})
	result := reply.Body.(map[string]any)["result"].(map[string]any)
	if result["exit_code"] != float64(7) || result["stdout"] != "yes\n" || result["stderr"] != "no\n" {
		t.Fatalf("unexpected result: %v", result)
	}
}

func TestGuestFiles(t *testing.T) {
	dir := filepath.Join(t.TempDir(), "subdir")
	if res := (guestRequest{Op: "mkdir", Path: dir}).run(); res.Status != 200 {
		t.Fatalf("mkdir: %v", res.Body)
	}
	fifo := filepath.Join(dir, "fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	for _, action := range []struct {
		name   string
		path   string
		status int
	}{
		{"get", fifo, 400}, {"put", fifo, 400}, {"atomic", fifo, 400},
		{"list", dir, 200}, {"delete", dir, 200}, {"stat", fifo, 404},
	} {
		res := (guestRequest{Op: action.name, Path: action.path, Recurse: true}).run()
		if res.Status != action.status {
			t.Errorf("%s: got %d, want %d", action.name, res.Status, action.status)
		}
	}
}

func TestGuestLimits(t *testing.T) {
	req := guestRequest{Op: "exec", Cmd: []string{"sh", "-c", "sleep 30 & wait"}, TimeoutMS: 100}
	start := time.Now()
	reply := req.run()
	result := reply.Body.(map[string]any)["result"].(map[string]any)
	if time.Since(start) > 2*time.Second || result["timed_out"] != true || result["exit_code"] != 124 {
		t.Fatalf("timeout: %v", result)
	}
	req.Cmd = []string{"head", "-c", "1048577", "/dev/zero"}
	req.TimeoutMS = 5000
	if res := req.run(); res.Status != 413 {
		t.Errorf("expected 413, got %d", res.Status)
	}
	req.Cmd = []string{"/proc/self/exe"}
	if res := req.run(); res.Status != 400 {
		t.Errorf("recursive exec: got %d", res.Status)
	}
}
