package main

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"time"
)

type createInput struct {
	Name     string                  `json:"name"`
	Template string                  `json:"template"`
	Type     string                  `json:"type"`
	CPU      int                     `json:"cpu"`
	RAM      int                     `json:"ram_mb"`
	Disk     int                     `json:"disk_gb"`
	Region   string                  `json:"region"`
	AutoStop *int                    `json:"auto_stop_minutes"`
	Resume   *bool                   `json:"auto_resume"`
	TTL      int                     `json:"ttl_seconds"`
	Network  json.RawMessage         `json:"network"`
	Internet *bool                   `json:"allow_internet_access"`
	Env      map[string]string       `json:"env"`
	EnvVars  map[string]string       `json:"envVars"`
	Metadata map[string]any          `json:"metadata"`
	Expose   []exposure              `json:"expose"`
	Volumes  map[string]mountRequest `json:"volumes"`
	Backup   int                     `json:"backup_interval_min"`
}

type box struct {
	ID, Name, Backend, State, Template, Type, Region string
	Key, Hash                                        string
	CPU, RAM, Disk, AutoStop                         int
	Resume, Paused                                   bool
	Created, Started, Last, Expires                  time.Time
	Env                                              map[string]string
	Metadata                                         map[string]any
	Ports                                            map[int]string
	Revoked                                          map[string]int64
	Mounts, Failures                                 []map[string]any
	IP                                               string
	cancel                                           context.CancelFunc
	ctx                                              context.Context
}

func (s *service) path(id string) string { return filepath.Join(s.dir, "boxes", id) }
func (s *service) save(b *box) error {
	data, err := json.Marshal(b)
	if err != nil {
		return err
	}
	path := filepath.Join(s.path(b.ID), "state.json")
	if err = os.WriteFile(path+".tmp", data, 0600); err != nil {
		return err
	}
	return os.Rename(path+".tmp", path)
}

func (s *service) load() error {
	if err := os.MkdirAll(s.path(""), 0700); err != nil {
		return err
	}
	entries, err := os.ReadDir(s.path(""))
	if err != nil {
		return err
	}
	for _, e := range entries {
		if !e.IsDir() {
			continue
		}
		data, err := os.ReadFile(filepath.Join(s.path(e.Name()), "state.json"))
		if err != nil {
			return err
		}
		b := new(box)
		if json.Unmarshal(data, b) != nil || b.ID != e.Name() || b.Ports == nil {
			return errors.New("invalid sandbox state")
		}
		if b.Backend != s.backend {
			return errors.New("start with the original backend or use a separate data directory")
		}
		if b.State == "deleting" || b.State == "provisioning" {
			if err = s.remove(b); err != nil {
				return err
			}
			continue
		}
		if b.Backend == "docker" {
			if err = b.inspect(); err != nil {
				return err
			}
		}
		b.ctx, b.cancel = context.WithCancel(context.Background())
		s.boxes[b.ID] = b
	}
	return nil
}

func (s *service) busy(name string, shared bool) bool {
	for _, b := range s.boxes {
		for _, mount := range b.Mounts {
			if mount["volume_name"] == name && (!shared || mount["share"] != "node") {
				return true
			}
		}
	}
	return false
}

func (s *service) view(b *box) map[string]any {
	meta := maps.Clone(b.Metadata)
	if meta == nil {
		meta = map[string]any{}
	}
	exposures := map[int]any{}
	ports := []int{}
	for port := range b.Ports {
		exposures[port] = map[string]bool{"public": false}
		ports = append(ports, port)
	}
	meta["exposures"] = exposures
	v := map[string]any{"id": b.ID, "name": b.Name, "state": b.State, "templateId": b.Template, "type": b.Type,
		"runtime": b.Backend, "via": b.Backend, "api_url": s.origin, "region": b.Region,
		"metadata": meta, "exposedPorts": ports, "createdAt": b.Created, "created_at": b.Created,
		"autoResume": b.Resume, "auto_stop_minutes": b.AutoStop, "memory_saved": b.Paused, "cpu": b.CPU,
		"ramMb": b.RAM, "diskGb": b.Disk, "agent_ready": b.State == "running",
		"volume_mounts": b.Mounts, "volume_mount_failures": b.Failures}
	if !b.Started.IsZero() {
		v["startedAt"] = b.Started
	}
	if !b.Expires.IsZero() {
		v["expires_at"] = b.Expires
	}
	return v
}

var validName = regexp.MustCompile("^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$")
var validEnv = regexp.MustCompile("^[A-Za-z_][A-Za-z_0-9]*$")

func (s *service) create(w http.ResponseWriter, r *http.Request) {
	var in createInput
	// Never silently ignore isolation, resource or secret policies we cannot enforce.
	dec := json.NewDecoder(http.MaxBytesReader(w, r.Body, 2<<20))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&in); err != nil || dec.Decode(new(any)) != io.EOF {
		fail(w, 400, "invalid_request", "Invalid or unsupported sandbox settings")
		return
	}
	key := r.Header.Get("Idempotency-Key")
	if (key != "" && (len(key) < 8 || len(key) > 255)) || (in.Name != "" && !validName.MatchString(in.Name)) ||
		(in.Type != "" && in.Type != "ephemeral" && in.Type != "persistent") || (in.TTL != 0 && (in.TTL < 60 || in.TTL > 86400)) ||
		in.CPU < 0 || in.CPU > 8 || in.RAM < 0 || in.RAM > 16384 || in.Disk < 0 ||
		(in.AutoStop != nil && (*in.AutoStop < 0 || *in.AutoStop > 43200)) {
		fail(w, 400, "invalid_request", "Invalid name, key, lifetime or resource limits")
		return
	}
	if len(in.Network) > 0 || (in.Internet != nil && *in.Internet && !s.internet) || in.Backup != 0 || (in.Region != "" && in.Region != "local") {
		fail(w, 400, "unsupported", "Unsupported network, region or backup settings")
		return
	}
	for _, p := range in.Expose {
		if !p.valid() {
			fail(w, 400, "unsupported_exposure", "Only private HTTP ports are available")
			return
		}
	}
	if in.Template == "" {
		in.Template = s.template
	}
	if s.backend == "local" && (len(in.Expose) > 0 || len(in.Volumes) > 0 || in.Template != s.template || in.RAM != 0 || in.CPU != 0 || in.Disk != 0) {
		unsupported(w, r)
		return
	}
	env := map[string]string{}
	maps.Copy(env, in.Env)
	maps.Copy(env, in.EnvVars)
	for k, v := range env {
		if !validEnv.MatchString(k) || strings.ContainsRune(v, 0) || (s.backend == "docker" && strings.ContainsAny(v, "\r\n")) {
			fail(w, 400, "invalid_env", "Invalid environment")
			return
		}
	}
	if data, _ := json.Marshal(env); len(data) > 96<<10 {
		fail(w, 413, "invalid_env", "Environment too large")
		return
	}
	data, _ := json.Marshal(in)
	hash := fmt.Sprintf("%x", sha256.Sum256(data))
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, other := range s.boxes {
		if key != "" && other.Key == key {
			if other.Hash != hash {
				fail(w, 409, "idempotency_conflict", "Same key used with a different request")
				return
			}
			resp := s.view(other)
			resp["replayed"] = true
			writeJSON(w, 200, resp)
			return
		}
	}
	if in.Name != "" && s.named(in.Name) {
		fail(w, 409, "name_taken", "Sandbox name in use")
		return
	}
	if len(s.boxes) >= 64 {
		fail(w, 409, "capacity", "Sandbox limit reached")
		return
	}
	b := &box{ID: "sbx_" + randomID(), Name: in.Name, Backend: s.backend, Template: in.Template, Metadata: in.Metadata,
		Created: time.Now().UTC(), Key: key, Hash: hash, State: "provisioning", Ports: map[int]string{}, Type: in.Type,
		CPU: in.CPU, RAM: in.RAM, Disk: in.Disk, Region: "local", Resume: in.Resume == nil || *in.Resume, AutoStop: 60,
		Mounts: []map[string]any{}, Failures: []map[string]any{}}
	if b.Type == "" {
		b.Type = "ephemeral"
	}
	if b.Type == "persistent" {
		b.AutoStop = 0
	}
	if in.AutoStop != nil {
		b.AutoStop = *in.AutoStop
	}
	if in.TTL > 0 {
		b.Expires = b.Created.Add(time.Duration(in.TTL) * time.Second)
	}
	image, entry := s.image, ""
	var args []string
	var err error
	if s.backend == "docker" {
		if in.Template != s.template {
			tpl, ok := s.templates.resolve(in.Template)
			if !ok {
				fail(w, 404, "template_not_found", "No ready template with this ID or name")
				return
			}
			image, entry, b.Template = tpl.image(), tpl.Entrypoint, tpl.ID
			if b.CPU == 0 {
				b.CPU = tpl.CPU
			}
			if b.RAM == 0 {
				b.RAM = tpl.RAM
			}
			if b.Disk == 0 {
				b.Disk = tpl.Disk
			}
		}
		if b.CPU == 0 {
			b.CPU = 2
		}
		if b.RAM == 0 {
			b.RAM = 4096
		}
		for _, mount := range in.Volumes {
			if s.busy(mount.Volume, mount.Share == "node") {
				fail(w, 409, "volume_busy", "Volume already mounted")
				return
			}
		}
		if len(in.Volumes) > 0 {
			args, b.Mounts, b.Failures, err = s.volumes.mounts(in.Volumes)
			if err != nil {
				fail(w, 400, "invalid_volume", err.Error())
				return
			}
			for _, m := range b.Mounts {
				m["sandbox_id"] = b.ID
			}
		}
	} else {
		b.Env = env
	}
	if err = os.MkdirAll(filepath.Join(s.path(b.ID), "workspace"), 0700); err == nil {
		err = s.save(b)
	}
	if err != nil {
		fail(w, 500, "storage_error", "Could not persist sandbox")
		return
	}
	if s.backend == "docker" {
		err = s.boot(b, image, entry, env, args, s.internet && (in.Internet == nil || *in.Internet))
	} else {
		ctx, cancel := context.WithTimeout(r.Context(), 5*time.Second)
		defer cancel()
		err = localCommand(ctx, filepath.Join(s.path(b.ID), "workspace"), nil, []string{"/bin/true"}).Run()
	}
	if err != nil {
		if cleanup := s.remove(b); cleanup != nil {
			s.boxes[b.ID] = b
		}
		fail(w, 503, "provision_failed", "Check backend availability and the configured image or namespace permissions")
		return
	}
	b.running()
	exposed := []map[string]any{}
	for _, p := range in.Expose {
		exposed = append(exposed, s.expose(b, p))
	}
	s.boxes[b.ID] = b
	if err = s.save(b); err != nil {
		_ = s.remove(b)
		fail(w, 500, "storage_error", "Could not save sandbox")
		return
	}
	resp := s.view(b)
	resp["exposed"] = exposed
	writeJSON(w, 201, resp)
}

func (s *service) named(name string) bool {
	for _, other := range s.boxes {
		if other.Name == name {
			return true
		}
	}
	return false
}

func (s *service) list(w http.ResponseWriter, r *http.Request) {
	s.mu.Lock()
	defer s.mu.Unlock()
	q := r.URL.Query()
	limit, offset := 50, 0
	var err error
	if q.Has("limit") {
		limit, err = strconv.Atoi(q.Get("limit"))
	}
	if err == nil && q.Has("offset") {
		offset, err = strconv.Atoi(q.Get("offset"))
	}
	if err != nil || limit < 1 || limit > 200 || offset < 0 {
		fail(w, 400, "invalid_pagination", "Invalid page")
		return
	}
	boxes := []*box{}
	for _, b := range s.boxes {
		if st := q.Get("state"); st != "" && b.State != st {
			continue
		}
		if runtime := q.Get("runtime"); runtime != "" && runtime != b.Backend {
			continue
		}
		if name := q.Get("name"); name != "" && b.Name != name {
			continue
		}
		boxes = append(boxes, b)
	}
	sort.Slice(boxes, func(i, j int) bool { return boxes[i].Created.After(boxes[j].Created) })
	start := min(len(boxes), offset)
	end := min(len(boxes), start+limit)
	rows := make([]map[string]any, 0, end-start)
	for _, b := range boxes[start:end] {
		rows = append(rows, s.view(b))
	}
	if q.Get("paginated") == "true" {
		writeJSON(w, 200, map[string]any{"rows": rows, "limit": limit, "offset": offset, "total": len(boxes), "has_more": end < len(boxes)})
		return
	}
	writeJSON(w, 200, rows)
}
