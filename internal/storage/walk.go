package storage

import (
	"context"
	"os"
	"strings"
	"sync/atomic"
	"time"

	"github.com/rene-roid/kanshi/internal/roots"
)

// Largest individual files named in a listing. Everything past this is still
// counted, just not named.
const topFiles = 32

// dirNode is one directory within TreeDepth of where the walk started. Deeper
// directories have their bytes rolled into the nearest retained ancestor
// rather than getting a node of their own.
type dirNode struct {
	name       string
	bytes      int64 // files directly inside, plus everything below the retained depth
	size       int64 // bytes + children
	unreadable int32 // directories at or below this one the walk could not enter
	children   []int32
}

// tree is one walk. nodes is in breadth-first order, so every parent comes
// before all of its children and nodes[0] is where the walk started.
type tree struct {
	nodes []*dirNode
}

// dirEntry is one directory entry as the platform's reader reports it. It and
// its name belong to the reader, and are only valid while the reader is
// showing them to its caller.
type dirEntry struct {
	name  []byte
	dir   bool
	dev   uint64 // directories: the filesystem, so the walk never crosses into another
	stamp stamp  // directories: what the next walk compares to see nothing changed in it
	size  int64  // files: bytes allocated on disk
	key   uint64 // files that may have other hard links: counted once per key
}

// walker carries what stays the same across every walk of one batch.
type walker struct {
	maxDepth int
	excluded map[string]bool
	progress *atomic.Int64
	pace     *throttle
	rd       *dirReader
	// Where each walk's record of the directories it read is kept, for the
	// next walk of the same folder to start from. Nil when there is nowhere
	// to keep one, and then every walk reads everything.
	index *indexStore
}

// frontier is one BFS level: every directory path back to back in a single
// buffer, each NUL-terminated so it can go straight to the kernel. One growing
// buffer per level rather than a string per directory — on a tree with a wide
// node_modules or overlay2 level, the string headers and allocator rounding
// alone would cost more than the paths.
type frontier struct {
	paths []byte
	dirs  []queued
}

// queued is a directory waiting its turn. node is the retained node its files
// are counted into: its own when own is set, otherwise its nearest retained
// ancestor.
type queued struct {
	start, end uint32 // its path is paths[start:end], with a NUL at end
	node       int32
	depth      uint16 // below where the walk started
	own        bool
	dedupe     bool // Windows: inside the system directory, where hard links live
	stamp      stamp
}

func (f *frontier) path(q queued) []byte { return f.paths[q.start:q.end] }

func (f *frontier) push(parent, name []byte, q queued) queued {
	q.start = uint32(len(f.paths))
	f.paths = append(f.paths, parent...)
	if parent[len(parent)-1] != pathSep {
		f.paths = append(f.paths, pathSep)
	}
	f.paths = append(f.paths, name...)
	q.end = uint32(len(f.paths))
	f.paths = append(f.paths, 0)
	f.dirs = append(f.dirs, q)
	return q
}

// pop takes back the last push.
func (f *frontier) pop(q queued) {
	f.paths = f.paths[:q.start]
	f.dirs = f.dirs[:len(f.dirs)-1]
}

func (f *frontier) reset() {
	f.paths = f.paths[:0]
	f.dirs = f.dirs[:0]
}

// walk sizes one folder. With an index from the last walk of it, and unless
// full is set, only the directories that changed since are read in full, and
// the result is the tree a full walk would give.
func (w *walker) walk(ctx context.Context, rootPath string, full bool) (*tree, error) {
	p := w.begin(rootPath, full)
	t, err := w.bfs(ctx, rootPath, p)
	if p == nil || err != nil || p.done() {
		return t, err
	}
	// What the pass read does not fit what it took on trust, so nothing
	// is: the folder is walked again in full.
	w.progress.Store(0)
	p = w.begin(rootPath, true)
	if t, err = w.bfs(ctx, rootPath, p); p != nil && err == nil {
		p.done()
	}
	return t, err
}

// bfs sizes one folder with a level-by-level BFS. Only directories within
// maxDepth of the start get a node of their own; anything deeper is still
// fully traversed and counted, but its bytes roll up into the nearest retained
// ancestor. (Walking all of / on the host this was written for retains ~2.3k
// nodes instead of ~96k.)
//
// Going breadth-first means the frontier is never more than two levels of
// paths, and the retained levels are all finished before the deep, bulky part
// of the tree starts. Directories are opened by full path, so no descriptor is
// held open while its children wait in the queue.
//
// p, when there is one, reads each directory on the walk's behalf, and may
// take an unchanged directory's files from its record without reading them.
func (w *walker) bfs(ctx context.Context, rootPath string, p *pass) (*tree, error) {
	rootDev, err := rootDevice(rootPath)
	if err != nil {
		return nil, err
	}

	// Windows de-duplicates hard links only inside its system directory. The
	// walk is either inside it already, or may pass it at a known depth.
	rootDedupe, sysLevel, sysKey := false, -1, ""
	if sys := systemRoot(); sys != "" {
		switch {
		case roots.Within(sys, rootPath):
			rootDedupe = true
		case roots.Within(rootPath, sys):
			sysKey = roots.Key(sys)
			rel := strings.Trim(sysKey[len(roots.Key(rootPath)):], string(pathSep))
			sysLevel = strings.Count(rel, string(pathSep)) + 1
		}
	}

	t := &tree{nodes: make([]*dirNode, 1, 256)}
	t.nodes[0] = &dirNode{name: baseName(rootPath)}
	// Packed into one int rather than a (dev, ino) pair: overlay2 hardlinks
	// everything, so this set reaches six figures and a struct key costs
	// several times the bytes of a bare uint64.
	seenInodes := make(map[uint64]struct{})

	level, next := &frontier{}, &frontier{}
	level.paths = append([]byte(rootPath), 0)
	level.dirs = []queued{{end: uint32(len(rootPath)), node: 0, own: true, dedupe: rootDedupe}}
	if p != nil {
		level.dirs[0].stamp = p.root
	}

	// One directory can hold more entries than the rest of the walk put
	// together, so the reader checks in from inside it too.
	w.rd.tick = func(entries int) error { return w.pace.wait(ctx, entries) }

	// The directory being read, and the one function every entry of every
	// directory goes through.
	var (
		q                queued
		dirPath          []byte
		node             *dirNode
		bytesDone        int64 // the files directly inside the directory being read
		atSys, checkPath bool
	)
	visit := func(e *dirEntry) {
		if !e.dir {
			if e.key != 0 {
				if _, dup := seenInodes[e.key]; dup {
					return
				}
				seenInodes[e.key] = struct{}{}
			}
			bytesDone += e.size
			return
		}

		// Don't cross into other filesystems — each root is sized
		// separately, so we'd otherwise double-count.
		if e.dev != rootDev {
			return
		}
		d := q.depth + 1
		child := next.push(dirPath, e.name, queued{
			node: q.node, depth: d, dedupe: q.dedupe, stamp: e.stamp,
			own: q.own && int(d) <= w.maxDepth,
		})
		if checkPath {
			key := normKey(next.path(child))
			if w.excluded[key] {
				next.pop(child)
				return
			}
			if atSys && key == sysKey {
				child.dedupe = true
			}
		}
		if child.own {
			child.node = int32(len(t.nodes))
			t.nodes = append(t.nodes, &dirNode{name: string(e.name)})
			node.children = append(node.children, child.node)
		}
		next.dirs[len(next.dirs)-1] = child
	}

	for depth := 0; len(level.dirs) > 0; depth++ {
		atSys = depth+1 == sysLevel
		checkPath = len(w.excluded) > 0 || atSys
		for _, q = range level.dirs {
			dirPath, node, bytesDone = level.path(q), t.nodes[q.node], 0
			var seen int
			if p == nil {
				seen, err = w.rd.read(dirPath, q.dedupe, visit)
			} else {
				seen, err = p.read(dirPath, q, visit, &bytesDone)
			}
			if err != nil {
				if ctx.Err() != nil {
					return nil, ctx.Err()
				}
				// A directory we cannot read would otherwise silently vanish
				// from the totals — count it so the UI can say the tree is
				// incomplete rather than quietly under-reporting.
				node.unreadable++
				continue
			}
			node.bytes += bytesDone
			w.progress.Add(bytesDone)

			if err := w.pace.wait(ctx, seen); err != nil {
				return nil, err
			}
		}
		level, next = next, level
		next.reset()
	}

	// Breadth-first order puts every child after its parent, so walking it
	// backwards totals each child before the parent that sums it.
	for i := len(t.nodes) - 1; i >= 0; i-- {
		node := t.nodes[i]
		node.size += node.bytes
		for _, c := range node.children {
			node.size += t.nodes[c].size
			node.unreadable += t.nodes[c].unreadable
		}
	}
	return t, nil
}

/* ── being a good neighbour ─────────────────────────────────────────────── */

// throttle holds the walk to a fraction of one core. Low priority only
// matters when something else wants the CPU; on an otherwise quiet box a
// warm-cache walk would happily pin a core for a minute, which shows up on the
// very dashboard it is feeding. So after every stretch of work the walk sleeps
// long enough that the CPU the process actually used averages out to the
// configured share. Time blocked on the disk costs nothing. It is measured for
// the whole process rather than the walk's thread so the garbage collection
// the walk causes counts too, and the share is what `docker stats` shows.
type throttle struct {
	share float64 // of one core; >= 1 means unthrottled
	ops   int
	mark  time.Time
	cpu   time.Duration
	// Sleep still owed after the last pause: the part of a long one that was
	// over throttlePause, or one too short to be worth a timer.
	debt  time.Duration
	timer *time.Timer

	// Swapped out by tests.
	now   func() time.Time
	used  func() time.Duration
	sleep func(context.Context, time.Duration) error
}

// Enough entries between checks that the CPU-time query is noise, few enough
// that each sleep is a few milliseconds rather than a visible stall.
const throttleEvery = 2048

// The longest single sleep. Whatever is owed beyond it is slept off after the
// next stretch of work, so the walk still answers a cancel promptly and keeps
// moving, but nothing is written off.
const throttlePause = 2 * time.Second

func newThrottle(percent float64) *throttle {
	t := &throttle{now: time.Now, used: processCPU}
	t.setShare(percent)
	t.timer = time.NewTimer(time.Hour)
	t.timer.Stop()
	t.sleep = func(ctx context.Context, d time.Duration) error {
		t.timer.Reset(d)
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-t.timer.C:
			return nil
		}
	}
	t.mark, t.cpu = t.now(), t.used()
	return t
}

// setShare changes the share from the next check on. What is owed is kept.
func (t *throttle) setShare(percent float64) {
	if t.share = percent / 100; t.share <= 0 {
		t.share = 1
	}
}

func (t *throttle) wait(ctx context.Context, ops int) error {
	if t.ops += ops; t.ops < throttleEvery {
		return nil
	}
	t.ops = 0
	if t.share < 1 {
		cpu, now := t.used(), t.now()
		idle := t.debt + time.Duration(float64(cpu-t.cpu)/t.share) - now.Sub(t.mark)
		t.mark, t.cpu, t.debt = now, cpu, max(idle, 0)
		if idle > time.Millisecond {
			if err := t.sleep(ctx, min(idle, throttlePause)); err != nil {
				return err
			}
			t.mark = t.now()
			t.debt = max(idle-t.mark.Sub(now), 0)
		}
	}
	// Checked here rather than per entry: off the hot path, but still often
	// enough to abort a huge walk promptly.
	return ctx.Err()
}

/* ── bounded top-N of files ─────────────────────────────────────────────── */

type fileEntry struct {
	size int64
	name string
}

// fileHeap is a min-heap of the topFiles largest files seen, so a new file
// only has to beat the root to get in. It grows as needed rather than
// reserving topFiles slots, since most directories hold only a few files.
type fileHeap []fileEntry

// offer takes the name as bytes so the string is only allocated for a file
// that actually makes the cut.
func (h *fileHeap) offer(size int64, name []byte) {
	if size <= 0 {
		return
	}
	a := *h
	if len(a) < topFiles {
		a = append(a, fileEntry{size: size, name: string(name)})
		for i := len(a) - 1; i > 0; {
			p := (i - 1) / 2
			if a[p].size <= a[i].size {
				break
			}
			a[p], a[i] = a[i], a[p]
			i = p
		}
		*h = a
		return
	}
	if size <= a[0].size {
		return
	}
	a[0] = fileEntry{size: size, name: string(name)}
	for i := 0; ; {
		l, small := 2*i+1, i
		if l < len(a) && a[l].size < a[small].size {
			small = l
		}
		if r := l + 1; r < len(a) && a[r].size < a[small].size {
			small = r
		}
		if small == i {
			break
		}
		a[i], a[small] = a[small], a[i]
		i = small
	}
}

/* ── path helpers ───────────────────────────────────────────────────────── */

func baseName(path string) string {
	for len(path) > 1 && os.IsPathSeparator(path[len(path)-1]) {
		path = path[:len(path)-1]
	}
	for i := len(path) - 1; i >= 0; i-- {
		if os.IsPathSeparator(path[i]) {
			if i == len(path)-1 {
				break
			}
			return path[i+1:]
		}
	}
	return path
}
