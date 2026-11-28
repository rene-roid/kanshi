package server

import (
	"bufio"
	"context"
	"encoding/json"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"testing/fstest"
	"time"

	"github.com/rene-roid/kanshi/internal/access"
	"github.com/rene-roid/kanshi/internal/config"
	"github.com/rene-roid/kanshi/internal/dockerstats"
	"github.com/rene-roid/kanshi/internal/history"
	"github.com/rene-roid/kanshi/internal/vitals"
)

var web = fstest.MapFS{
	"index.html": {Data: []byte(`<link href="/static/style.css"><script src="/static/app.js"></script>`)},
	"app.js":     {Data: []byte(strings.Repeat("console.log('kanshi');\n", 200))},
	"style.css":  {Data: []byte(strings.Repeat("body { color: red }\n", 200))},
}

func newServer(t *testing.T) *Server {
	t.Helper()
	cfg := config.Config{
		PollInterval:    time.Second,
		IdleTimeout:     time.Second,
		DockerHost:      "unix://" + filepath.Join(t.TempDir(), "no-docker.sock"),
		StorageRoots:    []string{t.TempDir()},
		StorageCPU:      100,
		TreeDepth:       2,
		AccessSource:    config.SourceDefault,
		File:            filepath.Join(t.TempDir(), config.FileName),
		StorageInterval: time.Hour,
	}
	s, err := New(cfg, web, "test", t.Logf)
	if err != nil {
		t.Fatal(err)
	}
	return s
}

func do(s *Server, method, target string, edit func(*http.Request)) *httptest.ResponseRecorder {
	r := httptest.NewRequest(method, target, nil)
	r.RemoteAddr = "127.0.0.1:50000"
	r.Host = "localhost:8100"
	if edit != nil {
		edit(r)
	}
	w := httptest.NewRecorder()
	s.Handler().ServeHTTP(w, r)
	return w
}

func TestStaticAssetsAreFingerprinted(t *testing.T) {
	s := newServer(t)
	index := do(s, "GET", "/", nil)
	body := index.Body.String()
	f := s.assets.files["app.js"]
	if !strings.Contains(body, `"/static/app.js?v=`+f.etag+`"`) {
		t.Fatalf("index does not reference the fingerprinted URL: %s", body)
	}
	if index.Header().Get("Cache-Control") != "no-cache" {
		t.Error("the page itself must always be revalidated")
	}

	js := do(s, "GET", "/static/app.js?v="+f.etag, func(r *http.Request) { r.Header.Set("Accept-Encoding", "gzip") })
	if !strings.Contains(js.Header().Get("Cache-Control"), "immutable") || js.Header().Get("Content-Encoding") != "gzip" {
		t.Errorf("headers = %v", js.Header())
	}
	if js.Header().Get("Content-Type") != "text/javascript; charset=utf-8" {
		t.Errorf("content type = %q", js.Header().Get("Content-Type"))
	}
	again := do(s, "GET", "/static/app.js?v="+f.etag, func(r *http.Request) { r.Header.Set("If-None-Match", js.Header().Get("ETag")) })
	if again.Code != http.StatusNotModified {
		t.Errorf("revalidation = %d, want 304", again.Code)
	}
	if do(s, "GET", "/static/nope.js", nil).Code != http.StatusNotFound {
		t.Error("unknown asset should 404")
	}
	if do(s, "GET", "/elsewhere", nil).Code != http.StatusNotFound {
		t.Error("unknown page should 404")
	}
}

func TestRescanNeedsTheDashboard(t *testing.T) {
	s := newServer(t)
	if w := do(s, "GET", "/api/storage/rescan", nil); w.Code != http.StatusMethodNotAllowed {
		t.Errorf("GET = %d", w.Code)
	}
	if w := do(s, "POST", "/api/storage/rescan", nil); w.Code != http.StatusForbidden {
		t.Errorf("POST without the header = %d", w.Code)
	}
	cross := func(r *http.Request) { r.Header.Set("X-Kanshi", "1"); r.Header.Set("Origin", "http://evil.example") }
	if w := do(s, "POST", "/api/storage/rescan", cross); w.Code != http.StatusForbidden {
		t.Errorf("cross-origin POST = %d", w.Code)
	}
	own := func(r *http.Request) { r.Header.Set("X-Kanshi", "1"); r.Header.Set("Origin", "http://localhost:8100") }
	if w := do(s, "POST", "/api/storage/rescan?root=0&path=", own); w.Code != http.StatusOK {
		t.Errorf("POST from the dashboard = %d", w.Code)
	}
}

func startAccess(t *testing.T, s *Server) {
	t.Helper()
	l, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	port := l.Addr().(*net.TCPAddr).Port
	l.Close()
	m := access.NewManager(port, &http.Server{Handler: http.NotFoundHandler()}, t.Logf)
	m.Interfaces = func() []access.Interface { return nil }
	if err := m.Apply(access.Mode{}); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(m.Close)
	s.access = m
}

func TestAccessChangeIsLocalOnly(t *testing.T) {
	s := newServer(t)
	startAccess(t, s)
	post := func(edit func(*http.Request)) *httptest.ResponseRecorder {
		return do(s, "POST", "/api/access", func(r *http.Request) {
			r.Header.Set("X-Kanshi", "1")
			r.Body = ioNopCloser(`{"mode":"tailscale"}`)
			if edit != nil {
				edit(r)
			}
		})
	}

	if w := post(func(r *http.Request) { r.RemoteAddr = "192.168.1.20:4000" }); w.Code != http.StatusForbidden {
		t.Errorf("from the LAN = %d", w.Code)
	}
	if w := post(func(r *http.Request) { r.Host = "attacker.example:8100" }); w.Code != http.StatusForbidden {
		t.Errorf("DNS-rebound host = %d", w.Code)
	}
	if w := post(func(r *http.Request) { r.Header.Del("X-Kanshi") }); w.Code != http.StatusForbidden {
		t.Errorf("without the header = %d", w.Code)
	}

	lan := do(s, "GET", "/api/access", func(r *http.Request) { r.RemoteAddr = "192.168.1.20:4000"; r.Host = "192.168.1.5:8100" })
	var st accessState
	json.Unmarshal(lan.Body.Bytes(), &st)
	if st.Editable || st.Reason == "" {
		t.Errorf("seen from the LAN the setting must be read-only: %+v", st)
	}

	w := post(nil)
	if w.Code != http.StatusOK {
		t.Fatalf("local change = %d %s", w.Code, w.Body)
	}
	json.Unmarshal(w.Body.Bytes(), &st)
	if st.Mode != "tailscale" || st.Source != config.SourceFile {
		t.Errorf("after change: %+v", st)
	}
	saved, _ := os.ReadFile(s.cfg.File)
	if !strings.Contains(string(saved), "KANSHI_ACCESS=tailscale") {
		t.Errorf("not persisted: %q", saved)
	}

	s.accessSource = config.SourceEnv
	if w := post(nil); w.Code != http.StatusConflict {
		t.Errorf("pinned by the environment = %d", w.Code)
	}
}

func TestStreamSendsFrames(t *testing.T) {
	s := newServer(t)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	s.base = ctx
	go s.Poll(ctx)

	ts := httptest.NewServer(s.Handler())
	defer ts.Close()
	resp, err := http.Get(ts.URL + "/api/stream")
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	sc := bufio.NewScanner(resp.Body)
	sc.Buffer(make([]byte, 1<<20), 1<<20)
	deadline := time.After(10 * time.Second)
	got := make(chan Frame, 1)
	go func() {
		for sc.Scan() {
			if data, ok := strings.CutPrefix(sc.Text(), "data: "); ok {
				var f Frame
				json.Unmarshal([]byte(data), &f)
				got <- f
				return
			}
		}
	}()
	select {
	case f := <-got:
		if f.Vitals == nil || f.Docker == nil || !f.Docker.Unavailable {
			t.Errorf("frame = %+v", f)
		}
	case <-deadline:
		t.Fatal("no frame within 10s")
	}
}

func TestIdlePollerDropsTheLastFrame(t *testing.T) {
	s := newServer(t)
	s.latest, s.payload = Frame{Error: "old"}, []byte(`{"error":"old"}`)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go s.Poll(ctx)

	deadline := time.Now().Add(10 * time.Second)
	for {
		s.mu.RLock()
		payload := s.payload
		s.mu.RUnlock()
		if payload == nil {
			return
		}
		if time.Now().After(deadline) {
			t.Fatal("an idle poller still hands out its last frame")
		}
		time.Sleep(20 * time.Millisecond)
	}
}

func ioNopCloser(s string) *nopBody { return &nopBody{strings.NewReader(s)} }

type nopBody struct{ *strings.Reader }

func (nopBody) Close() error { return nil }

func TestHistory(t *testing.T) {
	s := newServer(t)
	if body := do(s, "GET", "/api/history", nil).Body.String(); !strings.Contains(body, `"enabled":false`) {
		t.Fatalf("history off: %s", body)
	}
	if code := do(s, "GET", "/api/history/at?t=1", nil).Code; code != http.StatusNotFound {
		t.Errorf("a record with history off = %d, want 404", code)
	}

	h, err := history.Open(t.TempDir(), time.Hour, t.Logf)
	if err != nil {
		t.Fatal(err)
	}
	defer h.Close()
	s.historyMu.Lock()
	s.history = h
	s.historyMu.Unlock()
	now := time.Now()
	for i := range 3 {
		v := vitals.Sample{CPU: vitals.CPU{Percent: float64(10 * i)}}
		d := dockerstats.Result{Containers: []dockerstats.Container{{
			ID: "abc", Name: "web", Ports: []dockerstats.Port{{Public: 80, Private: 8080}},
		}}}
		frame := historyFrame(Frame{Vitals: &v, Docker: &d})
		if err := h.Add(now.Add(time.Duration(i-3)*time.Minute), v.CPU.Percent, 0, frame); err != nil {
			t.Fatal(err)
		}
	}

	var series struct {
		Enabled bool
		Points  [][3]float64
	}
	if err := json.Unmarshal(do(s, "GET", "/api/history", nil).Body.Bytes(), &series); err != nil {
		t.Fatal(err)
	}
	if !series.Enabled || len(series.Points) != 3 || series.Points[2][1] != 20 {
		t.Fatalf("series = %+v", series)
	}

	var at struct {
		T     int64
		Frame struct {
			Vitals vitals.Sample
			Docker dockerstats.Result
		}
	}
	target := "/api/history/at?dir=-1&t=" + strconv.FormatInt(int64(series.Points[2][0]), 10)
	if err := json.Unmarshal(do(s, "GET", target, nil).Body.Bytes(), &at); err != nil {
		t.Fatal(err)
	}
	if at.T != int64(series.Points[1][0]) || at.Frame.Vitals.CPU.Percent != 10 {
		t.Errorf("record before the last = %+v", at)
	}
	if c := at.Frame.Docker.Containers; len(c) != 1 || c[0].Name != "web" || c[0].Ports != nil {
		t.Errorf("recorded containers = %+v, want web without its ports", c)
	}
}

func TestHistoryToggleIsLocalOnly(t *testing.T) {
	s := newServer(t)
	s.cfg.HistoryDir = t.TempDir()
	s.cfg.HistoryInterval = time.Hour
	defer func() { s.historyMu.Lock(); s.stopHistory(); s.historyMu.Unlock() }()
	post := func(body string, edit func(*http.Request)) *httptest.ResponseRecorder {
		return do(s, "POST", "/api/history", func(r *http.Request) {
			r.Header.Set("X-Kanshi", "1")
			r.Body = ioNopCloser(body)
			if edit != nil {
				edit(r)
			}
		})
	}
	state := func(w *httptest.ResponseRecorder) historyState {
		var st historyState
		if err := json.Unmarshal(w.Body.Bytes(), &st); err != nil {
			t.Fatalf("%v: %s", err, w.Body)
		}
		return st
	}

	off := state(do(s, "GET", "/api/history", nil))
	if off.Enabled || !off.Editable || off.Days != historyDefaultDays {
		t.Errorf("before turning it on: %+v", off)
	}
	lan := state(do(s, "GET", "/api/history", func(r *http.Request) { r.RemoteAddr = "192.168.1.20:4000"; r.Host = "192.168.1.5:8100" }))
	if lan.Editable || lan.Reason == "" {
		t.Errorf("seen from the LAN the setting must be read-only: %+v", lan)
	}
	if w := post(`{"days":7}`, func(r *http.Request) { r.RemoteAddr = "192.168.1.20:4000" }); w.Code != http.StatusForbidden {
		t.Errorf("from the LAN = %d", w.Code)
	}
	if w := post(`{"days":7}`, func(r *http.Request) { r.Header.Del("X-Kanshi") }); w.Code != http.StatusForbidden {
		t.Errorf("without the header = %d", w.Code)
	}
	if w := post(`{"days":-1}`, nil); w.Code != http.StatusBadRequest {
		t.Errorf("negative days = %d", w.Code)
	}

	w := post(`{"days":7}`, nil)
	if st := state(w); w.Code != http.StatusOK || !st.Enabled || st.Days != 7 {
		t.Fatalf("turning it on = %d %+v", w.Code, st)
	}
	if s.historyStore() == nil {
		t.Fatal("no store after turning history on")
	}
	if st := state(do(s, "GET", "/api/history", nil)); !st.Enabled || st.Points == nil {
		t.Errorf("timeline while on: %+v", st)
	}
	saved, _ := os.ReadFile(s.cfg.File)
	if !strings.Contains(string(saved), "KANSHI_HISTORY_DAYS=7") {
		t.Errorf("not persisted: %q", saved)
	}

	w = post(`{"days":0}`, nil)
	if st := state(w); w.Code != http.StatusOK || st.Enabled || s.historyStore() != nil {
		t.Fatalf("turning it off = %d %+v", w.Code, st)
	}
	saved, _ = os.ReadFile(s.cfg.File)
	if !strings.Contains(string(saved), "KANSHI_HISTORY_DAYS=0") {
		t.Errorf("not persisted: %q", saved)
	}

	s.historySrc = config.SourceEnv
	if w := post(`{"days":7}`, nil); w.Code != http.StatusConflict {
		t.Errorf("pinned by the environment = %d", w.Code)
	}
}

func TestAllowedHost(t *testing.T) {
	extra := []string{"kanshi.example.com"}
	for host, want := range map[string]bool{
		"localhost:8100":                       true,
		"127.0.0.1:8100":                       true,
		"[::1]:8100":                           true,
		"192.168.1.5:8100":                     true,
		"100.101.102.103":                      true,
		"homeserver:8100":                      true,
		"HomeServer.local:8100":                true,
		"homeserver.home.arpa":                 true,
		"homeserver.tail7ec1d9.ts.net.":        true,
		"dash.localhost:8100":                  true,
		"kanshi.example.com":                   true,
		"attacker.example:8100":                false,
		"homeserver.attacker.example":          false,
		"localhost.attacker.example":           false,
		"homeserver.example.com.attacker.test": false,
	} {
		if got := allowedHost(host, "homeserver", extra); got != want {
			t.Errorf("allowedHost(%q) = %v, want %v", host, got, want)
		}
	}
}

// A page on another domain rebound to this machine's address must not be
// able to read the dashboard's data, which includes file names.
func TestRebindingHostIsRefused(t *testing.T) {
	s := newServer(t)
	rebound := do(s, "GET", "/api/config", func(r *http.Request) { r.Host = "attacker.example:8100" })
	if rebound.Code != http.StatusForbidden {
		t.Fatalf("attacker Host got %d, want 403", rebound.Code)
	}
	lan := do(s, "GET", "/api/config", func(r *http.Request) { r.RemoteAddr = "192.168.1.20:4000"; r.Host = "192.168.1.5:8100" })
	if lan.Code != http.StatusOK {
		t.Fatalf("LAN IP Host got %d, want 200", lan.Code)
	}
}

// A crash in the middle of saving a setting leaves its temporary file next to
// the settings file. Starting again clears them out, and nothing else.
func TestStartupRemovesLeftoverTempFiles(t *testing.T) {
	dir := t.TempDir()
	old := time.Now().Add(-time.Hour)
	files := map[string]bool{ // name -> still there after startup
		config.FileName:      true,
		".kanshi-123.env":    false,
		".kanshi-456.tmp":    false,
		".kanshi-fresh.env":  true, // a save under way right now
		"notes.env":          true,
		".kanshi-mine.other": true,
	}
	for name := range files {
		p := filepath.Join(dir, name)
		if err := os.WriteFile(p, []byte("x"), 0o644); err != nil {
			t.Fatal(err)
		}
		if name != ".kanshi-fresh.env" {
			os.Chtimes(p, old, old)
		}
	}
	cfg := newServer(t).cfg
	cfg.File = filepath.Join(dir, config.FileName)
	if _, err := New(cfg, web, "test", t.Logf); err != nil {
		t.Fatal(err)
	}
	for name, kept := range files {
		_, err := os.Stat(filepath.Join(dir, name))
		if there := err == nil; there != kept {
			t.Errorf("%s: there = %v after startup, want %v", name, there, kept)
		}
	}
}
