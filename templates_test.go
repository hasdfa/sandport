package main

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"strings"
	"testing"
	"time"
)

func templateContext(t *testing.T, name string) []byte {
	t.Helper()
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	tw := tar.NewWriter(gz)
	body := "FROM scratch\nCOPY " + name + " /test\n"
	if err := tw.WriteHeader(&tar.Header{Name: "./" + name, Size: int64(len(body)), Mode: 0644}); err != nil {
		t.Fatal(err)
	}
	if _, err := tw.Write([]byte(body)); err != nil {
		t.Fatal(err)
	}
	if err := tw.Close(); err != nil {
		t.Fatal(err)
	}
	if err := gz.Close(); err != nil {
		t.Fatal(err)
	}
	return buf.Bytes()
}

func templateAPI(t *testing.T, dir string, enabled bool) (*templates, func(string, string, []byte, int) string) {
	t.Helper()
	store, err := newTemplates(dir, "https://builder.example", enabled)
	if err != nil {
		t.Fatal(err)
	}
	mux := http.NewServeMux()
	store.register(mux)
	return store, func(method, path string, body []byte, want int) string {
		t.Helper()
		w := httptest.NewRecorder()
		mux.ServeHTTP(w, httptest.NewRequest(method, path, bytes.NewReader(body)))
		if w.Code != want {
			t.Fatalf("%s %s got %d: %s, expected %d", method, path, w.Code, w.Body, want)
		}
		return w.Body.String()
	}
}

func TestTemplateCapabilities(t *testing.T) {
	_, disabled := templateAPI(t, t.TempDir(), false)
	disabled("POST", "/v1/templates/from-build/presign", nil, 501)
	disabled("POST", "/v1/templates/from-build", nil, 501)
	store, api := templateAPI(t, t.TempDir(), true)
	presign := func() string {
		var data map[string]string
		if err := json.Unmarshal([]byte(api("POST", "/v1/templates/from-build/presign", nil, 200)), &data); err != nil {
			t.Fatal(err)
		}
		return data["upload_url"]
	}
	url := presign()
	api("PUT", strings.Split(url, "?")[0], nil, 403)
	api("PUT", url, []byte("plain text"), 400)
	api("PUT", url, nil, 403)
	url = presign()
	mux := http.NewServeMux()
	store.register(mux)
	req := httptest.NewRequest("PUT", url, nil)
	req.ContentLength = maxUpload + 1
	w := httptest.NewRecorder()
	mux.ServeHTTP(w, req)
	if w.Code != 413 {
		t.Fatal("unbounded upload")
	}
	api("PUT", url, nil, 403)
	url = presign()
	api("PUT", url, templateContext(t, "Dockerfile"), 200)
	key := strings.Split(strings.Split(url, "/upload/")[1], "?")[0]
	api("POST", "/v1/templates/from-patch", []byte(fmt.Sprintf(`{"files":[{"s3_key":"%s"}]}`, key)), 501)
	api("POST", "/v1/templates/from-build", []byte(fmt.Sprintf(`{"name":"demo","context_s3_key":"%s"}`, key)), 400)
	for range 4 {
		presign()
	}
	api("POST", "/v1/templates/from-build/presign", nil, 429)
	api("POST", "/v1/templates/from-patch", nil, 501)
}

func TestTemplateInterruptedBuild(t *testing.T) {
	dir := t.TempDir()
	store, _ := templateAPI(t, dir, true)
	row := templateRow{ID: "tpl_" + randomID(), Name: "demo", State: "building"}
	if err := store.save(row); err != nil {
		t.Fatal(err)
	}
	_, api := templateAPI(t, dir, true)
	if got := api("GET", "/v1/templates/"+row.ID, nil, 200); !strings.Contains(got, `"state":"failed"`) {
		t.Fatal(got)
	}
}

func TestTemplateLifecycle(t *testing.T) {
	for _, real := range []bool{false, true} {
		t.Run(map[bool]string{false: "InvalidArchive", true: "Docker"}[real], func(t *testing.T) {
			if real && os.Getenv("SANDBOX_DOCKER_TEST") != "1" {
				t.Skip("set SANDBOX_DOCKER_TEST=1 for Docker")
			}
			dir := t.TempDir()
			store, api := templateAPI(t, dir, true)
			var data map[string]string
			if err := json.Unmarshal([]byte(api("POST", "/v1/templates/from-build/presign", []byte("{}"), 200)), &data); err != nil {
				t.Fatal(err)
			}
			url, key := data["upload_url"], data["context_s3_key"]
			if !strings.HasPrefix(url, "https://builder.example/upload/"+key+"?signature=") {
				t.Fatal("wrong upload origin or capability")
			}
			name := ".kortix-snapshot.Dockerfile"
			if !real {
				name = "../Dockerfile"
			}
			api("PUT", url, templateContext(t, name), 200)
			api("PUT", url, nil, 403)
			body := []byte(fmt.Sprintf(`{"name":"demo","context_s3_key":"%s","dockerfile":".kortix-snapshot.Dockerfile","entrypoint":"/usr/local/bin/kortix-entrypoint","default_cpu":1}`, key))
			api("POST", "/v1/templates/from-build", bytes.Replace(body, []byte(".kortix-snapshot.Dockerfile"), []byte("../Dockerfile"), 1), 400)
			var row templateRow
			if err := json.Unmarshal([]byte(api("POST", "/v1/templates/from-build", body, 200)), &row); err != nil {
				t.Fatal(err)
			}
			if row.ID == "" || row.State != "building" {
				t.Fatalf("unexpected build response %+v", row)
			}
			api("POST", "/v1/templates/from-build", body, 400)
			url = "/v1/templates/" + row.ID
			end := time.Now().Add(45 * time.Second)
			for row.State == "building" && time.Now().Before(end) {
				time.Sleep(25 * time.Millisecond)
				if err := json.Unmarshal([]byte(api("GET", url, nil, 200)), &row); err != nil {
					t.Fatal(err)
				}
			}
			if real {
				if row.State != "ready" {
					t.Fatalf("build failed %+v", row)
				}
				found, ok := store.resolve("demo")
				image := found.image()
				if !ok || image != row.image() || found.Entrypoint != row.Entrypoint || found.CPU != 1 {
					t.Fatal("unexpected template resolution")
				}
				t.Cleanup(func() { _ = exec.Command("docker", "image", "rm", "--no-prune", image).Run() })
				api("POST", url+"/prepare", []byte(`{"region":"elsewhere"}`), 400)
				if got := api("POST", url+"/prepare", []byte(`{"region":"local"}`), 200); !strings.Contains(got, `"status":"ready"`) {
					t.Fatal(got)
				}
				out, err := exec.Command("docker", "create", "--pull=never", "--network=none", image, "/test").Output()
				if err != nil {
					t.Fatal(err)
				}
				container := strings.TrimSpace(string(out))
				t.Cleanup(func() { _ = exec.Command("docker", "rm", container).Run() })
				if got := api("DELETE", url, nil, 409); !strings.Contains(got, `"in_use":1`) {
					t.Fatal(got)
				}
				if err := exec.Command("docker", "rm", container).Run(); err != nil {
					t.Fatal(err)
				}
			} else if row.State != "failed" || !strings.Contains(row.Logs, "[build failed]") {
				t.Fatalf("unexpected failure %+v", row)
			}
			store, api = templateAPI(t, dir, true)
			if _, ok := store.resolve(row.ID); ok != real {
				t.Fatal("wrong resolution after restart")
			}
			if got := api("GET", "/v1/templates?name=demo&limit=1&offset=0", nil, 200); !strings.Contains(got, row.ID) || strings.Contains(got, "build_logs") {
				t.Fatal(got)
			}
			for _, q := range []string{"offset=1", "name=other"} {
				if got := api("GET", "/v1/templates?"+q, nil, 200); strings.TrimSpace(got) != "[]" {
					t.Fatal(got)
				}
			}
			api("DELETE", url, nil, 200)
			api("GET", url, nil, 404)
			if entries, err := os.ReadDir(dir); err != nil || len(entries) != 0 {
				t.Fatalf("files left after cleanup: %v, %v", entries, err)
			}
		})
	}
}
