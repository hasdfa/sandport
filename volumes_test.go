package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func volumeAPI(t *testing.T, dir string, busy func(string) bool) (*volumes, func(string, string, string, int) string) {
	t.Helper()
	v, err := newVolumes(dir, busy)
	if err != nil {
		t.Fatal(err)
	}
	mux := http.NewServeMux()
	v.register(mux)
	return v, func(method, path, body string, want int) string {
		t.Helper()
		w := httptest.NewRecorder()
		mux.ServeHTTP(w, httptest.NewRequest(method, "/v1/volumes/"+path, strings.NewReader(body)))
		if w.Code != want {
			t.Errorf("%s %s: got %d %q, want %d", method, path, w.Code, w.Body, want)
		}
		return w.Body.String()
	}
}

func TestVolumeLifecycle(t *testing.T) {
	dir := t.TempDir()
	busy := true
	check := func(name string) bool { return busy && name == "files" }
	_, api := volumeAPI(t, dir, check)
	api("GET", "limits", "", 200)
	api("GET", "files", "", 404)
	var opened struct{ ID string }
	if err := json.Unmarshal([]byte(api("PUT", "files", `{"sync_mode":"drive"}`, 201)), &opened); err != nil || opened.ID == "" {
		t.Fatal(err)
	}
	_, api = volumeAPI(t, dir, check)
	if !strings.Contains(api("PUT", "files", "{}", 200), opened.ID) {
		t.Fatal("volume did not persist")
	}
	api("GET", "files/health?probe=false", "", 200)
	api("POST", "files/files/folder", `{"path":"/docs"}`, 201)
	const uri = "files/files/content?path=/docs/note"
	api("PUT", uri, "hello", 201)
	api("PUT", uri, "new", 409)
	api("PUT", uri+"&overwrite=true", "bye", 201)
	if got := api("GET", uri, "", 200); got != "bye" {
		t.Fatal(got)
	}
	api("GET", uri+"&at=old", "", 501)
	api("GET", "files/files/stat?path=/docs/note", "", 200)
	if got := api("GET", "files/files?recursive=true&limit=1", "", 200); !strings.Contains(got, `"next_cursor":"/docs"`) {
		t.Fatal(got)
	}
	if got := api("GET", "files/files?recursive=true&limit=1&cursor=/docs", "", 200); !strings.Contains(got, `"path":"/docs/note"`) {
		t.Fatal(got)
	}
	api("DELETE", "files", "", 409)
	api("DELETE", "files/files?path=/docs&recursive=true", "", 200)
	api("GET", uri, "", 404)
	busy = false
	api("DELETE", "files", "", 204)
	api("DELETE", "files?missing_ok=true", "", 204)
	api("GET", "files", "", 404)
}

func TestVolumeMounts(t *testing.T) {
	v, api := volumeAPI(t, t.TempDir(), func(string) bool { return false })
	api("PUT", "files", "{}", 201)
	dir, err := v.lookup("files")
	if err != nil {
		t.Fatal(err)
	}
	if err = os.Symlink(t.TempDir(), filepath.Join(dir, "external")); err != nil {
		t.Fatal(err)
	}
	api("PUT", "files/files/content?path=/../escape", "bad", 400)
	api("PUT", "files/files/content?path=/external/escape", "bad", 400)
	api("GET", "files/files/content?path=/external", "", 400)
	api("DELETE", "files/files?path=/&recursive=true", "", 400)
	api("PUT", "a%2fb", "{}", 400)
	for _, sub := range []string{"../secret", "/external", "/external/sub", "/bad,volume-opt=device=/home"} {
		if _, _, _, err := v.mounts(map[string]mountRequest{"/test": {Volume: "files", Subdir: sub}}); err == nil {
			t.Fatalf("accepted unsafe subdir %q", sub)
		}
	}
	if _, _, _, err := v.mounts(map[string]mountRequest{"/bad,volume-opt=device=/home": {Volume: "files"}}); err == nil {
		t.Fatal("accepted mount option injection")
	}
	optional := false
	args, rows, failures, err := v.mounts(map[string]mountRequest{
		"/drives/me": {Volume: "files", Subdir: "/private/user", ReadOnly: true, Share: "node"},
		"/other":     {Volume: "missing", Required: &optional},
	})
	if err != nil || len(rows) != 1 || len(failures) != 1 || failures[0]["code"] != "volume_not_found" || len(args) != 2 || !strings.Contains(args[1], "volume-subpath=private/user,readonly") || !strings.Contains(args[1], "device="+dir+",") {
		t.Fatalf("%v %v %v %v", args, rows, failures, err)
	}
	if _, _, _, err := v.mounts(map[string]mountRequest{"/workspace": {Volume: "missing"}}); err == nil {
		t.Fatal("required volume silently ignored")
	}
}

func TestVolumeDocker(t *testing.T) {
	if os.Getenv("SANDBOX_DOCKER_TEST") != "1" {
		t.Skip("set SANDBOX_DOCKER_TEST=1 for Docker")
	}
	image := os.Getenv("SANDBOX_TEST_IMAGE")
	if image == "" {
		image = "alpine:3.22"
	}
	v, api := volumeAPI(t, t.TempDir(), func(string) bool { return false })
	api("PUT", "files", "{}", 201)
	t.Cleanup(func() { api("DELETE", "files", "", 204) })
	api("PUT", "files/files/content?path=/private/note", "hello", 201)
	api("PUT", "files/files/content?path=/other", "unrelated", 201)
	mounts, _, _, err := v.mounts(map[string]mountRequest{"/drives/me": {Volume: "files", Subdir: "/private", Share: "node"}})
	if err != nil {
		t.Fatal(err)
	}
	args := append([]string{"run", "--rm", "--network=none", "--user=1000:1000", "--pull=never", "--entrypoint", "sh"}, mounts...)
	args = append(args, image, "-ec", `test ! -e /drives/me/other && test "$(cat /drives/me/note)" = hello && echo ok > /drives/me/answer`)
	if out, err := exec.CommandContext(t.Context(), "docker", args...).CombinedOutput(); err != nil {
		t.Fatalf("%s: %v", out, err)
	}
	if got := api("GET", "files/files/content?path=/private/answer", "", 200); got != "ok\n" {
		t.Fatal(got)
	}
}

func TestVolumeDeleteDuringReservation(t *testing.T) {
	checking := make(chan struct{})
	resume := make(chan struct{})
	v, api := volumeAPI(t, t.TempDir(), func(string) bool { close(checking); <-resume; return true })
	api("PUT", "work", "{}", 201)
	done := make(chan struct{})
	go func() {
		defer close(done)
		api("DELETE", "work", "", 409)
	}()
	<-checking
	_, _, _, err := v.mounts(map[string]mountRequest{"/workspace": {Volume: "work"}})
	close(resume)
	<-done
	if err == nil {
		t.Fatal("mount accepted during delete")
	}
	if _, _, _, err = v.mounts(map[string]mountRequest{"/workspace": {Volume: "work"}}); err != nil {
		t.Fatal(err)
	}
}
