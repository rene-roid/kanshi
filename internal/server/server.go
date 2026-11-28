// Package server wires the poller, the storage scanner and the HTTP surface
// together.
package server

import (
	"compress/gzip"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"io/fs"
	"net/http"
	"os"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/rene-roid/kanshi/internal/access"
	"github.com/rene-roid/kanshi/internal/config"
	"github.com/rene-roid/kanshi/internal/dockerstats"
	"github.com/rene-roid/kanshi/internal/history"
	"github.com/rene-roid/kanshi/internal/roots"
	"github.com/rene-roid/kanshi/internal/storage"
	"github.com/rene-roid/kanshi/internal/vitals"
)

// Frame is one push to the browser. Vitals and Docker are explicit nulls
// rather than omitted, because app.js tests each for truthiness. Storage is
// only the walk queue's status: the page refetches the folder it shows when
// a walk finishes, so nothing polls for it.
type Frame struct {
	Vitals  *vitals.Sample      `json:"vitals"`
	Docker  *dockerstats.Result `json:"docker"`
	Storage *storage.Status     `json:"storage"`
	Error   string              `json:"error,omitempty"`
}

// Server holds the shared state the poller writes and the handlers read.
type Server struct {
	cfg     config.Config
	version string
	logf    func(format string, args ...any)
	roots   *roots.Resolver
	vitals  *vitals.Reader
	docker  *dockerstats.Client
	storage *storage.Scanner
	assets  *assets
	// hostname is this machine's name, lower-cased, for checkHost.
	hostname string

	// base outlives any single request. Work that mutates shared state, such
	// as a sample, is started under it rather than the request context, so a
	// browser navigating away cannot abort it for everyone else.
	base context.Context

	mu       sync.RWMutex
	latest   Frame
	latestAt time.Time
	payload  []byte // latest, already marshalled, for newly connected streams
	subs     map[chan []byte]struct{}
	lastSee  time.Time

	// streams counts open /api/stream connections, against maxStreams.
	streams atomic.Int32

	// flight is the sample REST reads are waiting on while the poller is
	// idle, so a burst of them costs one Docker pass rather than one each.
	flightMu sync.Mutex
	flight   *flight

	// wake releases the poller from its idle sleep. Buffered by one so a
	// signal is never lost and no sender ever blocks.
	wake chan struct{}

	// access is set once Run starts listening. accessSource is where the
	// current mode came from, which decides whether the page may change it.
	access       *access.Manager
	accessMu     sync.Mutex
	accessSource config.Source
	saveOnce     sync.Once
	saveOK       bool

	// History can be turned on and off from the page, so the store is only
	// reached through historyStore. It is nil while history is off; days is
	// what is kept while it is on, and what the page offers while it is off.
	historyMu   sync.Mutex
	history     *history.Store
	historyStop func() // stops the recorder and waits for it
	historyDays float64
	historySrc  config.Source

	// OnReady, when set, runs once the dashboard is listening.
	OnReady func()
}

func New(cfg config.Config, web fs.FS, version string, logf func(string, ...any)) (*Server, error) {
	a, err := loadAssets(web, cfg.WebDir != "")
	if err != nil {
		return nil, err
	}
	for _, w := range cfg.Warnings {
		logf("warning: %s", w)
	}
	config.RemoveLeftovers(cfg.File)
	r := roots.NewResolver(cfg.StorageRoots, cfg.HostRoot)
	hostname, _ := os.Hostname()
	return &Server{
		hostname:     strings.ToLower(hostname),
		base:         context.Background(),
		cfg:          cfg,
		version:      version,
		logf:         logf,
		roots:        r,
		vitals:       vitals.New(r),
		docker:       dockerstats.New(cfg),
		storage:      storage.New(cfg, r, logf),
		historyDays:  defaultHistoryDays(cfg),
		historySrc:   cfg.HistorySource,
		assets:       a,
		subs:         make(map[chan []byte]struct{}),
		wake:         make(chan struct{}, 1),
		accessSource: cfg.AccessSource,
	}, nil
}

/* ── polling ────────────────────────────────────────────────────────────── */

// sampleOnce takes one reading of both halves at the same moment. The vitals
// read is pure /proc work, so it runs alongside the Docker round trips rather
// than adding its latency to them.
func (s *Server) sampleOnce(ctx context.Context) Frame {
	var host vitals.Sample
	var containers dockerstats.Result

	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		host = s.vitals.Sample()
	}()
	containers = s.sampleDocker(ctx)
	wg.Wait()

	scan := s.storage.Status()
	frame := Frame{Vitals: &host, Docker: &containers, Storage: &scan}
	payload, err := json.Marshal(frame)
	if err != nil {
		payload, _ = json.Marshal(Frame{Error: err.Error()})
	}
	s.mu.Lock()
	s.latest, s.payload, s.latestAt = frame, payload, time.Now()
	s.mu.Unlock()
	return frame
}

type flight struct {
	done  chan struct{}
	frame Frame
}

// current is the poller's latest frame, or, while it is idle, a sample
// shared with every other read that asks at the same time.
func (s *Server) current() Frame {
	s.mu.RLock()
	latest := s.latest
	s.mu.RUnlock()
	if latest.Vitals != nil {
		return latest
	}

	s.flightMu.Lock()
	if f := s.flight; f != nil {
		s.flightMu.Unlock()
		<-f.done
		return f.frame
	}
	f := &flight{done: make(chan struct{})}
	s.flight = f
	s.flightMu.Unlock()

	f.frame = s.sampleOnce(s.base)
	s.flightMu.Lock()
	s.flight = nil
	s.flightMu.Unlock()
	close(f.done)
	return f.frame
}

// sampleDocker bounds one Docker pass, so a daemon that accepts connections
// and then hangs costs the page its container list for a tick, not its CPU
// and memory numbers too.
func (s *Server) sampleDocker(ctx context.Context) dockerstats.Result {
	ctx, cancel := context.WithTimeout(ctx, max(s.cfg.PollInterval, 5*time.Second))
	defer cancel()
	return s.docker.Sample(ctx)
}

// seed fills the delta baselines so the first frame shows real numbers.
//
// Both CPU readings are differences against a previous sample, so a cold poller
// would otherwise publish a screen of zeros. One throwaway pass plus a short
// gap costs ~1s and makes the first frame the user sees correct.
func (s *Server) seed(ctx context.Context) {
	s.vitals.Prime()
	s.sampleDocker(ctx)
	select {
	case <-ctx.Done():
		return
	case <-time.After(time.Second):
	}
	s.vitals.Prime()
}

// Poll is the live loop. Once nobody has been connected for IdleTimeout it
// stops touching /proc and the Docker daemon entirely, and sleeps until a
// browser comes back.
func (s *Server) Poll(ctx context.Context) {
	timer := time.NewTimer(time.Hour)
	timer.Stop()
	defer timer.Stop()

	s.seed(ctx)
	idling := false
	for ctx.Err() == nil {
		if s.idle() {
			if !idling {
				// Sizes that were only being refreshed can wait until
				// someone is looking again.
				idling = true
				s.storage.Watching(false)
			}
			// Nobody is watching. The timer is only a safety net: waking
			// here does nothing but check again, and the baselines are only
			// re-seeded once a browser has actually come back.
			//
			// The last frame only gets older from here, so it is dropped: a
			// browser that comes back hours later waits the second it takes
			// to wake up rather than being shown containers and load from
			// whenever it left, marked live.
			s.mu.Lock()
			s.latest, s.payload = Frame{}, nil
			s.mu.Unlock()
			timer.Reset(time.Minute)
			select {
			case <-ctx.Done():
				return
			case <-timer.C:
			case <-s.wake:
			}
			timer.Stop()
			if !s.idle() {
				s.seed(ctx)
			}
			continue
		}
		if idling {
			idling = false
			s.storage.Watching(true)
		}

		s.sampleOnce(ctx)
		if ctx.Err() != nil {
			return
		}
		s.mu.RLock()
		payload := s.payload
		s.mu.RUnlock()
		s.broadcast(payload)

		timer.Reset(s.cfg.PollInterval)
		select {
		case <-ctx.Done():
			return
		case <-timer.C:
		}
	}
}

func (s *Server) idle() bool {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return len(s.subs) == 0 && time.Since(s.lastSee) > s.cfg.IdleTimeout
}

// touch records browser activity and wakes an idle poller.
func (s *Server) touch() {
	s.mu.Lock()
	s.lastSee = time.Now()
	s.mu.Unlock()
	signal(s.wake)
}

func signal(ch chan struct{}) {
	select {
	case ch <- struct{}{}:
	default: // already pending
	}
}

func (s *Server) broadcast(payload []byte) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	for ch := range s.subs {
		select {
		case ch <- payload:
		default:
			// The subscriber is behind. Drop its stale frame and hand it the
			// fresh one — a slow phone must never stall the poller.
			select {
			case <-ch:
			default:
			}
			select {
			case ch <- payload:
			default:
			}
		}
	}
}

/* ── handlers ───────────────────────────────────────────────────────────── */

func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /api/vitals", s.handleVitals)
	mux.HandleFunc("GET /api/containers", s.handleContainers)
	mux.HandleFunc("GET /api/storage", s.handleStorage)
	mux.HandleFunc("POST /api/storage/rescan", s.handleRescan)
	mux.HandleFunc("GET /api/storage/dir", s.handleStorageDir)
	mux.HandleFunc("GET /api/config", s.handleConfig)
	mux.HandleFunc("GET /api/access", s.handleAccess)
	mux.HandleFunc("POST /api/access", s.handleSetAccess)
	mux.HandleFunc("GET /api/stream", s.handleStream)
	mux.HandleFunc("GET /api/history", s.handleHistory)
	mux.HandleFunc("POST /api/history", s.handleSetHistory)
	mux.HandleFunc("GET /api/history/at", s.handleHistoryAt)
	mux.HandleFunc("GET /healthz", s.handleHealth)
	mux.HandleFunc("GET /static/", s.assets.serveStatic)
	mux.HandleFunc("GET /{$}", s.assets.serveIndex)
	return s.checkHost(mux)
}

// Responses larger than this are gzipped for clients that accept it. Below
// it the header overhead eats the saving.
const gzipMin = 1024

// gzipPool serves both plain responses and streams. A writer is ~0.7 MB, so
// an EventSource reconnecting every few seconds would otherwise make that much
// garbage each time.
var gzipPool = sync.Pool{New: func() any {
	w, _ := gzip.NewWriterLevel(io.Discard, gzip.BestSpeed)
	return w
}}

func getGzip(w io.Writer) *gzip.Writer {
	gz := gzipPool.Get().(*gzip.Writer)
	gz.Reset(w)
	return gz
}

// putGzip finishes the stream and pools the writer, pointed at io.Discard so
// the pool does not keep the last response alive.
func putGzip(gz *gzip.Writer) {
	_ = gz.Close()
	gz.Reset(io.Discard)
	gzipPool.Put(gz)
}

func acceptsGzip(r *http.Request) bool {
	return strings.Contains(r.Header.Get("Accept-Encoding"), "gzip")
}

func writeJSON(w http.ResponseWriter, r *http.Request, v any) {
	body, err := json.Marshal(v)
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	h := w.Header()
	h.Set("Content-Type", "application/json")
	h.Set("Cache-Control", "no-cache")
	h.Set("Vary", "Accept-Encoding")
	if len(body) < gzipMin || !acceptsGzip(r) {
		_, _ = w.Write(body)
		return
	}
	h.Set("Content-Encoding", "gzip")
	gz := getGzip(w)
	_, _ = gz.Write(body)
	putGzip(gz)
}

func (s *Server) handleVitals(w http.ResponseWriter, r *http.Request) {
	s.touch()
	writeJSON(w, r, s.current().Vitals)
}

func (s *Server) handleContainers(w http.ResponseWriter, r *http.Request) {
	s.touch()
	writeJSON(w, r, s.current().Docker)
}

func (s *Server) handleStorage(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, r, s.storage.Snapshot())
}

// handleStorageDir reads one directory and sizes its subfolders from the
// cache: /api/storage/dir?root=0&path=home/yuuki. Subfolders the cache is
// missing come back pending, and are walked in the background.
func (s *Server) handleStorageDir(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	root, err := strconv.Atoi(q.Get("root"))
	if err != nil {
		http.Error(w, "bad root", http.StatusBadRequest)
		return
	}
	listing, ok := s.storage.List(root, q.Get("path"))
	if !ok {
		http.Error(w, "no such root", http.StatusNotFound)
		return
	}
	writeJSON(w, r, listing)
}

// handleRescan re-walks the subfolders of one directory, named the same way
// as for handleStorageDir. It has to come from the dashboard itself: the
// custom header cannot be set by a plain form or an <img> on some other site,
// so a page you happen to visit cannot keep your disks busy.
func (s *Server) handleRescan(w http.ResponseWriter, r *http.Request) {
	if !sameOrigin(r) {
		http.Error(w, "forbidden", http.StatusForbidden)
		return
	}
	q := r.URL.Query()
	root, err := strconv.Atoi(q.Get("root"))
	if err != nil {
		http.Error(w, "bad root", http.StatusBadRequest)
		return
	}
	status, ok := s.storage.Rescan(root, q.Get("path"))
	if !ok {
		http.Error(w, "no such root", http.StatusNotFound)
		return
	}
	writeJSON(w, r, status)
}

func (s *Server) handleConfig(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, r, map[string]any{
		"version":          s.version,
		"os":               runtime.GOOS,
		"poll_interval":    s.cfg.PollInterval.Seconds(),
		"storage_interval": s.cfg.StorageInterval.Seconds(),
		"tree_depth":       s.cfg.TreeDepth,
	})
}

func (s *Server) handleHealth(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, r, map[string]bool{"ok": true})
}

// maxStreams bounds open live streams. Each holds a gzip writer and keeps the
// poller awake, and there is no login, so anyone who can reach the port could
// otherwise open them until kanshi runs out of memory. A household's phones
// and tabs come nowhere near it.
const maxStreams = 32

func (s *Server) handleStream(w http.ResponseWriter, r *http.Request) {
	if s.streams.Add(1) > maxStreams {
		s.streams.Add(-1)
		http.Error(w, "too many open dashboards; close one and reload", http.StatusServiceUnavailable)
		return
	}
	defer s.streams.Add(-1)

	ch := make(chan []byte, 1)
	s.mu.Lock()
	s.subs[ch] = struct{}{}
	s.mu.Unlock()
	s.touch()
	defer func() {
		s.mu.Lock()
		delete(s.subs, ch)
		s.mu.Unlock()
	}()

	h := w.Header()
	h.Set("Content-Type", "text/event-stream")
	h.Set("Cache-Control", "no-cache, no-transform")
	h.Set("X-Accel-Buffering", "no") // tell any reverse proxy not to buffer us
	h.Set("Connection", "keep-alive")

	// One gzip stream for the life of the connection. Consecutive frames are
	// nearly identical, and deflate's window spans several of them, so each
	// frame after the first shrinks to a few hundred bytes — a fraction of
	// what a phone on mobile data would otherwise pull every tick.
	var out io.Writer = w
	var gz *gzip.Writer
	if acceptsGzip(r) {
		h.Set("Content-Encoding", "gzip")
		h.Set("Vary", "Accept-Encoding")
		gz = getGzip(w)
		defer putGzip(gz)
		out = gz
	}
	w.WriteHeader(http.StatusOK)
	// Byte slices, so a frame goes out as is rather than being copied into a
	// string for every subscriber on every tick. A write that fails or stalls
	// ends the stream, so a vanished browser stops counting as a viewer.
	rc := http.NewResponseController(w)
	send := func(chunks ...[]byte) error {
		_ = rc.SetWriteDeadline(time.Now().Add(streamWriteTimeout))
		for _, c := range chunks {
			if _, err := out.Write(c); err != nil {
				return err
			}
		}
		if gz != nil {
			if err := gz.Flush(); err != nil {
				return err
			}
		}
		return rc.Flush()
	}

	// Hand the newcomer the last frame immediately, so a reconnecting phone
	// paints real numbers instead of waiting out a poll interval.
	s.mu.RLock()
	payload := s.payload
	s.mu.RUnlock()
	var err error
	if payload != nil {
		err = send(sseData, payload, sseEnd)
	} else {
		err = send(sseHello) // gets the headers and the gzip header out now
	}
	if err != nil {
		return
	}

	keepalive := time.NewTicker(25 * time.Second)
	defer keepalive.Stop()

	for {
		select {
		case <-r.Context().Done():
			return
		case <-s.base.Done():
			// A stream never ends on its own, so without this every shutdown
			// would sit out the full Shutdown grace period waiting on it.
			return
		case payload := <-ch:
			if send(sseData, payload, sseEnd) != nil {
				return
			}
			s.touch()
		case <-keepalive.C:
			// Keeps mobile proxies from closing an idle stream.
			if send(sseKeepalive) != nil {
				return
			}
		}
	}
}

// streamWriteTimeout is how long one frame may take to leave. A browser that
// cannot take a few kilobytes in this long is gone or hopelessly behind.
const streamWriteTimeout = 15 * time.Second

var (
	sseData      = []byte("data: ")
	sseEnd       = []byte("\n\n")
	sseHello     = []byte(": hello\n\n")
	sseKeepalive = []byte(": keepalive\n\n")
)

/* ── lifecycle ──────────────────────────────────────────────────────────── */

// Run starts the background workers, listens according to mode, and serves
// until ctx is cancelled.
func (s *Server) Run(ctx context.Context, mode access.Mode) error {
	// Assigned before the listener accepts anything, so no handler can observe
	// the placeholder set in New.
	s.base = ctx

	srv := &http.Server{
		Handler: s.Handler(),
		// No write deadline: an SSE stream is meant to stay open indefinitely.
		ReadHeaderTimeout: 10 * time.Second,
		IdleTimeout:       65 * time.Second,
	}
	mgr := access.NewManager(s.cfg.Port, srv, s.logf)
	if err := mgr.Apply(mode); err != nil {
		return err
	}
	s.accessMu.Lock()
	s.access = mgr
	s.accessMu.Unlock()
	s.banner(mode)
	if s.OnReady != nil {
		go s.OnReady()
	}

	if s.cfg.HistoryRetention > 0 {
		s.historyMu.Lock()
		if err := s.startHistory(s.historyDays); err != nil {
			// History is an extra, so a folder that cannot be written costs
			// the timeline, not the dashboard.
			s.logf("history is off: %v", err)
		}
		s.historyMu.Unlock()
	}

	var wg sync.WaitGroup
	wg.Add(3)
	go func() { defer wg.Done(); s.Poll(ctx) }()
	go func() { defer wg.Done(); s.storage.Loop(ctx) }()
	go func() { defer wg.Done(); mgr.Watch(ctx) }()

	<-ctx.Done()

	shutdown, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	_ = srv.Shutdown(shutdown)
	mgr.Close()
	s.docker.Close()
	// A worker stuck in a system call must not keep history and the cache
	// from being closed: past this, a container stop ends in a SIGKILL.
	stopped := make(chan struct{})
	go func() { wg.Wait(); close(stopped) }()
	select {
	case <-stopped:
	case <-shutdown.Done():
		s.logf("shutting down without waiting for a stuck worker")
	}
	s.historyMu.Lock()
	s.stopHistory()
	s.historyMu.Unlock()
	s.storage.Close()
	return nil
}

func (s *Server) banner(mode access.Mode) {
	from := ""
	switch s.accessSource {
	case config.SourceFlag:
		from = " (from --access)"
	case config.SourceEnv:
		from = " (from the environment)"
	case config.SourceFile:
		from = " (from " + s.cfg.File + ")"
	}
	fmt.Printf("kanshi %s — access: %s%s\n", s.version, mode, from)
	for _, l := range s.access.Links() {
		fmt.Printf("  %-10s %s\n", kindLabel(l.Kind)+":", l.URL)
	}
	if mode.All {
		s.logf("warning: access \"all\" listens on every interface, and kanshi has no login")
	}
}

func kindLabel(k access.Kind) string {
	switch k {
	case access.KindLocal:
		return "Local"
	case access.KindLAN:
		return "LAN"
	case access.KindTailscale:
		return "Tailscale"
	case access.KindCustom:
		return "Address"
	}
	return "Other"
}
