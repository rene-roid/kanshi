package server

import (
	"compress/gzip"
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"runtime"
	"strings"
	"testing"
	"time"
)

func openStream(t *testing.T, url string) *http.Response {
	t.Helper()
	req, _ := http.NewRequest("GET", url+"/api/stream", nil)
	req.Header.Set("Accept-Encoding", "gzip")
	// The timeout ends a stream that should have been refused but was not.
	c := &http.Client{Timeout: 10 * time.Second, Transport: &http.Transport{DisableCompression: true}}
	resp, err := c.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	return resp
}

func TestStreamsAreCapped(t *testing.T) {
	s := newServer(t)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	s.base = ctx
	ts := httptest.NewServer(s.Handler())
	defer ts.Close()

	var open []*http.Response
	defer func() {
		for _, r := range open {
			r.Body.Close()
		}
	}()
	for i := range maxStreams {
		resp := openStream(t, ts.URL)
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("stream %d = %d, want 200", i+1, resp.StatusCode)
		}
		open = append(open, resp)
	}

	over := openStream(t, ts.URL)
	body, _ := io.ReadAll(over.Body)
	over.Body.Close()
	if over.StatusCode != http.StatusServiceUnavailable || !strings.Contains(string(body), "too many open dashboards") {
		t.Fatalf("stream %d = %d %q, want 503 with a reason", maxStreams+1, over.StatusCode, body)
	}
	if got := s.streams.Load(); got != maxStreams {
		t.Errorf("a refused stream still counts: %d open, want %d", got, maxStreams)
	}

	// Closing one frees its place.
	open[0].Body.Close()
	open = open[1:]
	deadline := time.Now().Add(5 * time.Second)
	for s.streams.Load() != maxStreams-1 {
		if time.Now().After(deadline) {
			t.Fatalf("%d streams still counted after one closed", s.streams.Load())
		}
		time.Sleep(10 * time.Millisecond)
	}
	again := openStream(t, ts.URL)
	open = append(open, again)
	if again.StatusCode != http.StatusOK {
		t.Errorf("stream after one closed = %d, want 200", again.StatusCode)
	}
}

// An EventSource reconnects whenever its tab comes back or the network blips.
// Each reconnect must not cost a fresh ~0.7 MB compressor.
func TestStreamReusesGzipWriters(t *testing.T) {
	s := newServer(t)
	h := s.Handler()
	gone, cancel := context.WithCancel(context.Background())
	cancel()
	connect := func() *httptest.ResponseRecorder {
		r := httptest.NewRequest("GET", "/api/stream", nil).WithContext(gone)
		r.RemoteAddr, r.Host = "127.0.0.1:50000", "localhost:8100"
		r.Header.Set("Accept-Encoding", "gzip")
		w := httptest.NewRecorder()
		h.ServeHTTP(w, r)
		return w
	}

	w := connect()
	zr, err := gzip.NewReader(w.Body)
	if err != nil {
		t.Fatal(err)
	}
	if got, _ := io.ReadAll(zr); string(got) != ": hello\n\n" {
		t.Fatalf("stream body = %q, want the hello comment", got)
	}

	var m0, m1 runtime.MemStats
	runtime.ReadMemStats(&m0)
	fresh, _ := gzip.NewWriterLevel(io.Discard, gzip.BestSpeed)
	_, _ = fresh.Write([]byte(": hello\n\n")) // the compressor is allocated on first use
	_ = fresh.Flush()
	runtime.ReadMemStats(&m1)
	runtime.KeepAlive(fresh)
	writer := m1.TotalAlloc - m0.TotalAlloc

	const n = 40
	runtime.ReadMemStats(&m0)
	for range n {
		connect()
	}
	runtime.ReadMemStats(&m1)
	per := (m1.TotalAlloc - m0.TotalAlloc) / n
	t.Logf("a gzip writer allocates %d KB; a stream connect allocates %d KB", writer>>10, per>>10)
	if per > writer/2 {
		t.Errorf("each stream connect allocates %d KB, close to a fresh %d KB writer", per>>10, writer>>10)
	}
}
