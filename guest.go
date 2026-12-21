package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"syscall"
	"time"
)

type guestRequest struct {
	Cmd           []string
	TimeoutMS     int
	Op, Path      string
	Mode          uint32
	Recurse       bool
	Data          []byte
	Offset, Limit int64
}

type guestReply struct {
	Status int
	Body   any
	Data   []byte
	Total  int64
}

// All paths and commands are interpreted inside the guest, never by the service.
func init() {
	if len(os.Args) != 2 || os.Args[0] != "/.sandport" || os.Args[1] != "--guest" {
		return
	}
	var req guestRequest
	if json.NewDecoder(io.LimitReader(os.Stdin, 24<<20)).Decode(&req) != nil {
		os.Exit(2)
	}
	if err := json.NewEncoder(os.Stdout).Encode(req.run()); err != nil {
		os.Exit(1)
	}
	os.Exit(0)
}

func guestError(status int, code, message string) guestReply {
	return guestReply{Status: status, Body: map[string]string{"code": code, "error": message}}
}

type guestOutput struct {
	buf      bytes.Buffer
	overflow bool
}

func (o *guestOutput) Write(p []byte) (int, error) {
	n := min(len(p), (1<<20)-o.buf.Len())
	o.buf.Write(p[:n])
	if n < len(p) {
		o.overflow = true
	}
	return len(p), nil
}

func (req guestRequest) execute() guestReply {
	if len(req.Cmd) == 0 {
		return guestError(400, "invalid_command", "Missing command")
	}
	if req.TimeoutMS <= 0 {
		req.TimeoutMS = 30000
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Duration(req.TimeoutMS)*time.Millisecond)
	defer cancel()
	cmd := exec.CommandContext(ctx, req.Cmd[0], req.Cmd[1:]...)
	target, _ := os.Stat(cmd.Path)
	self, _ := os.Stat("/proc/self/exe")
	if os.SameFile(target, self) {
		return guestError(400, "invalid_command", "The internal guest helper is not a user command")
	}
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true, Pdeathsig: syscall.SIGKILL}
	cmd.Cancel = func() error { return syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL) }
	// A background process may keep stdout open after its parent has exited.
	cmd.WaitDelay = 100 * time.Millisecond
	var stdout, stderr guestOutput
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	if err := cmd.Start(); err != nil {
		return guestError(400, "exec_failed", err.Error())
	}
	_ = cmd.Wait()
	_ = cmd.Cancel()
	if stdout.overflow || stderr.overflow {
		return guestError(413, "output_too_large", "Command ran. Output exceeded 1 MiB per stream.")
	}
	result := map[string]any{
		"ok": true, "exit_code": cmd.ProcessState.ExitCode(),
		"stdout": stdout.buf.String(), "stderr": stderr.buf.String(),
	}
	if ctx.Err() != nil {
		result["ok"], result["timed_out"] = false, true
		result["exit_code"], result["error"] = 124, "command timed out"
	}
	return guestReply{Status: 200, Body: map[string]any{"result": result}}
}

const guestMaxFile = 16 << 20

func (req guestRequest) run() guestReply {
	if req.Op == "exec" {
		return req.execute()
	}
	if req.Path == "" && req.Op == "list" {
		req.Path = "."
	}
	if req.Path == "" || req.Offset < 0 || req.Limit < 0 {
		return guestError(400, "invalid_request", "Invalid path or file range")
	}
	body := map[string]any{"ok": true}
	var err error
	switch req.Op {
	case "get":
		var data []byte
		var total int64
		data, total, err = req.read()
		if err == nil {
			return guestReply{Status: 200, Data: data, Total: total}
		}
	case "put", "atomic":
		err = req.write(body)
	case "stat":
		var info os.FileInfo
		info, err = os.Stat(req.Path)
		if err == nil {
			body = guestEntry(info)
			body["ok"] = true
		}
	case "list":
		body["entries"], err = req.list()
	case "mkdir":
		mode := req.Mode
		if mode == 0 {
			mode = 0755
		}
		err = os.MkdirAll(req.Path, os.FileMode(mode&0777))
	case "delete":
		if req.Recurse {
			err = os.RemoveAll(req.Path)
		} else {
			err = os.Remove(req.Path)
		}
	default:
		return guestError(400, "invalid_request", "Unknown operation")
	}
	switch {
	case err == nil:
		return guestReply{Status: 200, Body: body}
	case errors.Is(err, os.ErrNotExist):
		return guestError(404, "file_not_found", err.Error())
	case errors.Is(err, os.ErrPermission):
		return guestError(403, "permission_denied", err.Error())
	case errors.Is(err, syscall.EFBIG):
		return guestError(413, "file_too_large", "Maximum file size is 16 MiB, maximum directory size is 10000 entries")
	default:
		return guestError(400, "file_error", err.Error())
	}
}

func guestEntry(info os.FileInfo) map[string]any {
	return map[string]any{
		"name": info.Name(), "size": info.Size(), "is_dir": info.IsDir(),
		"mtime": info.ModTime().Unix(), "mode": info.Sys().(*syscall.Stat_t).Mode & 07777,
	}
}

func (req guestRequest) list() ([]map[string]any, error) {
	dir, err := os.OpenFile(req.Path, os.O_RDONLY|syscall.O_DIRECTORY, 0)
	if err != nil {
		return nil, err
	}
	defer dir.Close()
	files, err := dir.Readdir(10001)
	if err != nil && !errors.Is(err, io.EOF) {
		return nil, err
	}
	if len(files) > 10000 {
		return nil, syscall.EFBIG
	}
	entries := make([]map[string]any, len(files))
	for i, info := range files {
		entries[i] = guestEntry(info)
	}
	return entries, nil
}

func (req guestRequest) read() ([]byte, int64, error) {
	f, err := os.OpenFile(req.Path, os.O_RDONLY|syscall.O_NONBLOCK|syscall.O_NOCTTY, 0)
	if err != nil {
		return nil, 0, err
	}
	defer f.Close()
	info, err := f.Stat()
	if err != nil {
		return nil, 0, err
	}
	if !info.Mode().IsRegular() {
		return nil, 0, errors.New("expected a regular file")
	}
	n := req.Limit
	if n == 0 || n > guestMaxFile {
		n = guestMaxFile + 1
	}
	data, err := io.ReadAll(io.NewSectionReader(f, req.Offset, n))
	if len(data) > guestMaxFile {
		return nil, 0, syscall.EFBIG
	}
	return data, info.Size(), err
}

func (req guestRequest) write(body map[string]any) error {
	if len(req.Data) > guestMaxFile {
		return syscall.EFBIG
	}
	mode := req.Mode
	info, err := os.Lstat(req.Path)
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	if info != nil && !info.Mode().IsRegular() {
		return errors.New("expected a regular file")
	}
	if mode == 0 {
		mode = 0644
		if info != nil {
			mode = info.Sys().(*syscall.Stat_t).Mode
		}
	}
	mode &= 07777
	parent := filepath.Dir(req.Path)
	if err := os.MkdirAll(parent, 0755); err != nil {
		return err
	}
	var f *os.File
	if req.Op == "atomic" {
		f, err = os.CreateTemp(parent, ".sandport-*")
	} else {
		f, err = os.OpenFile(req.Path, os.O_CREATE|os.O_WRONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK|syscall.O_NOCTTY, 0600)
	}
	if err != nil {
		return err
	}
	if req.Op == "atomic" {
		defer os.Remove(f.Name())
	}
	defer f.Close()
	info, err = f.Stat()
	if err != nil {
		return err
	}
	if !info.Mode().IsRegular() {
		return errors.New("expected a regular file")
	}
	if err := f.Truncate(0); err != nil {
		return err
	}
	if _, err := f.Write(req.Data); err != nil {
		return err
	}
	if err := syscall.Fchmod(int(f.Fd()), mode); err != nil {
		return err
	}
	if err := f.Close(); err != nil {
		return err
	}
	if req.Op == "atomic" {
		if err := os.Rename(f.Name(), req.Path); err != nil {
			return err
		}
	}
	body["mode"], body["size"], body["bytes"] = mode, len(req.Data), len(req.Data)
	return nil
}
