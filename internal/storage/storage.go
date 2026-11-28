// Package storage builds a Filelight-style directory size map, one folder at
// a time.
//
// Opening a folder reads that one directory live, and takes each subfolder's
// size from a small cache file. A subfolder the cache has never seen, or has
// not seen for StorageInterval, is walked in the background: only that
// subtree, and every folder the walk passes within TreeDepth levels is cached
// too, so drilling further in is usually instant. Nothing is walked at
// startup or for a page nobody has open, and the cache outlives restarts.
//
// On Linux a walk also leaves an index of every directory it read, and the
// next walk of that folder only reads the ones that have changed since.
//
// Sizes are what files occupy on disk (st_blocks on Linux, the allocation
// size on Windows), so they match `du` rather than apparent size, and
// hard-linked files are counted once per walk.
package storage

import (
	"context"
	"path/filepath"
	"runtime"
	"runtime/debug"
	"slices"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/rene-roid/kanshi/internal/config"
	"github.com/rene-roid/kanshi/internal/roots"
)

/* ── wire payload ───────────────────────────────────────────────────────── */

// Status is the part of the snapshot that moves while folders are sized. It
// rides on every live frame, so the page only refetches anything when
// UpdatedAt changes.
type Status struct {
	Scanning bool `json:"scanning"`
	// The folder being walked, as the host knows it, and how many wait
	// behind it.
	Current  string    `json:"current,omitempty"`
	Queued   int       `json:"queued"`
	Progress *Progress `json:"progress,omitempty"`
	// When the last walk finished.
	UpdatedAt *float64 `json:"updated_at"`
	Error     *string  `json:"error"`
}

// Progress is a live estimate of how far the current walk has gotten,
// measured against the folder's size the last time it was walked. A folder
// walked for the first time has nothing to compare against, so Progress is
// omitted rather than shipping a meaningless 0%.
type Progress struct {
	Percent    float64 `json:"percent"`
	BytesDone  int64   `json:"bytes_done"`
	BytesTotal int64   `json:"bytes_total"`
}

// Root summarises one configured root.
type Root struct {
	Name string `json:"name"`
	Path string `json:"root"`
	// Null until the root has been opened with every folder in it sized.
	Size       *int64 `json:"size"`
	Unreadable int    `json:"unreadable"`
	// What it came to before, and when, if anything was measured before.
	Prev   *int64   `json:"prev,omitempty"`
	PrevAt *float64 `json:"prev_at,omitempty"`
}

// Snapshot is what /api/storage returns. Sep is the separator root names are
// written with, so the page can split a pasted path and draw breadcrumbs.
type Snapshot struct {
	Status
	Roots []Root `json:"roots"`
	Sep   string `json:"sep"`
}

// Entry is one named item in a listing.
type Entry struct {
	Name string `json:"name"`
	Size int64  `json:"size"`
	// Waiting to be walked. Size is 0 until it has been.
	Pending bool `json:"pending,omitempty"`
	// The size the measurement before this one found, and when: at least
	// minBaseline earlier. Omitted for a folder measured only once.
	Prev   *int64   `json:"prev,omitempty"`
	PrevAt *float64 `json:"prev_at,omitempty"`
}

// Listing is one directory: every subfolder, the largest files, and totals
// for the files that were counted but not named, so the parts always add up
// to Size once nothing is pending.
type Listing struct {
	// Path is what was actually resolved, relative to the root, with "/"
	// between names on every platform. When the requested path no longer
	// exists it is the deepest ancestor that does, and Partial is set.
	Path    string  `json:"path"`
	Partial bool    `json:"partial,omitempty"`
	Size    int64   `json:"size"`
	Dirs    []Entry `json:"dirs"`
	Files   []Entry `json:"files"`
	// All files directly inside, including the ones named in Files.
	FileCount int   `json:"file_count"`
	FileBytes int64 `json:"file_bytes"`
	// Subfolders that have no size yet.
	Pending int `json:"pending"`
	// Directories in here that could not be entered, so were not counted.
	Unreadable int `json:"unreadable"`
	// When the oldest subfolder size shown was measured; null when none is.
	SizedAt *float64 `json:"sized_at"`
	// Size less what its subfolders have grown by since they were last
	// measured before, as of the oldest of those measurements. Omitted
	// while anything is pending or no subfolder has an earlier size.
	Prev   *int64   `json:"prev,omitempty"`
	PrevAt *float64 `json:"prev_at,omitempty"`
}

/* ── scanner ────────────────────────────────────────────────────────────── */

// jobKind is why a folder is walked, lowest first. A walk that stands in for
// several folders is of the highest kind among them.
type jobKind uint8

const (
	// Keeping a folder someone opened lately fresh for the next visit,
	// while nobody is looking. Paced at backgroundCPU, at the idle I/O
	// class, behind everything else, and never held over anything else:
	// a walk somebody asks for stops it.
	background jobKind = iota
	// Refreshing a size already on screen. Given up once nobody is
	// watching.
	stale
	// Someone is waiting for this size: the folder has none yet, or a
	// rescan was asked for.
	urgent
)

// Share of one core, in percent, a background walk may average, whatever
// KANSHI_STORAGE_CPU says: nobody is waiting for it.
const backgroundCPU = 2

// job is one folder waiting to be walked.
type job struct {
	path  string // as read, links resolved
	key   string // roots.Key(path), the cache key
	label string // as the host knows it
	kind  jobKind
	// Read every directory rather than trusting the index of the last walk:
	// a rescan asked for by hand, which is the one way to catch a file
	// written in place that the index cannot see.
	full bool
}

// Scanner answers listings from the disk and the cache, and walks folders
// the cache is missing one at a time, in the background.
type Scanner struct {
	cfg   config.Config
	roots *roots.Resolver
	cache *cache
	logf  func(string, ...any)

	mu    sync.Mutex
	queue []job // urgent first, background last
	// The keys in queue, so whether a folder is covered by something queued
	// is a lookup per ancestor rather than a pass over the queue.
	queued  map[string]struct{}
	current *job
	// stop abandons the current walk. stopped says DropStale has: the walk
	// records nothing, and covers nothing from then on.
	stop      context.CancelFunc
	stopped   bool
	updatedAt *float64
	err       *string

	// When the cache last went to disk. Only the walk thread touches it.
	saved time.Time
	// An index that cannot be written costs a full walk next time and nothing
	// else, so it is said once and not per walk.
	indexFailed sync.Once

	// progressDone changes once per directory, far more often than anything
	// else here, so it and its total are plain atomics rather than going
	// through mu, which every live frame takes.
	progressDone  atomic.Int64
	progressTotal atomic.Int64

	// wake tells Loop there is work. Buffered by one so a signal is never
	// lost and no sender ever blocks.
	wake chan struct{}

	// With StorageRefresh, idle says nobody is watching, and watch tells
	// Loop it changed, to start or stop the refresh timer.
	idle  bool
	watch chan struct{}
}

// New loads the cache at cfg.StorageCache. A cache that cannot be written is
// not fatal: sizes are then kept in memory, and walked again after a restart.
func New(cfg config.Config, r *roots.Resolver, logf func(string, ...any)) *Scanner {
	s := &Scanner{
		cfg: cfg, roots: r, logf: logf, queued: map[string]struct{}{},
		wake: make(chan struct{}, 1), watch: make(chan struct{}, 1),
	}
	c, err := openCache(cfg.StorageCache)
	if err != nil {
		logf("storage cache %s: %v — folder sizes will not survive a restart", cfg.StorageCache, err)
		c, _ = openCache("") // in memory, which cannot fail
	}
	s.cache = c
	return s
}

// Close saves what the cache has learnt since it was last written.
func (s *Scanner) Close() error { return s.cache.close() }

// Status returns the queue's state plus a live progress estimate for the
// current walk. It is cheap enough to call on every live tick.
func (s *Scanner) Status() Status {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := Status{Queued: len(s.queue), UpdatedAt: s.updatedAt, Error: s.err}
	if s.current != nil {
		out.Scanning, out.Current = true, s.current.label
		if total := s.progressTotal.Load(); total > 0 {
			done := s.progressDone.Load()
			pct := round1(min(100, float64(done)/float64(total)*100))
			out.Progress = &Progress{Percent: pct, BytesDone: done, BytesTotal: total}
		}
	}
	out.Scanning = out.Scanning || out.Queued > 0
	return out
}

// rootDir is a configured root that is there right now.
type rootDir struct {
	label string
	path  string // as configured
	real  string // with links resolved, since the walk never follows them
}

func (s *Scanner) rootDirs() []rootDir {
	var out []rootDir
	for _, r := range s.roots.Roots() {
		real := r.Path
		if p, err := filepath.EvalSymlinks(r.Path); err == nil {
			real = p
		}
		if _, err := rootDevice(real); err != nil {
			continue // not mounted, or not a directory: leave it out
		}
		out = append(out, rootDir{label: r.Label, path: r.Path, real: real})
	}
	return out
}

func (s *Scanner) Snapshot() Snapshot {
	out := Snapshot{Status: s.Status(), Roots: []Root{}, Sep: roots.Sep}
	for _, r := range s.rootDirs() {
		root := Root{Name: r.label, Path: r.path}
		if c, ok := s.cache.get(roots.Key(r.real)); ok {
			root.Size, root.Unreadable = &c.size, c.unreadable
			root.Prev, root.PrevAt = c.earlier()
		}
		out.Roots = append(out.Roots, root)
	}
	return out
}

/* ── listing ────────────────────────────────────────────────────────────── */

// opened is a directory that has just been read.
type opened struct {
	root     rootDir
	dir      string
	resolved []string
	partial  bool
	locked   bool // the root itself could not be read
	dev      uint64
	subdirs  []string // the entries a walk would enter
	excluded map[string]bool
}

// open resolves rel ("home/yuuki", or "" for the root itself) under root
// number rootIdx by looking each name up in the directory above it, so a path
// can only name what a walk would reach: no "..", no links, nothing excluded
// and no other filesystem. A path that has since disappeared resolves to its
// deepest surviving ancestor instead.
//
// Only the directory it ends at is read in full, once, and nothing in it is
// kept but the names of its subfolders. Its files are shown to file as they
// go by, which may be nil.
func (s *Scanner) open(rd *dirReader, rootIdx int, rel string, file func(*dirEntry)) (*opened, bool) {
	list := s.rootDirs()
	if rootIdx < 0 || rootIdx >= len(list) {
		return nil, false
	}
	o := &opened{root: list[rootIdx], dir: list[rootIdx].real, excluded: s.excludes()}
	dev, err := rootDevice(o.dir)
	if err != nil {
		return nil, false
	}
	o.dev = dev

	var above []string // o.dir's ancestors, from the root down
	for _, seg := range strings.Split(rel, "/") {
		if seg == "" {
			continue
		}
		name, ok := o.find(rd, seg)
		if !ok {
			o.partial = true
			break
		}
		above = append(above, o.dir)
		o.dir = joinPath(o.dir, name)
		o.resolved = append(o.resolved, name)
	}
	for {
		_, err := rd.read(cstring(o.dir), dedupeIn(o.dir), func(e *dirEntry) {
			if !e.dir {
				if file != nil {
					file(e)
				}
			} else if name := string(e.name); o.enters(name, e.dev) {
				o.subdirs = append(o.subdirs, name)
			}
		})
		if err == nil {
			return o, true
		}
		// A folder can be listed in its parent and still refuse to open.
		if len(above) == 0 {
			o.locked, o.partial = true, false
			return o, true
		}
		o.dir, above = above[len(above)-1], above[:len(above)-1]
		o.resolved = o.resolved[:len(o.resolved)-1]
		o.partial = true
	}
}

// enters reports whether a walk of o.dir would enter the folder in it called
// name, which is on filesystem dev.
func (o *opened) enters(name string, dev uint64) bool {
	return dev == o.dev && (len(o.excluded) == 0 || !o.excluded[roots.Key(joinPath(o.dir, name))])
}

// find looks in o.dir for a folder called seg that a walk would enter, and
// returns its name as the disk spells it.
func (o *opened) find(rd *dirReader, seg string) (string, bool) {
	name, dev, ok := rd.lookup(cstring(o.dir), seg)
	return name, ok && o.enters(name, dev)
}

// List reads one directory and sizes its subfolders from the cache, queueing
// a walk for each one the cache is missing or has let go stale. It reports
// false only when there is no such root.
//
// Files are counted as they are read and only the largest are kept, so a
// folder of a million files is listed in the memory of an empty one.
func (s *Scanner) List(rootIdx int, rel string) (Listing, bool) {
	var (
		top       fileHeap
		links     map[uint64]struct{}
		fileCount int
		fileBytes int64
	)
	o, ok := s.open(newDirReader(), rootIdx, rel, func(e *dirEntry) {
		if e.key != 0 {
			if links == nil {
				links = map[uint64]struct{}{}
			}
			if _, dup := links[e.key]; dup {
				return
			}
			links[e.key] = struct{}{}
		}
		fileCount++
		fileBytes += e.size
		top.offer(e.size, e.name)
	})
	if !ok {
		return Listing{}, false
	}
	out := Listing{Path: strings.Join(o.resolved, "/"), Partial: o.partial, Dirs: []Entry{}, Files: []Entry{}}
	if o.locked {
		out.Unreadable = 1
		return out, true
	}

	out.FileCount, out.FileBytes = fileCount, fileBytes
	sort.Slice(top, func(a, b int) bool { return top[a].size > top[b].size })
	for _, f := range top {
		out.Files = append(out.Files, Entry{Name: f.name, Size: f.size})
	}

	dirKey := roots.Key(o.dir)
	cached := s.cache.children(dirKey)
	present := make(map[string]bool, len(o.subdirs))
	var missing, refresh []job
	var oldest, since time.Time
	var grown int64
	now := time.Now()
	for _, name := range o.subdirs {
		nk := nameKey(name)
		present[nk] = true
		c, ok := cached[nk]
		if !ok {
			out.Dirs = append(out.Dirs, Entry{Name: name, Pending: true})
			out.Pending++
			missing = append(missing, s.job(o.dir, name))
			continue
		}
		e := Entry{Name: name, Size: c.size}
		e.Prev, e.PrevAt = c.earlier()
		if e.Prev != nil {
			grown += c.size - c.prev
			if since.IsZero() || c.prevAt.Before(since) {
				since = c.prevAt
			}
		}
		out.Dirs = append(out.Dirs, e)
		out.Size += c.size
		out.Unreadable += c.unreadable
		if oldest.IsZero() || c.at.Before(oldest) {
			oldest = c.at
		}
		if s.cfg.StorageInterval > 0 && now.Sub(c.at) > s.cfg.StorageInterval {
			refresh = append(refresh, s.job(o.dir, name))
		}
	}
	out.Size += out.FileBytes
	sort.SliceStable(out.Dirs, func(a, b int) bool { return out.Dirs[a].Size > out.Dirs[b].Size })
	if !oldest.IsZero() {
		at := float64(oldest.Unix())
		out.SizedAt = &at
	}

	s.cache.prune(dirKey, cached, present, s.rootKeys())
	s.cache.open(dirKey, now)
	// Fully sized, this folder's total is now as fresh as its oldest part, and
	// its parent's listing picks that up from the cache. What it came to
	// before is worked out from its parts too, rather than from whatever was
	// put here last: the page lists a folder again after each subfolder is
	// measured, so that would be a mix of old and new sizes.
	if out.Pending == 0 {
		if oldest.IsZero() {
			oldest = now
		}
		total := sized{size: out.Size, unreadable: out.Unreadable, at: oldest}
		if !since.IsZero() {
			total.prev, total.prevAt = out.Size-grown, since
			out.Prev, out.PrevAt = total.earlier()
		}
		s.cache.put(dirKey, total)
	}
	s.enqueue(missing, urgent)
	s.enqueue(refresh, stale)
	return out, true
}

// Rescan re-walks every subfolder of one directory that was not sized in the
// last StorageMinRescan, ahead of anything already queued. Each is walked in
// full, not from its index.
func (s *Scanner) Rescan(rootIdx int, rel string) (Status, bool) {
	o, ok := s.open(newDirReader(), rootIdx, rel, nil)
	if !ok {
		return Status{}, false
	}
	cached := s.cache.children(roots.Key(o.dir))
	var jobs []job
	for _, name := range o.subdirs {
		if c, ok := cached[nameKey(name)]; ok && time.Since(c.at) < s.cfg.StorageMinRescan {
			continue
		}
		j := s.job(o.dir, name)
		j.full = true
		jobs = append(jobs, j)
	}
	s.enqueue(jobs, urgent)
	return s.Status(), true
}

func (s *Scanner) job(dir, name string) job {
	p := joinPath(dir, name)
	return job{path: p, key: roots.Key(p), label: s.roots.HostPath(p)}
}

/* ── the walk queue ─────────────────────────────────────────────────────── */

// enqueue adds folders to walk, all of one kind. A folder inside one that is
// already queued or being walked is left to that walk, and queued folders
// inside a new one are dropped in its favour. Urgent jobs, the ones a listing
// is waiting on, go to the front, and so does a queued folder that already
// covers one. Background jobs go behind everything else.
//
// Whatever ends up doing the work takes on what was asked of the folders it
// stands in for: the walk already running, a queued folder that moves up, or
// a new folder that replaces queued ones. A walk is of the highest kind among
// them, and full if any of them was. A walk running from the index cannot
// become a full one part-way, so a full walk inside it is queued after it.
//
// A background walk under way stops for anything else, and goes back in the
// queue to be walked again from the start. It runs at a fiftieth of a core,
// and nobody should wait behind that.
//
// A folder with twenty thousand subfolders queues them all in one call, under
// the lock every live frame takes, so each job costs a few map lookups (its
// ancestors against the queued keys) and the queue is rebuilt once per call.
func (s *Scanner) enqueue(jobs []job, kind jobKind) {
	if len(jobs) == 0 {
		return
	}
	s.mu.Lock()
	in := make([]job, 0, len(jobs)+1)
	var cur *job
	if s.current != nil && !s.stopped {
		if s.current.kind == background && kind != background {
			s.stopped = true
			if s.stop != nil {
				s.stop()
			}
			in = append(in, *s.current)
		} else {
			cur = s.current
		}
	}
	for _, j := range jobs {
		j.kind = kind
		in = append(in, j)
	}

	// What this call puts in the queue, in the order given. A folder that was
	// already queued and only moves up front is a bare key here, carrying
	// what it absorbed, and is filled in from the queue below.
	var batch []job
	added := map[string]int{} // new folders, by their place in batch
	moved := map[string]int{}
	for _, j := range in {
		// Nothing queued is inside anything else queued, so at most one
		// queued folder covers this one.
		cover, covered := j.key, true
		for covered {
			if cur != nil && cover == cur.key && (cur.full || !j.full) {
				break
			}
			if _, queued := s.queued[cover]; queued {
				break
			}
			cover, covered = parentKey(cover)
		}
		switch {
		case !covered:
			s.queued[j.key] = struct{}{}
			added[j.key] = len(batch)
			batch = append(batch, j)
		case cur != nil && cover == cur.key:
			cur.absorb(j)
		default:
			i, isNew := added[cover]
			if !isNew {
				if j.kind == background && !j.full {
					continue // nothing to add to what is queued
				}
				var isMoved bool
				if i, isMoved = moved[cover]; !isMoved {
					i = len(batch)
					moved[cover] = i
					batch = append(batch, job{key: cover, kind: background})
				}
			}
			batch[i].absorb(j)
		}
	}
	if len(batch) == 0 {
		s.mu.Unlock()
		return
	}

	// A walk of a new folder makes the ones inside it redundant, queued
	// before or in this same call. outer finds the new folder that key is
	// inside and no other new folder contains.
	outer := func(key string) (int, bool) {
		found := -1
		for key, ok := parentKey(key); ok; key, ok = parentKey(key) {
			if i, in := added[key]; in {
				found = i
			}
		}
		return found, found >= 0
	}
	for k, i := range added {
		if by, inside := outer(k); inside {
			batch[by].absorb(batch[i])
			delete(s.queued, k)
		}
	}
	// Urgent jobs this call is for go first, then everything else as it was
	// queued, with background jobs always last.
	var front, middle, back []job
	put := func(j job, first bool) {
		switch {
		case first:
			front = append(front, j)
		case j.kind == background:
			back = append(back, j)
		default:
			middle = append(middle, j)
		}
	}
	for _, q := range s.queue {
		i, isMoved := moved[q.key]
		if isMoved {
			q.absorb(batch[i])
		}
		switch by, inside := outer(q.key); {
		case inside:
			batch[by].absorb(q)
			delete(s.queued, q.key)
		case isMoved && batch[i].kind == urgent:
			batch[i] = q
		default:
			// Raised to a full walk or out of the background, but not moved
			// up front: it keeps its place in its run.
			if isMoved {
				batch[i].key = ""
			}
			put(q, false)
		}
	}
	for _, j := range batch {
		if _, still := s.queued[j.key]; still {
			put(j, kind == urgent && j.kind == urgent)
		}
	}
	queue := make([]job, 0, len(front)+len(middle)+len(back))
	s.queue = append(append(append(queue, front...), middle...), back...)
	s.mu.Unlock()
	signal(s.wake)
}

// absorb has j do the walk o was queued for as well.
func (j *job) absorb(o job) {
	j.kind = max(j.kind, o.kind)
	j.full = j.full || o.full
}

func signal(ch chan struct{}) {
	select {
	case ch <- struct{}{}:
	default: // already pending
	}
}

// Watching tells the scanner whether anyone has the dashboard open. The
// server calls it when its poller goes idle and when it wakes again.
//
// When the last viewer goes, the walks nobody is waiting for are given up:
// the ones that would only refresh a size that is already shown. Left alone,
// a page opened for ten seconds after six hours away would have every
// top-level folder walked again, at full throttle share, for an empty room.
// A stale walk already running is stopped and records nothing, so what the
// cache holds for that folder stays whole and is found stale again next time.
// Folders with no size yet, rescans somebody asked for and background walks
// carry on.
//
// With StorageRefresh on, an empty room is also when the refresh timer runs.
func (s *Scanner) Watching(watching bool) {
	s.mu.Lock()
	if !watching {
		s.dropStale()
	}
	changed := s.cfg.StorageRefresh && s.idle == watching
	if changed {
		s.idle = !watching
	}
	s.mu.Unlock()
	if changed {
		signal(s.watch)
	}
}

// dropStale gives up on the stale walks. The caller holds mu.
func (s *Scanner) dropStale() {
	kept := s.queue[:0]
	for _, q := range s.queue {
		if q.kind != stale {
			kept = append(kept, q)
		} else {
			delete(s.queued, q.key)
		}
	}
	clear(s.queue[len(kept):])
	s.queue = kept
	if s.current != nil && s.current.kind == stale && !s.stopped {
		s.stopped = true
		if s.stop != nil {
			s.stop()
		}
	}
}

// parentKey cuts a cache key at its last separator, and reports false for a
// volume root, which has nothing above it. Keys are already in roots.Key
// form, so there is nothing to clean.
func parentKey(key string) (string, bool) {
	i := strings.LastIndexByte(key, pathSep)
	if i < 0 || i == len(key)-1 {
		return "", false
	}
	// "/" and `c:\` keep their separator.
	if i == 0 || (pathSep == '\\' && i == 2 && key[1] == ':') {
		i++
	}
	return key[:i], true
}

// next takes the most urgent job off the queue, or reports that there is
// none to start now: the queue is empty, or holds only background walks and
// the disk is too busy for them. The job leaves the queue and becomes current
// in one step, so a listing in between can neither queue a folder inside it a
// second time nor see the queue briefly empty.
func (s *Scanner) next() (job, bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if len(s.queue) > 0 && s.queue[0].kind == background {
		s.mu.Unlock()
		busy := ioBusy()
		s.mu.Lock()
		if busy && len(s.queue) > 0 && s.queue[0].kind == background {
			return job{}, false
		}
	}
	if len(s.queue) == 0 {
		return job{}, false
	}
	j := s.queue[0]
	s.queue = s.queue[1:]
	delete(s.queued, j.key)

	var total int64
	if c, ok := s.cache.get(j.key); ok {
		total = c.size
	}
	s.progressTotal.Store(total)
	s.progressDone.Store(0)
	s.current, s.stop, s.stopped = &j, nil, false
	return j, true
}

// Loop walks queued folders as they arrive. Listings are what fill the
// queue, so with nobody looking it sleeps, unless StorageRefresh is on: then
// a timer looks once a minute for folders to keep fresh, and nothing else
// runs until one is due.
func (s *Scanner) Loop(ctx context.Context) {
	var timer *time.Ticker
	var tick <-chan time.Time
	defer func() {
		if timer != nil {
			timer.Stop()
		}
	}()
	for {
		select {
		case <-ctx.Done():
			return
		case <-s.watch:
			s.mu.Lock()
			idle := s.idle
			s.mu.Unlock()
			if idle && timer == nil {
				timer = time.NewTicker(refreshEvery)
				tick = timer.C
			} else if !idle && timer != nil {
				timer.Stop()
				timer, tick = nil, nil
			}
			continue
		case now := <-tick:
			// A tick and a viewer coming back can be ready at once, and select
			// picks either, so the room is checked again here.
			s.mu.Lock()
			idle := s.idle
			s.mu.Unlock()
			if idle {
				// What it queues wakes the walk.
				s.refresh(now)
			}
			continue
		case <-s.wake:
		}
		s.drain(ctx)
	}
}

// drain walks until there is nothing to start, then saves the cache.
//
// Linux applies setpriority(PRIO_PROCESS) and ioprio_set to the calling
// thread, and Windows' background mode is per thread too, so the goroutine is
// pinned first. It never unlocks: the runtime then retires the deprioritised
// thread when the queue runs dry, instead of handing it back to the scheduler
// for the poller to land on.
func (s *Scanner) drain(ctx context.Context) {
	done := make(chan struct{})
	walked := false
	go func() {
		defer close(done)
		runtime.LockOSThread()
		deprioritise()
		w := s.newWalker()
		s.saved = time.Now()
		for ctx.Err() == nil {
			j, ok := s.next()
			if !ok {
				s.save()
				return
			}
			walked = true
			s.pace(w, j.kind)
			s.walkOne(ctx, w, j)
		}
	}()
	select {
	case <-done:
	case <-ctx.Done():
		return
	}
	// A walk's scratch space (the inode set, the BFS frontier) dwarfs what is
	// kept. Hand it back to the kernel now instead of letting it sit in the
	// heap until the next one.
	if walked {
		debug.FreeOSMemory()
	}
}

// pace sets the walk thread up for one job: its share of a core, and on
// Linux its disk priority. A background walk gets the idle I/O class, which
// only reaches the disk when nothing else wants it; anything else gets the
// lowest best-effort level, since a busy box could starve it outright.
func (s *Scanner) pace(w *walker, kind jobKind) {
	if kind == background {
		w.pace.setShare(backgroundCPU)
	} else {
		w.pace.setShare(s.cfg.StorageCPU)
	}
	ioPriority(kind == background)
}

/* ── keeping opened folders fresh ───────────────────────────────────────── */

// Folders listed longer ago than this are no longer kept fresh, and
// forgotten.
const openedFor = 14 * 24 * time.Hour

// How often the refresh timer looks. A variable so a test need not wait.
var refreshEvery = time.Minute

// refresh queues a background walk of every subfolder of a recently opened
// folder that will go stale within the next quarter of StorageInterval, most
// recently opened first, so the next visit finds it fresh and walks nothing.
// Finding none costs a pass over the cache in memory; finding some, a look at
// the disk's pressure first.
func (s *Scanner) refresh(now time.Time) {
	if s.cfg.StorageInterval <= 0 {
		return
	}
	due := s.cache.due(now.Add(-openedFor), now.Add(-s.cfg.StorageInterval*3/4))
	if len(due) == 0 || ioBusy() {
		return
	}
	rootKeys := s.rootKeys()
	excluded := s.excludes()
	var jobs []job
	for _, d := range due {
		if !slices.ContainsFunc(rootKeys, func(r string) bool { return below(r, d.key) }) {
			continue // no longer under any root
		}
		for _, name := range d.names {
			key := joinKey(d.key, name)
			if slices.Contains(rootKeys, key) || isExcluded(key, excluded) {
				continue
			}
			jobs = append(jobs, job{path: key, key: key, label: s.roots.HostPath(key)})
		}
	}
	s.enqueue(jobs, background)
	// Folders queued a minute ago and held back by a busy disk are not new,
	// and enqueue says nothing about them.
	signal(s.wake)
}

// isExcluded reports whether key or any folder above it is excluded.
func isExcluded(key string, excluded map[string]bool) bool {
	for ok := len(excluded) > 0; ok; key, ok = parentKey(key) {
		if excluded[key] {
			return true
		}
	}
	return false
}

func (s *Scanner) newWalker() *walker {
	return &walker{
		maxDepth: s.cfg.TreeDepth,
		excluded: s.excludes(),
		progress: &s.progressDone,
		pace:     newThrottle(s.cfg.StorageCPU),
		rd:       newDirReader(),
		// Beside the cache as it ended up: in memory, there is no index.
		index: newIndexStore(s.cache.path, func(err error) {
			s.indexFailed.Do(func() {
				s.logf("storage index: %v — folders will be measured in full each time", err)
			})
		}),
	}
}

// A queue long enough to take this long is saved along the way, so a crash
// or a power cut costs a minute of walking and not all of it.
const saveEvery = time.Minute

// save writes the cache out. A failure goes where the page will show it, and
// the cache stays marked as changed, so the next save tries again.
func (s *Scanner) save() {
	err := s.cache.save()
	s.saved = time.Now()
	s.mu.Lock()
	if err != nil {
		msg := "storage cache: " + err.Error()
		s.err = &msg
	} else {
		s.err = nil
	}
	s.mu.Unlock()
}

func (s *Scanner) walkOne(ctx context.Context, w *walker, j job) {
	started := time.Now()
	walking, stop := context.WithCancel(ctx)
	defer stop()
	s.mu.Lock()
	if s.stop = stop; s.stopped {
		stop()
	}
	s.mu.Unlock()
	t, err := w.walk(walking, j.path, j.full)
	if ctx.Err() != nil {
		return
	}
	s.mu.Lock()
	s.stop = nil
	if s.stopped {
		// DropStale got here first. Whatever came of the walk is not kept:
		// listings have been queueing folders inside it since.
		s.current, s.stopped = nil, false
		s.mu.Unlock()
		return
	}
	s.mu.Unlock()
	if err != nil {
		// Gone, or not a directory any more. Recording it as an empty,
		// unreadable folder keeps a listing that still shows it from asking
		// for it again and again.
		t = &tree{nodes: []*dirNode{{name: baseName(j.path), unreadable: 1}}}
	}
	s.cache.store(j.key, t, started, s.rootKeys())
	if time.Since(s.saved) > saveEvery {
		s.save()
	}

	at := float64(time.Now().UnixNano()) / 1e9
	s.mu.Lock()
	// Finished, so no longer covers anything: a folder inside it that this
	// walk went too deep to cache has to be queued, not left to it.
	s.current, s.stopped = nil, false
	s.updatedAt = &at
	s.mu.Unlock()
}

/* ── helpers ────────────────────────────────────────────────────────────── */

// rootKeys is every root's cache key, which a walk or prune elsewhere must
// not delete.
func (s *Scanner) rootKeys() []string {
	var out []string
	for _, r := range s.rootDirs() {
		out = append(out, roots.Key(r.real))
	}
	return out
}

// excludes normalises KANSHI_STORAGE_EXCLUDE. Entries may be written as host
// paths or, inside a container, as the paths the container sees; both forms
// are matched.
func (s *Scanner) excludes() map[string]bool {
	out := make(map[string]bool, 2*len(s.cfg.StorageExclude))
	for _, p := range s.cfg.StorageExclude {
		out[roots.Key(p)] = true
		out[roots.Key(s.roots.ContainerPath(p))] = true
	}
	return out
}

// dedupeIn reports whether files in dir should be counted once per file ID,
// by the same rule as a walk: Windows only does it inside its system
// directory, and Linux always does, by link count.
func dedupeIn(dir string) bool {
	sys := systemRoot()
	return sys != "" && roots.Within(sys, dir)
}

// joinPath adds one name to a directory path read from disk.
func joinPath(dir, name string) string {
	if dir[len(dir)-1] == pathSep {
		return dir + name
	}
	return dir + string(pathSep) + name
}

// cstring is path with a NUL after it in the backing array, as the directory
// readers require.
func cstring(path string) []byte {
	b := append([]byte(path), 0)
	return b[:len(path)]
}

// earlier is the size before this one and when it was measured, for the
// wire, or nils when there is none.
func (c sized) earlier() (*int64, *float64) {
	if c.prevAt.IsZero() {
		return nil, nil
	}
	at := float64(c.prevAt.Unix())
	return &c.prev, &at
}

func round1(v float64) float64 {
	return float64(int64(v*10+0.5)) / 10
}
