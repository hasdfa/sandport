package main

import (
	"errors"
	"fmt"
	"io"
	"io/fs"
	"net/http"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"syscall"
)

const volumeMountLimit = 32
const volumeFileLimit = 64 << 20

var volumeName = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$`)

type mountRequest struct {
	Volume   string `json:"volume"`
	Subdir   string `json:"subdir,omitempty"`
	Share    string `json:"share,omitempty"`
	ReadOnly bool   `json:"read_only,omitempty"`
	Required *bool  `json:"required,omitempty"`
	Ref      string `json:"ref,omitempty"`
}

type volumes struct {
	dir      string
	busy     func(string) bool
	mu       sync.Mutex
	deleting map[string]bool
}

func newVolumes(dir string, busy func(name string) bool) (*volumes, error) {
	abs, err := filepath.Abs(dir)
	if err != nil {
		return nil, err
	}
	if !mountFieldSafe(abs) {
		return nil, errors.New("invalid data directory for Docker mounts")
	}
	if err := os.MkdirAll(abs, 0700); err != nil {
		return nil, err
	}
	return &volumes{dir: abs, busy: busy, deleting: make(map[string]bool)}, nil
}

func (v *volumes) register(mux *http.ServeMux) {
	mux.HandleFunc("GET /v1/volumes/limits", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, 200, map[string]any{"node_share": true, "max_total_mounts_per_sandbox": volumeMountLimit, "max_mounts_per_sandbox": volumeMountLimit})
	})
	mux.HandleFunc("PUT /v1/volumes/{name}", v.open)
	mux.HandleFunc("GET /v1/volumes/{name}", v.open)
	mux.HandleFunc("DELETE /v1/volumes/{name}", v.remove)
	mux.HandleFunc("GET /v1/volumes/{name}/health", v.open)
	for _, pattern := range []string{"GET /files", "GET /files/stat", "GET /files/content", "PUT /files/content", "DELETE /files", "POST /files/folder"} {
		method, suffix, _ := strings.Cut(pattern, " ")
		mux.HandleFunc(method+" /v1/volumes/{name}"+suffix, v.files)
	}
}

func validVolume(name string) bool { return volumeName.MatchString(name) && name != "limits" }

// Only the generated inner directory is guest-writable. Its parent and name
// stay under application control for the entire lifetime of Docker mounts.
func (v *volumes) lookup(name string) (string, error) {
	if !validVolume(name) || v.deleting[name] {
		return "", fs.ErrNotExist
	}
	dir := filepath.Join(v.dir, name)
	id, err := os.ReadFile(filepath.Join(dir, "id"))
	if err != nil {
		return "", err
	}
	if !strings.HasPrefix(string(id), "vol_") || !volumeName.Match(id) {
		return "", errors.New("invalid volume storage")
	}
	return filepath.Join(dir, string(id)), nil
}

func (v *volumes) create(name string) (string, error) {
	parent := filepath.Join(v.dir, name)
	if err := os.Mkdir(parent, 0700); err != nil {
		return "", err
	}
	dir := filepath.Join(parent, "vol_"+randomID())
	if err := os.Mkdir(dir, 0755); err != nil {
		os.Remove(parent)
		return "", err
	}
	// The sandbox UID need not match the host service UID.
	err := os.Chmod(dir, 0777)
	if err == nil {
		err = os.WriteFile(filepath.Join(parent, "id"), []byte(filepath.Base(dir)), 0600)
	}
	if err != nil {
		os.RemoveAll(parent)
		return "", err
	}
	return dir, nil
}

func (v *volumes) open(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")
	if !validVolume(name) {
		fail(w, 400, "invalid_name", "Invalid volume name")
		return
	}
	if r.Method == http.MethodPut && r.ContentLength != 0 {
		var body map[string]any
		if !decode(w, r, &body) {
			return
		}
		for k, val := range body {
			if k != "sync_mode" && !(k == "type" && val == "sharedfs") {
				fail(w, 422, "unsupported_volume_option", "Only live shared filesystems are supported")
				return
			}
		}
	}
	v.mu.Lock()
	dir, err := v.lookup(name)
	status := 200
	if errors.Is(err, fs.ErrNotExist) && r.Method == http.MethodPut && !v.deleting[name] {
		dir, err = v.create(name)
		status = 201
	}
	v.mu.Unlock()
	if err != nil {
		volumeError(w, err)
		return
	}
	info, err := os.Stat(dir)
	if err != nil {
		volumeError(w, err)
		return
	}
	id := filepath.Base(dir)
	if strings.HasSuffix(r.Pattern, "/health") {
		writeJSON(w, 200, map[string]any{"volume_id": id, "status": "ok", "reason": nil})
		return
	}
	created, err := os.Stat(filepath.Join(filepath.Dir(dir), "id"))
	if err != nil {
		volumeError(w, err)
		return
	}
	var storage syscall.Statfs_t
	if err := syscall.Statfs(dir, &storage); err != nil {
		volumeError(w, err)
		return
	}
	writeJSON(w, status, map[string]any{
		"id": id, "name": name, "kind": "volume", "type": "sharedfs", "temporary": false,
		"size_limit_bytes": storage.Blocks * uint64(storage.Bsize),
		"head_commit_id":   nil, "last_commit_at": nil, "updated_at": info.ModTime().UTC(), "created_at": created.ModTime().UTC(),
	})
}

func (v *volumes) remove(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")
	if !validVolume(name) {
		fail(w, 400, "invalid_name", "Invalid volume name")
		return
	}
	v.mu.Lock()
	if v.deleting[name] {
		v.mu.Unlock()
		fail(w, 409, "volume_busy", "Volume is being removed")
		return
	}
	data, err := v.lookup(name)
	if err != nil {
		v.mu.Unlock()
		if errors.Is(err, fs.ErrNotExist) && r.URL.Query().Get("missing_ok") == "true" {
			w.WriteHeader(204)
		} else {
			volumeError(w, err)
		}
		return
	}
	v.deleting[name] = true
	v.mu.Unlock()
	defer func() { v.mu.Lock(); delete(v.deleting, name); v.mu.Unlock() }()
	// The sandbox lock is held during mounts(). Never acquire it under v.mu.
	if v.busy(name) {
		fail(w, 409, "volume_busy", "Volume is mounted")
		return
	}
	dir := filepath.Join(v.dir, name)
	if _, err := os.Stat(filepath.Join(dir, ".docker")); err == nil {
		if _, err := docker("", "volume", "rm", "-f", "sandport-"+filepath.Base(data)); err != nil {
			fail(w, 503, "volume_storage_error", "Unable to detach Docker volume")
			return
		}
	}
	if err := os.RemoveAll(dir); err != nil {
		volumeError(w, err)
		return
	}
	w.WriteHeader(204)
}

func volumeError(w http.ResponseWriter, err error) {
	if errors.Is(err, fs.ErrNotExist) {
		fail(w, 404, "volume_not_found", "Volume not found")
		return
	}
	fail(w, 500, "volume_storage_error", "Volume storage unavailable")
}

func mountFieldSafe(s string) bool {
	return !strings.ContainsAny(s, ",\x00\r\n\x22") && strings.TrimSpace(s) == s
}

func volumePath(p string) (string, bool) {
	if p == "/" {
		return ".", true
	}
	p = strings.TrimPrefix(p, "/")
	return p, p != "." && fs.ValidPath(p) && !strings.ContainsRune(p, 0)
}

func (v *volumes) mounts(req map[string]mountRequest) (dockerArgs []string, mounted, failures []map[string]any, err error) {
	if len(req) > volumeMountLimit {
		return nil, nil, nil, errors.New("too many volume mounts")
	}
	v.mu.Lock()
	defer v.mu.Unlock()
	for target, m := range req {
		if m.Subdir == "" {
			m.Subdir = "/"
		}
		sub, valid := volumePath(m.Subdir)
		if !validVolume(m.Volume) || !path.IsAbs(target) || path.Clean(target) != target || target == "/" ||
			!mountFieldSafe(target) || !valid || !mountFieldSafe(sub) || m.Ref != "" ||
			(m.Share != "" && m.Share != "private" && m.Share != "node") {
			return nil, nil, nil, errors.New("invalid volume mount or unsupported volume reference")
		}
		dir, e := v.lookup(m.Volume)
		code := "volume_not_found"
		if e == nil && sub != "." {
			code = "not_a_directory"
			e = prepareSubdir(dir, sub, m.ReadOnly)
		}
		if e != nil {
			if m.Required == nil || *m.Required {
				return nil, nil, nil, fmt.Errorf("%s: cannot mount volume %s", code, m.Volume)
			}
			failures = append(failures, map[string]any{"mount_path": target, "volume_name": m.Volume, "state": "failed", "code": code})
			continue
		}
		// Docker resolves volume-subpath beneath the volume at mount time. Never
		// give the daemon a host source path containing a guest-controlled link.
		arg := "type=bind,src=" + dir + ",target=" + target
		if sub != "." {
			if err := os.WriteFile(filepath.Join(filepath.Dir(dir), ".docker"), nil, 0600); err != nil {
				return nil, nil, nil, errors.New("cannot record Docker volume")
			}
			arg = "type=volume,source=sandport-" + filepath.Base(dir) + ",volume-driver=local,volume-nocopy,volume-opt=type=none,volume-opt=o=bind,volume-opt=device=" + dir + ",target=" + target + ",volume-subpath=" + sub
		}
		if m.ReadOnly {
			arg += ",readonly"
		}
		dockerArgs = append(dockerArgs, "--mount", arg)
		mounted = append(mounted, map[string]any{"volume_id": filepath.Base(dir), "volume_name": m.Volume, "mount_path": target, "subdir": m.Subdir, "read_only": m.ReadOnly, "share": m.Share, "state": "mounted"})
	}
	return
}

func prepareSubdir(dir, sub string, readOnly bool) error {
	root, err := os.OpenRoot(dir)
	if err != nil {
		return err
	}
	defer root.Close()
	p := "."
	for part := range strings.SplitSeq(sub, "/") {
		p = path.Join(p, part)
		info, err := root.Lstat(p)
		if errors.Is(err, fs.ErrNotExist) {
			if err = root.Mkdir(p, 0777); err != nil {
				return err
			}
			continue
		}
		if err != nil || !info.IsDir() {
			return errors.New("invalid mount folder")
		}
	}
	if !readOnly {
		d, err := root.OpenFile(sub, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_DIRECTORY, 0)
		if err != nil {
			return err
		}
		defer d.Close()
		info, err := d.Stat()
		if err != nil {
			return err
		}
		if info.Sys().(*syscall.Stat_t).Uid == uint32(os.Geteuid()) {
			return d.Chmod(0777)
		}
	}
	return nil
}

func (v *volumes) files(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	if q.Has("at") || r.Header.Get("If-Match") != "" || q.Has("mode") || q.Has("mtime_ms") {
		fail(w, 501, "unsupported", "Versioned reads, conditional writes and custom attributes are unsupported")
		return
	}
	raw := q.Get("path")
	if strings.HasSuffix(r.Pattern, "/folder") {
		var body struct {
			Path string `json:"path"`
		}
		if !decode(w, r, &body) {
			return
		}
		raw = body.Path
	}
	if raw == "" && r.Method == http.MethodGet && strings.HasSuffix(r.Pattern, "/files") {
		raw = "/"
	}
	p, valid := volumePath(raw)
	if !valid || p == "." && r.Method != http.MethodGet {
		fail(w, 400, "invalid_path", "Invalid volume path")
		return
	}
	v.mu.Lock()
	dir, err := v.lookup(r.PathValue("name"))
	v.mu.Unlock()
	if err != nil {
		volumeError(w, err)
		return
	}
	root, err := os.OpenRoot(dir)
	if err != nil {
		volumeError(w, err)
		return
	}
	defer root.Close()
	switch {
	case strings.HasSuffix(r.Pattern, "/folder"):
		err = root.MkdirAll(p, 0755)
		if err == nil {
			writeJSON(w, 201, map[string]string{"path": "/" + p, "outcome": "created"})
			return
		}
	case r.Method == http.MethodDelete:
		if q.Get("recursive") == "true" {
			err = root.RemoveAll(p)
		} else {
			err = root.Remove(p)
		}
		if err == nil {
			writeJSON(w, 200, map[string]string{"path": "/" + p, "outcome": "removed"})
			return
		}
	case r.Method == http.MethodPut:
		err = putVolumeFile(w, r, root, p)
	case strings.HasSuffix(r.Pattern, "/files"):
		err = listVolumeFiles(w, r, root, p)
	case strings.HasSuffix(r.Pattern, "/stat"):
		var info fs.FileInfo
		info, err = root.Lstat(p)
		if err == nil {
			writeJSON(w, 200, volumeEntry(p, info))
			return
		}
	default:
		var file *os.File
		// Inspect the exact inode before opening it for I/O, including guest-created devices.
		const oPath = 0x200000
		file, err = root.OpenFile(p, oPath|syscall.O_NOFOLLOW, 0)
		if err == nil {
			defer file.Close()
			info, e := file.Stat()
			if e != nil || !info.Mode().IsRegular() {
				fail(w, 400, "invalid_file", "Expected a regular file")
				return
			}
			reader, e := os.Open(fmt.Sprintf("/proc/self/fd/%d", file.Fd()))
			if e != nil {
				fail(w, 403, "permission_denied", "File is not readable")
				return
			}
			defer reader.Close()
			w.Header().Set("Content-Type", "application/octet-stream")
			http.ServeContent(w, r, path.Base(p), info.ModTime(), reader)
			return
		}
	}
	if errors.Is(err, fs.ErrNotExist) {
		fail(w, 404, "file_not_found", "File not found")
	} else if errors.Is(err, fs.ErrExist) {
		fail(w, 409, "path_exists", "File already exists")
	} else if err != nil {
		fail(w, 400, "file_error", "Unable to access volume path")
	}
}

func putVolumeFile(w http.ResponseWriter, r *http.Request, root *os.Root, p string) error {
	if err := root.MkdirAll(path.Dir(p), 0755); err != nil {
		return err
	}
	tmp := path.Join(path.Dir(p), ".upload-"+randomID())
	f, err := root.OpenFile(tmp, os.O_CREATE|os.O_WRONLY|os.O_EXCL, 0644)
	if err != nil {
		return err
	}
	defer root.Remove(tmp)
	n, err := io.Copy(f, http.MaxBytesReader(w, r.Body, volumeFileLimit))
	if err == nil {
		err = f.Chmod(0666)
	}
	closeErr := f.Close()
	if err != nil {
		var limit *http.MaxBytesError
		if errors.As(err, &limit) {
			fail(w, 413, "payload_too_large", "Maximum file size is 64 MiB")
			return nil
		}
		return err
	}
	if closeErr != nil {
		return closeErr
	}
	if r.URL.Query().Get("overwrite") == "true" {
		err = root.Rename(tmp, p)
	} else {
		err = root.Link(tmp, p)
	}
	if err == nil {
		writeJSON(w, 201, map[string]any{"path": "/" + p, "size": n})
	}
	return err
}

func volumeEntry(p string, info fs.FileInfo) map[string]any {
	t := "other"
	switch {
	case info.IsDir():
		t = "dir"
	case info.Mode().IsRegular():
		t = "file"
	case info.Mode()&fs.ModeSymlink != 0:
		t = "symlink"
	}
	return map[string]any{"path": path.Join("/", p), "type": t, "mtime": info.ModTime().UnixMilli(), "size": info.Size(), "mode": info.Mode().Perm()}
}

func listVolumeFiles(w http.ResponseWriter, r *http.Request, root *os.Root, p string) error {
	q := r.URL.Query()
	limit, _ := strconv.Atoi(q.Get("limit"))
	if limit < 1 || limit > 10000 {
		limit = 10000
	}
	recursive := q.Get("recursive") == "true"
	cursor := q.Get("cursor")
	entries := []map[string]any{}
	var next *string
	err := fs.WalkDir(root.FS(), p, func(name string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if name == p {
			if !d.IsDir() {
				return fs.ErrInvalid
			}
			return nil
		}
		if cursor == "" {
			if len(entries) == limit {
				last := entries[limit-1]["path"].(string)
				next = &last
				return fs.SkipAll
			}
			info, err := root.Lstat(name)
			if err != nil {
				return err
			}
			entries = append(entries, volumeEntry(name, info))
		} else if "/"+name == cursor {
			cursor = ""
		}
		if d.IsDir() && !recursive {
			return fs.SkipDir
		}
		return nil
	})
	if err == nil {
		writeJSON(w, 200, map[string]any{"entries": entries, "next_cursor": next})
	}
	return err
}
