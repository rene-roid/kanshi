package server

import (
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/rene-roid/kanshi/internal/dockerstats"
)

// fakeDocker answers the calls a sample makes, counting them. The listing
// is slow, so concurrent samples overlap the way they do against a busy daemon.
type fakeDocker struct {
	lists, stats, inspects atomic.Int64
}

func startFakeDocker(t *testing.T, containers int) (*fakeDocker, string) {
	t.Helper()
	f := &fakeDocker{}
	sock := filepath.Join(t.TempDir(), "d.sock")
	l, err := net.Listen("unix", sock)
	if err != nil {
		t.Fatal(err)
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/v1.43/containers/json", func(w http.ResponseWriter, r *http.Request) {
		f.lists.Add(1)
		time.Sleep(300 * time.Millisecond)
		var b strings.Builder
		b.WriteString("[")
		for i := range containers {
			if i > 0 {
				b.WriteString(",")
			}
			fmt.Fprintf(&b, `{"Id":"%064d","Names":["/c%d"],"Image":"img","State":"running","Status":"Up 1 hour","Created":1,"Labels":{},"Ports":[]}`, i, i)
		}
		b.WriteString("]")
		io.WriteString(w, b.String())
	})
	mux.HandleFunc("/v1.43/containers/", func(w http.ResponseWriter, r *http.Request) {
		if strings.HasSuffix(r.URL.Path, "/json") {
			f.inspects.Add(1)
			io.WriteString(w, `{"RestartCount":2,"State":{}}`)
			return
		}
		f.stats.Add(1)
		fmt.Fprintf(w, `{"cpu_stats":{"cpu_usage":{"total_usage":1},"system_cpu_usage":%d,"online_cpus":4},"memory_stats":{"usage":1000,"limit":2000}}`, time.Now().UnixNano())
	})
	srv := &http.Server{Handler: mux}
	go srv.Serve(l)
	t.Cleanup(func() { srv.Close() })
	return f, "unix://" + sock
}

// With nobody watching there is no latest frame, and each REST read has to
// sample. Ten at once must share one sample, not run ten Docker passes.
func TestConcurrentRestReadsShareOneSample(t *testing.T) {
	fd, host := startFakeDocker(t, 31)
	s := newServer(t)
	s.cfg.DockerHost = host
	s.docker = dockerstats.New(s.cfg)
	ts := httptest.NewServer(s.Handler())
	defer ts.Close()

	var wg sync.WaitGroup
	counts := make([]int, 10)
	for i := range counts {
		path := "/api/containers"
		if i%2 == 1 {
			path = "/api/vitals"
		}
		wg.Add(1)
		go func() {
			defer wg.Done()
			resp, err := http.Get(ts.URL + path)
			if err != nil {
				t.Error(err)
				return
			}
			defer resp.Body.Close()
			if path == "/api/vitals" {
				counts[i] = -1
				return
			}
			var d dockerstats.Result
			if err := json.NewDecoder(resp.Body).Decode(&d); err != nil {
				t.Error(err)
			}
			counts[i] = len(d.Containers)
		}()
	}
	wg.Wait()

	if n := fd.lists.Load(); n != 1 {
		t.Errorf("10 concurrent reads listed containers %d times, want 1", n)
	}
	if n := fd.stats.Load(); n != 31 {
		t.Errorf("10 concurrent reads made %d stats calls, want 31", n)
	}
	// The first pass inspects only its share of the containers, once.
	if n := fd.inspects.Load(); n != 3 {
		t.Errorf("10 concurrent reads made %d inspect calls, want 3 (a twelfth of 31, rounded up)", n)
	}
	for i, n := range counts {
		if n != 31 && n != -1 {
			t.Errorf("read %d saw %d containers, want 31", i, n)
		}
	}
}
