package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"
)

func testService(t *testing.T, backend string) *service {
	t.Helper()
	dir := filepath.Join(t.TempDir(), "data")
	s, err := newService(config{dir: dir, key: randomID(), backend: backend, origin: "http://example.test", template: "default"})
	if err != nil {
		t.Fatal(err)
	}
	return s
}

func request(h http.Handler, method, path, body, key, idem string) *httptest.ResponseRecorder {
	r := httptest.NewRequest(method, path, strings.NewReader(body))
	if key != "" {
		r.Header.Set("Authorization", "Bearer "+key)
	}
	if idem != "" {
		r.Header.Set("Idempotency-Key", idem)
	}
	w := httptest.NewRecorder()
	h.ServeHTTP(w, r)
	return w
}

func TestAPI(t *testing.T) {
	s := testService(t, "local")
	h := s.handler()
	const base = "/v1/sandboxes"
	check := func(method, path, body string, status int) *httptest.ResponseRecorder {
		t.Helper()
		w := request(h, method, path, body, s.key, "")
		if w.Code != status {
			t.Fatalf("%s %s got %d: %s", method, path, w.Code, w.Body)
		}
		return w
	}
	if request(h, "POST", base, "{}", "", "").Code != 401 {
		t.Fatal("missing auth")
	}
	if request(h, "GET", base, "", "invalid", "").Code != 401 {
		t.Fatal("incorrect auth")
	}
	check("POST", base, `{"image":"arbitrary"}`, 400)
	check("POST", base, `{"expose":[{"port":8000}]}`, 501)
	check("POST", base, `{"allow_internet_access":true}`, 400)
	check("POST", base, `{"backend":"docker"}`, 400)
	check("POST", base, `{"name":"bad"}{}`, 400)
	const body = `{"name":"one","envVars":{"KEY":"guest-only-secret"},"auto_stop_minutes":1,"ttl_seconds":600}`
	const idem = "repeated-create"
	var wg sync.WaitGroup
	ids := make(chan string, 5)
	for range 5 {
		wg.Go(func() {
			res := request(h, "POST", base+"?wait_for_state=running", body, s.key, idem)
			var row struct {
				ID       string
				Replayed bool
			}
			if json.Unmarshal(res.Body.Bytes(), &row) != nil || row.ID == "" || (res.Code != 201 && !(res.Code == 200 && row.Replayed)) || strings.Contains(res.Body.String(), "guest-only-secret") {
				t.Errorf("unexpected create: %s", res.Body)
			}
			ids <- row.ID
		})
	}
	wg.Wait()
	close(ids)
	id := <-ids
	for other := range ids {
		if other != id {
			t.Fatal("duplicate sandbox")
		}
	}
	if request(h, "POST", base, "{}", s.key, idem).Code != 409 {
		t.Fatal("changed body must conflict")
	}
	check("POST", base, body, 409)
	url := base + "/" + id
	if !strings.Contains(check("GET", base+"?state=running&paginated=true&limit=2", "", 200).Body.String(), `"total":1`) {
		t.Fatal("wrong list")
	}
	check("POST", url+"/exec", `{"cmd":["echo",4]}`, 400)
	check("PUT", url+"/files/atomic?path=/workspace/a", "abcdef", 200)
	r := check("GET", url+"/files?path=/workspace/a&offset=2&limit=2", "", 200)
	if r.Body.String() != "cd" || r.Header().Get("X-Total-Bytes") != "6" || r.Header().Get("X-Pt-Eof") != "false" {
		t.Fatal("broken range read")
	}
	check("PATCH", url, `{"auto_resume":false,"name":"renamed"}`, 200)
	s.sweep(time.Now().Add(2 * time.Minute))
	check("POST", url+"/exec", `{"cmd":"true"}`, 409)
	check("POST", url+"/start", "", 200)
	restored, err := newService(s.config)
	if err != nil {
		t.Fatal(err)
	}
	h = restored.handler()
	result := check("POST", url+"/exec", `{"cmd":"printf %s \"$KEY\"; cat /workspace/a"}`, 200)
	if !strings.Contains(result.Body.String(), "guest-only-secretabcdef") {
		t.Fatal("restart lost data", result.Body)
	}
	check("POST", url+"/archive", "", 200)
	check("POST", url+"/exec?resume=true", `{"cmd":"true"}`, 200)
	restored.sweep(time.Now().Add(11 * time.Minute))
	check("GET", url, "", 404)
	if _, err := os.Stat(restored.path(id)); !os.IsNotExist(err) {
		t.Fatal("TTL did not clean up")
	}
}

func TestPreview(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Has("t") || r.Header.Get("X-Pt-Preview-Token") != "" || r.Header.Get("Referer") != "" {
			t.Error("preview leaked credentials")
		}
		if r.URL.Path == "/socket" {
			conn, rw, err := w.(http.Hijacker).Hijack()
			if err != nil {
				t.Error(err)
				return
			}
			defer conn.Close()
			fmt.Fprint(rw, "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
			rw.Flush()
			line, _ := rw.ReadString('\n')
			fmt.Fprint(conn, line)
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, r.URL.EscapedPath(), "?", r.URL.RawQuery, " ", r.Header.Get("Authorization"))
	}))
	defer upstream.Close()
	ip, ps, _ := net.SplitHostPort(upstream.Listener.Addr().String())
	port, _ := strconv.Atoi(ps)
	s := testService(t, "docker")
	b := &box{ID: randomID(), Backend: "docker", State: "running", IP: ip, Ports: map[int]string{}}
	if err := os.MkdirAll(s.path(b.ID), 0700); err != nil {
		t.Fatal(err)
	}
	s.boxes[b.ID] = b
	h := s.handler()
	url := "/preview/" + b.ID + "/" + ps
	token := s.expose(b, exposure{Port: port})["token"].(string)
	other := s.expose(b, exposure{Port: port})["token"].(string)
	expired := s.token(b, port, time.Now().Unix()-10, randomID())
	get := func(tok string, status int) {
		t.Helper()
		r := httptest.NewRequest("GET", url+"/agent/a%2Fb?z=3&t="+tok+"&t=client", nil)
		r.Header.Set("X-Pt-Preview-Token", other)
		r.Header.Set("Referer", url+"?t="+other)
		r.Header.Set("Authorization", "Bearer guest")
		w := httptest.NewRecorder()
		h.ServeHTTP(w, r)
		if w.Code != status || (status == 200 && w.Body.String() != "/agent/a%2Fb?z=3 Bearer guest") {
			t.Fatalf("preview %d: %s", w.Code, w.Body)
		}
	}
	get(token, 200)
	get(expired, 403)
	get("invalid", 403)
	if request(h, "POST", "/v1/sandboxes/"+b.ID+"/expose/revoke", fmt.Sprintf(`{"token":%q}`, token), s.key, "").Code != 200 {
		t.Fatal("revoke failed")
	}
	get(token, 403)
	get(other, 200)
	edge := httptest.NewServer(h)
	defer edge.Close()
	conn, err := net.DialTimeout("tcp", edge.Listener.Addr().String(), time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	conn.SetDeadline(time.Now().Add(3 * time.Second))
	fmt.Fprintf(conn, "GET %s/socket?t=%s HTTP/1.1\r\nHost: test\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n", url, other)
	rd := bufio.NewReader(conn)
	resp, err := http.ReadResponse(rd, nil)
	if err != nil || resp.StatusCode != 101 {
		t.Fatal("upgrade failed", err)
	}
	io.WriteString(conn, "hello\n")
	if line, err := rd.ReadString('\n'); line != "hello\n" || err != nil {
		t.Fatal("bidirectional transport failed", err)
	}
}
