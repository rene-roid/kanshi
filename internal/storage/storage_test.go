package storage

import (
	"context"
	"crypto/rand"
	"encoding/gob"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/rene-roid/kanshi/internal/config"
	"github.com/rene-roid/kanshi/internal/roots"
)

// Sizes are whole 4 KiB blocks and the contents are random, so the space each
// file takes on disk equals its length on any filesystem worth testing on.
const (
	sizeA      = 100 << 10
	sizeDeep   = 48 << 10
	sizeBig    = 200 << 10
	sizeNested = 28 << 10
	sizeSkip   = 500 << 10
)

func write(t *testing.T, path string, size int) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	b := make([]byte, size)
	rand.Read(b)
	if err := os.WriteFile(path, b, 0o644); err != nil {
		t.Fatal(err)
	}
}

// fixture builds:
//
//	root/big.bin, root/link.bin (a hard link to big.bin)
//	root/a/a.bin, root/a/b/c/d/e/deep.bin
//	root/nested/n.bin
//	root/skip/s.bin     — excluded
func fixture(t *testing.T) string {
	root := t.TempDir()
	if real, err := filepath.EvalSymlinks(root); err == nil {
		root = real // macOS-style /tmp links would otherwise not match
	}
	write(t, filepath.Join(root, "big.bin"), sizeBig)
	if err := os.Link(filepath.Join(root, "big.bin"), filepath.Join(root, "link.bin")); err != nil {
		t.Fatal(err)
	}
	write(t, filepath.Join(root, "a", "a.bin"), sizeA)
	write(t, filepath.Join(root, "a", "b", "c", "d", "e", "deep.bin"), sizeDeep)
	write(t, filepath.Join(root, "nested", "n.bin"), sizeNested)
	write(t, filepath.Join(root, "skip", "s.bin"), sizeSkip)
	return root
}

func testConfig(root, db string) config.Config {
	return config.Config{
		TreeDepth:        2,
		StorageCPU:       100,
		StorageExclude:   []string{filepath.Join(root, "skip")},
		StorageInterval:  time.Hour,
		StorageMinRescan: time.Hour,
		StorageCache:     db,
	}
}

func scanner(t *testing.T, root string, rootsSpec ...string) *Scanner {
	t.Helper()
	s := New(testConfig(root, ""), roots.NewResolver(rootsSpec, ""), t.Logf)
	t.Cleanup(func() { s.Close() })
	return s
}

// list reads a folder, walks whatever it queued, and reads it again.
func list(t *testing.T, s *Scanner, root int, rel string) Listing {
	t.Helper()
	if _, ok := s.List(root, rel); !ok {
		t.Fatalf("no root %d", root)
	}
	s.drain(context.Background())
	l, _ := s.List(root, rel)
	if l.Pending != 0 {
		t.Fatalf("%q still has %d pending after the queue drained", rel, l.Pending)
	}
	return l
}

func dirSizes(l Listing) map[string]int64 {
	out := map[string]int64{}
	for _, d := range l.Dirs {
		out[d.Name] = d.Size
	}
	return out
}

func TestListSizesSubfoldersInTheBackground(t *testing.T) {
	root := fixture(t)
	// Windows only de-duplicates hard links inside its system directory.
	old := systemRoot
	systemRoot = func() string { return root }
	defer func() { systemRoot = old }()
	s := scanner(t, root, root)

	first, _ := s.List(0, "")
	if first.Pending != 2 || len(first.Dirs) != 2 {
		t.Fatalf("first listing = %+v, want a and nested pending and skip left out", first)
	}
	if first.Size != first.FileBytes {
		t.Errorf("pending folders should add nothing yet: %+v", first)
	}
	if st := s.Status(); !st.Scanning || st.Queued != 2 {
		t.Errorf("status = %+v, want two walks queued", st)
	}
	if snap := s.Snapshot(); snap.Roots[0].Size != nil {
		t.Error("the root has no size until every folder in it does")
	}

	top := list(t, s, 0, "")
	got := dirSizes(top)
	if got["a"] != sizeA+sizeDeep || got["nested"] != sizeNested || len(got) != 2 {
		t.Errorf("dirs = %v", got)
	}
	if top.Dirs[0].Name != "a" {
		t.Errorf("dirs should be largest first: %+v", top.Dirs)
	}
	if top.FileBytes != sizeBig || top.FileCount != 1 {
		t.Errorf("files: %d bytes in %d files, want the hard link counted once", top.FileBytes, top.FileCount)
	}
	want := int64(sizeBig + sizeA + sizeDeep + sizeNested)
	if top.Size != want {
		t.Errorf("size = %d, want %d", top.Size, want)
	}
	if top.SizedAt == nil {
		t.Error("sized_at should say when the sizes were measured")
	}
	if snap := s.Snapshot(); snap.Roots[0].Size == nil || *snap.Roots[0].Size != want {
		t.Errorf("root summary = %+v", snap.Roots[0])
	}
	if st := s.Status(); st.Scanning || st.UpdatedAt == nil {
		t.Errorf("status after the walks = %+v", st)
	}
}

func TestDrillingPastTheCachedDepthWalksOnDemand(t *testing.T) {
	root := fixture(t)
	s := scanner(t, root, root)
	list(t, s, 0, "")

	// Walking a cached a, a/b and a/b/c (TreeDepth 2), so those open at once.
	ab, _ := s.List(0, "a/b")
	if ab.Pending != 0 || dirSizes(ab)["c"] != sizeDeep {
		t.Errorf("a/b = %+v", ab)
	}
	abc, _ := s.List(0, "a/b/c")
	if abc.Pending != 1 {
		t.Errorf("a/b/c/d is below the cached depth and should be pending: %+v", abc)
	}
	abc = list(t, s, 0, "a/b/c")
	if dirSizes(abc)["d"] != sizeDeep {
		t.Errorf("a/b/c = %+v", abc)
	}
}

func TestPathsOnlyReachWhatAWalkWould(t *testing.T) {
	root := fixture(t)
	s := scanner(t, root, root)
	for rel, want := range map[string]string{
		"a/nope/x": "a",
		"../..":    "",
		"a/../..":  "a",
		"skip":     "",
	} {
		l, ok := s.List(0, rel)
		if !ok || !l.Partial || l.Path != want {
			t.Errorf("%q resolved to %+v, want partial at %q", rel, l, want)
		}
	}
	if runtime.GOOS != "windows" {
		if err := os.Symlink(filepath.Join(root, "a"), filepath.Join(root, "loop")); err != nil {
			t.Fatal(err)
		}
		if l, _ := s.List(0, "loop"); !l.Partial {
			t.Errorf("a symlink was followed: %+v", l)
		}
		if _, ok := dirSizes(list(t, s, 0, ""))["loop"]; ok {
			t.Error("a symlink was listed as a folder")
		}
	}
	if _, ok := s.List(5, ""); ok {
		t.Error("an unknown root should report false")
	}
}

func TestSizesSurviveARestart(t *testing.T) {
	root := fixture(t)
	db := filepath.Join(t.TempDir(), "cache", "storage.cache")
	r := roots.NewResolver([]string{root}, "")

	s := New(testConfig(root, db), r, t.Logf)
	want := list(t, s, 0, "").Size
	s.Close()

	s = New(testConfig(root, db), r, t.Logf)
	defer s.Close()
	l, _ := s.List(0, "")
	if l.Pending != 0 || l.Size != want {
		t.Errorf("after reopening: %+v, want everything sized at %d", l, want)
	}
	if st := s.Status(); st.Scanning {
		t.Errorf("nothing should be walked again: %+v", st)
	}
}

// Writing the cache is the whole file every time, so a queue of walks writes
// it when it runs dry, and once a minute until then.
func TestTheCacheIsSavedOncePerDrain(t *testing.T) {
	root := fixture(t)
	db := filepath.Join(t.TempDir(), "cache", "storage.cache")
	s := New(testConfig(root, db), roots.NewResolver([]string{root}, ""), t.Logf)
	defer s.Close()
	s.cfg.StorageMinRescan = 0
	onDisk := func() (int64, bool) {
		c, err := openCache(db)
		if err != nil {
			t.Fatal(err)
		}
		a, ok := c.get(roots.Key(filepath.Join(root, "a")))
		return a.size, ok
	}
	walkNext := func(w *walker) {
		j, ok := s.next()
		if !ok {
			t.Fatal("nothing queued")
		}
		s.walkOne(context.Background(), w, j)
	}

	if st, _ := s.Rescan(0, ""); st.Queued != 2 {
		t.Fatalf("status = %+v, want a and nested queued", st)
	}
	w := s.newWalker()
	s.saved = time.Now()
	walkNext(w)
	if st := s.Status(); st.Queued != 1 || st.UpdatedAt == nil {
		t.Fatalf("status = %+v, want one walk done and one queued", st)
	}
	if _, ok := onDisk(); ok {
		t.Error("the cache was written after one walk, with another still queued")
	}
	// A long queue is saved along the way.
	s.saved = time.Now().Add(-2 * saveEvery)
	walkNext(w)
	if size, _ := onDisk(); size != sizeA+sizeDeep {
		t.Errorf("a minute into a queue, a is %d on disk, want %d", size, sizeA+sizeDeep)
	}

	write(t, filepath.Join(root, "a", "more.bin"), sizeA)
	s.Rescan(0, "")
	s.drain(context.Background())
	if size, _ := onDisk(); size != 2*sizeA+sizeDeep {
		t.Errorf("after the queue drained, a is %d on disk, want %d", size, 2*sizeA+sizeDeep)
	}
}

func TestAFailedSaveShowsInTheStatus(t *testing.T) {
	root := fixture(t)
	dir := filepath.Join(t.TempDir(), "cache")
	db := filepath.Join(dir, "storage.cache")
	s := New(testConfig(root, db), roots.NewResolver([]string{root}, ""), t.Logf)
	defer s.Close()

	// With a file where its folder was, there is nowhere to write the
	// temporary file, and the index cannot make the folder again either.
	if err := os.RemoveAll(dir); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(dir, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	list(t, s, 0, "")
	if st := s.Status(); st.Error == nil || !strings.HasPrefix(*st.Error, "storage cache: ") {
		t.Fatalf("status = %+v, want the failed save reported", st)
	}

	// The next drain tries again, and the sizes walked meanwhile go with it.
	if err := os.Remove(dir); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	s.cfg.StorageMinRescan = 0
	s.Rescan(0, "")
	s.drain(context.Background())
	if st := s.Status(); st.Error != nil {
		t.Errorf("status = %+v, want the error cleared", st)
	}
	c, err := openCache(db)
	if err != nil {
		t.Fatal(err)
	}
	if nested, _ := c.get(roots.Key(filepath.Join(root, "nested"))); nested.size != sizeNested {
		t.Errorf("nested is %d on disk, want %d", nested.size, sizeNested)
	}
}

func TestStaleAndRescannedFoldersAreWalkedAgain(t *testing.T) {
	root := fixture(t)
	s := scanner(t, root, root)
	list(t, s, 0, "")

	write(t, filepath.Join(root, "a", "more.bin"), sizeA)
	if l, _ := s.List(0, ""); dirSizes(l)["a"] != sizeA+sizeDeep || s.Status().Scanning {
		t.Error("a fresh size should be served from the cache without a walk")
	}

	// Rescan skips folders sized within StorageMinRescan...
	if st, _ := s.Rescan(0, ""); st.Queued != 0 {
		t.Errorf("rescan queued %d folders that were just sized", st.Queued)
	}
	// ...and a size older than StorageInterval is walked when it is shown.
	s.cfg.StorageInterval = time.Nanosecond
	if l, _ := s.List(0, ""); l.Pending != 0 {
		t.Errorf("a stale size should still be shown while it is refreshed: %+v", l)
	}
	if st := s.Status(); st.Queued != 2 {
		t.Errorf("status = %+v, want both folders queued", st)
	}
	s.drain(context.Background())
	s.cfg.StorageInterval = time.Hour
	if l, _ := s.List(0, ""); dirSizes(l)["a"] != 2*sizeA+sizeDeep {
		t.Errorf("a = %d after the refresh", dirSizes(l)["a"])
	}

	s.cfg.StorageMinRescan = 0
	if st, _ := s.Rescan(0, ""); st.Queued != 2 {
		t.Errorf("rescan queued %d, want 2", st.Queued)
	}
}

func TestRemovedFoldersAreForgotten(t *testing.T) {
	root := fixture(t)
	s := scanner(t, root, root)
	list(t, s, 0, "")
	aKey := roots.Key(filepath.Join(root, "a"))
	if _, ok := s.cache.get(joinKey(aKey, "b")); !ok {
		t.Fatal("the walk of a should have cached a/b")
	}

	if err := os.RemoveAll(filepath.Join(root, "a")); err != nil {
		t.Fatal(err)
	}
	if _, ok := dirSizes(list(t, s, 0, ""))["a"]; ok {
		t.Error("a is gone but still listed")
	}
	if _, ok := s.cache.get(joinKey(aKey, "b")); ok {
		t.Error("a is gone but its subfolders are still cached")
	}

	// Recreated under the same name, it is sized afresh.
	write(t, filepath.Join(root, "a", "new.bin"), sizeNested)
	if l, _ := s.List(0, ""); l.Pending != 1 {
		t.Errorf("a recreated folder should be pending: %+v", l)
	}
}

func TestWalksLeaveOtherRootsCached(t *testing.T) {
	root := fixture(t)
	inner := filepath.Join(root, "a", "b")
	s := scanner(t, root, root, inner)
	// Excluded from walks, a/b is what a drive mounted there would be: its
	// own root, and not a subfolder of a.
	s.cfg.StorageExclude = append(s.cfg.StorageExclude, inner)
	list(t, s, 1, "")
	list(t, s, 1, "c")
	deep := roots.Key(filepath.Join(inner, "c", "d", "e"))
	if _, ok := s.cache.get(deep); !ok {
		t.Fatal("walking a/b/c/d should have cached a/b/c/d/e")
	}

	// Walking a, and then listing it without b in it, must leave everything
	// the other root knows alone.
	list(t, s, 0, "")
	list(t, s, 0, "a")
	if _, ok := s.cache.get(deep); !ok {
		t.Error("walking a dropped what the a/b root had cached")
	}
	if snap := s.Snapshot(); snap.Roots[1].Size == nil {
		t.Error("walking a dropped the a/b root's own size")
	}
}

func TestUnreadableDirectoriesAreCounted(t *testing.T) {
	if runtime.GOOS == "windows" || os.Geteuid() == 0 {
		t.Skip("needs a non-root Unix user")
	}
	root := fixture(t)
	locked := filepath.Join(root, "a", "b")
	os.Chmod(locked, 0)
	defer os.Chmod(locked, 0o755)

	s := scanner(t, root, root)
	if top := list(t, s, 0, ""); top.Unreadable != 1 {
		t.Errorf("unreadable = %d, want 1", top.Unreadable)
	}
	if a, _ := s.List(0, "a"); a.Unreadable != 1 {
		t.Errorf("unreadable in a = %d, want 1", a.Unreadable)
	}
	if l, _ := s.List(0, "a/b"); !l.Partial || l.Path != "a" {
		t.Errorf("an unreadable folder resolves to its parent: %+v", l)
	}
}

func TestMissingRootIsLeftOut(t *testing.T) {
	root := fixture(t)
	snap := scanner(t, root, filepath.Join(root, "nope"), root).Snapshot()
	if len(snap.Roots) != 1 || snap.Roots[0].Path != root {
		t.Errorf("roots = %+v", snap.Roots)
	}
}

func TestQueueLeavesNestedFoldersToTheOuterWalk(t *testing.T) {
	s := scanner(t, t.TempDir())
	j := func(p string) job { return job{path: p, key: roots.Key(p)} }
	keys := func() []string {
		var out []string
		for _, q := range s.queue {
			out = append(out, q.path)
		}
		return out
	}
	x, xa, y := filepath.Join("/x"), filepath.Join("/x", "a"), filepath.Join("/y")

	s.enqueue([]job{j(xa), j(y)}, stale)
	s.enqueue([]job{j(x)}, stale)
	if got := keys(); len(got) != 2 || got[0] != y || got[1] != x {
		t.Errorf("queue = %v, want x to replace x/a", got)
	}
	s.enqueue([]job{j(xa)}, urgent)
	if got := keys(); len(got) != 2 || got[0] != x {
		t.Errorf("queue = %v, want x moved to the front for x/a", got)
	}

	// Once x has been moved up front for x/a, a sibling in the same batch is
	// covered by it too, rather than queued for a second walk.
	xb := filepath.Join("/x", "b")
	s.enqueue([]job{j(y)}, urgent)
	s.enqueue([]job{j(xa), j(xb)}, urgent)
	if got := keys(); len(got) != 2 || got[0] != x || got[1] != y {
		t.Errorf("queue = %v, want x then y and nothing inside x", got)
	}
}

// A full walk asked for inside a folder that is queued makes that folder's
// walk a full one. Inside a walk already running from its index it has to
// wait for its own.
func TestAFullWalkIsNotLeftToOneFromTheIndex(t *testing.T) {
	s := scanner(t, t.TempDir())
	j := func(p string, full bool) job {
		p = filepath.Join(string(filepath.Separator), filepath.FromSlash(p))
		return job{path: p, key: roots.Key(p), full: full}
	}
	type got struct {
		path         string
		urgent, full bool
	}
	queue := func() []got {
		var out []got
		for _, q := range s.queue {
			out = append(out, got{filepath.ToSlash(q.path[1:]), q.kind == urgent, q.full})
		}
		return out
	}

	s.enqueue([]job{j("x", false), j("y", false)}, stale)
	s.enqueue([]job{j("y/a", true)}, stale)
	if q, want := queue(), []got{{"x", false, false}, {"y", false, true}}; !slices.Equal(q, want) {
		t.Errorf("queue = %v, want %v: y takes on the full walk and keeps its place", q, want)
	}
	s.enqueue([]job{j("x/a", true)}, urgent)
	if q, want := queue(), []got{{"x", true, true}, {"y", false, true}}; !slices.Equal(q, want) {
		t.Errorf("queue = %v, want %v", q, want)
	}

	// A new folder that replaces a full one inside it is full too.
	s.enqueue([]job{j("z/a", true)}, stale)
	s.enqueue([]job{j("z", false)}, stale)
	if q := queue(); q[2] != (got{"z", false, true}) {
		t.Errorf("queue = %v, want z full in place of z/a", q)
	}

	s = scanner(t, t.TempDir())
	s.enqueue([]job{j("run", false)}, stale)
	s.next()
	s.enqueue([]job{j("run/a", false)}, urgent)
	if q := queue(); len(q) != 0 || s.current.kind != urgent {
		t.Errorf("queue = %v, want run/a left to the walk of run", q)
	}
	s.enqueue([]job{j("run/a", true), j("run", true)}, urgent)
	if q, want := queue(), []got{{"run", true, true}}; !slices.Equal(q, want) {
		t.Errorf("queue = %v, want %v after the walk of run from its index", q, want)
	}
}

func TestDropStaleKeepsWhatSomeoneIsWaitingFor(t *testing.T) {
	s := scanner(t, t.TempDir())
	j := func(p string) job {
		p = filepath.Join(string(filepath.Separator), filepath.FromSlash(p))
		return job{path: p, key: roots.Key(p)}
	}
	queue := func() []string {
		var out []string
		for _, q := range s.queue {
			out = append(out, filepath.ToSlash(q.path[1:]))
		}
		return out
	}

	s.enqueue([]job{j("old/a"), j("old/b"), j("both"), j("new/b")}, stale)
	// A missing folder inside one queued as stale: that walk is now waited for.
	s.enqueue([]job{j("new/a"), j("both/inner")}, urgent)
	// A stale folder that replaces a missing one inside it is waited for too.
	s.enqueue([]job{j("new")}, stale)
	if got, want := queue(), []string{"both", "old/a", "old/b", "new"}; !slices.Equal(got, want) {
		t.Fatalf("queue = %v, want %v", got, want)
	}
	s.Watching(false)
	if got, want := queue(), []string{"both", "new"}; !slices.Equal(got, want) {
		t.Errorf("queue after DropStale = %v, want %v", got, want)
	}
	if st := s.Status(); st.Queued != 2 || len(s.queued) != 2 {
		t.Errorf("status = %+v with %d keys, want 2 queued", st, len(s.queued))
	}
	// What was dropped can be queued again.
	s.enqueue([]job{j("old/a")}, stale)
	if got, want := queue(), []string{"both", "new", "old/a"}; !slices.Equal(got, want) {
		t.Errorf("queue = %v, want %v", got, want)
	}

	// A running refresh is stopped, and no longer stands in for the folders
	// inside it...
	s = scanner(t, t.TempDir())
	s.enqueue([]job{j("run")}, stale)
	if cur, _ := s.next(); cur.path != j("run").path || cur.kind != stale {
		t.Fatalf("walking %+v, want run as a refresh", cur)
	}
	s.Watching(false)
	s.enqueue([]job{j("run/inner")}, urgent)
	if got, want := queue(), []string{"run/inner"}; !s.stopped || !slices.Equal(got, want) {
		t.Errorf("stopped = %v, queue = %v; want run stopped and %v queued", s.stopped, got, want)
	}
	// ...unless a listing started waiting on it first.
	s = scanner(t, t.TempDir())
	s.enqueue([]job{j("run")}, stale)
	s.next()
	s.enqueue([]job{j("run/inner")}, urgent)
	s.Watching(false)
	if st := s.Status(); s.stopped || st.Queued != 0 || !st.Scanning {
		t.Errorf("stopped = %v, status = %+v; want run to carry on alone", s.stopped, st)
	}
}

// A refresh that is under way when the last viewer leaves stops where it is,
// and none of it reaches the cache.
func TestDropStaleStopsARunningRefresh(t *testing.T) {
	root := t.TempDir()
	if real, err := filepath.EvalSymlinks(root); err == nil {
		root = real
	}
	write(t, filepath.Join(root, "wide", "data.bin"), sizeA)
	for i := 0; i < throttleEvery+100; i++ {
		if err := os.WriteFile(filepath.Join(root, "wide", fmt.Sprintf("f%05d", i)), nil, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	s := scanner(t, root, root)
	wide := list(t, s, 0, "").Dirs[0]
	if wide.Name != "wide" || wide.Size != sizeA {
		t.Fatalf("wide = %+v, want it sized at %d", wide, sizeA)
	}
	sizedAt := *s.Status().UpdatedAt
	write(t, filepath.Join(root, "wide", "more.bin"), sizeBig)

	// The walker checks its CPU use part-way through the folder, which here
	// is the moment the last viewer leaves.
	leaves := 0
	walkWide := func() {
		t.Helper()
		j, ok := s.next()
		if !ok {
			t.Fatal("nothing queued")
		}
		w := s.newWalker()
		th, _, _ := fakeThrottle(10)
		used := th.used
		th.used = func() time.Duration {
			leaves++
			s.Watching(false)
			return used()
		}
		w.pace = th
		s.walkOne(context.Background(), w, j)
	}

	s.cfg.StorageInterval = time.Nanosecond
	if l, _ := s.List(0, ""); l.Pending != 0 || s.Status().Queued != 1 {
		t.Fatalf("listing = %+v, status = %+v; want wide queued as stale", l, s.Status())
	}
	s.cfg.StorageInterval = time.Hour
	walkWide()
	if done := s.progressDone.Load(); leaves != 1 || done != 0 {
		t.Errorf("the walk checked in %d times and counted %d bytes, want it stopped inside the folder", leaves, done)
	}
	if st := s.Status(); st.Scanning || st.Queued != 0 || *st.UpdatedAt != sizedAt {
		t.Errorf("status = %+v, want nothing running and nothing new recorded", st)
	}
	if l, _ := s.List(0, ""); l.Dirs[0].Size != sizeA {
		t.Errorf("wide = %d after a dropped refresh, want the old %d", l.Dirs[0].Size, sizeA)
	}

	// The same walk asked for by hand runs to the end.
	s.cfg.StorageMinRescan = 0
	s.Rescan(0, "")
	walkWide()
	if l, _ := s.List(0, ""); l.Dirs[0].Size != sizeA+sizeBig || leaves != 2 {
		t.Errorf("wide = %d after %d checks, want %d after 2", l.Dirs[0].Size, leaves, sizeA+sizeBig)
	}
}

// A folder with tens of thousands of subfolders queues them all at once, and
// queues them again every time the page re-reads it. Both happen under the
// lock Status takes on every live frame.
func TestQueueingAWideFolderIsNotQuadratic(t *testing.T) {
	s := scanner(t, t.TempDir())
	const n = 20000
	jobs := make([]job, n)
	for i := range jobs {
		p := filepath.Join("/wide", fmt.Sprintf("d%05d", i))
		jobs[i] = job{path: p, key: roots.Key(p)}
	}
	started := time.Now()
	s.enqueue(jobs, stale)
	s.enqueue(jobs, stale)
	// The same folders, now urgent: all of them move up front, in order.
	s.enqueue(jobs[n/2:], urgent)
	if took := time.Since(started); took > 2*time.Second {
		t.Errorf("queueing %d folders three times took %v", n, took)
	}
	if st := s.Status(); st.Queued != n || !st.Scanning {
		t.Errorf("status = %+v, want %d queued", st, n)
	}
	if first, last := s.queue[0].path, s.queue[n-1].path; first != jobs[n/2].path || last != jobs[n/2-1].path {
		t.Errorf("queue runs from %s to %s, want the urgent half first", first, last)
	}

	// One walk of the folder they are all in replaces every one of them.
	wide := filepath.Join("/wide")
	s.enqueue([]job{{path: wide, key: roots.Key(wide)}}, urgent)
	if st := s.Status(); st.Queued != 1 || len(s.queued) != 1 {
		t.Errorf("status = %+v with %d keys, want only the parent queued", st, len(s.queued))
	}
}

func TestParentKey(t *testing.T) {
	sep := roots.Sep
	root := roots.Key(string(filepath.Separator))
	deep := root + "a" + sep + "b:" + sep + "c"
	var got []string
	for key, ok := deep, true; ok; key, ok = parentKey(key) {
		got = append(got, key)
	}
	want := []string{deep, root + "a" + sep + "b:", root + "a", root}
	if !slices.Equal(got, want) {
		t.Errorf("ancestors of %s = %q, want %q", deep, got, want)
	}
}

// A listing counts every file but names only the largest, so what it costs in
// memory must not grow with the folder.
func TestListingAHugeFolderKeepsOnlyWhatItShows(t *testing.T) {
	root := t.TempDir()
	if real, err := filepath.EvalSymlinks(root); err == nil {
		root = real
	}
	const empty, sized = 6000, 40
	write(t, filepath.Join(root, "many", "sub", "x.bin"), 4096)
	for i := 0; i < empty; i++ {
		if err := os.WriteFile(filepath.Join(root, "many", fmt.Sprintf("e%05d", i)), nil, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	var total int64
	for i := 1; i <= sized; i++ {
		write(t, filepath.Join(root, "many", fmt.Sprintf("s%02d", i)), i*4096)
		total += int64(i * 4096)
	}
	s := scanner(t, root, root)
	s.List(0, "many") // the roots are resolved and the page cache warm

	var before, after runtime.MemStats
	runtime.ReadMemStats(&before)
	l, _ := s.List(0, "many")
	runtime.ReadMemStats(&after)

	if l.FileCount != empty+sized || l.FileBytes != total || len(l.Dirs) != 1 || l.Dirs[0].Name != "sub" {
		t.Errorf("listing = %d files, %d bytes, dirs %+v; want %d files, %d bytes and sub", l.FileCount, l.FileBytes, l.Dirs, empty+sized, total)
	}
	if len(l.Files) != topFiles || l.Files[0] != (Entry{Name: "s40", Size: 40 * 4096}) || l.Files[topFiles-1] != (Entry{Name: "s09", Size: 9 * 4096}) {
		t.Errorf("files = %+v, want the %d largest, s40 down to s09", l.Files, topFiles)
	}
	// The reader's buffer is 32 or 64 KB of this; an entry kept per file
	// would be several times the limit.
	if got := after.TotalAlloc - before.TotalAlloc; got > 160<<10 {
		t.Errorf("listing %d files allocated %d KB, want it not to grow with the folder", l.FileCount, got>>10)
	} else {
		t.Logf("listing %d files allocated %d KB", l.FileCount, got>>10)
	}
}

// fakeThrottle is a throttle on a clock that only moves when the test, or a
// pause, moves it.
func fakeThrottle(percent float64) (th *throttle, work func(cpu, wall time.Duration), pauses *[]time.Duration) {
	clock, cpu := time.Unix(0, 0), time.Duration(0)
	pauses = new([]time.Duration)
	th = newThrottle(percent)
	th.now = func() time.Time { return clock }
	th.used = func() time.Duration { return cpu }
	th.sleep = func(_ context.Context, d time.Duration) error {
		*pauses = append(*pauses, d)
		clock = clock.Add(d)
		return nil
	}
	th.mark, th.cpu = clock, cpu
	work = func(c, wall time.Duration) {
		cpu += c
		clock = clock.Add(wall)
	}
	return th, work, pauses
}

func TestThrottleCarriesWhatOnePauseCannotCover(t *testing.T) {
	th, work, pauses := fakeThrottle(10)
	ctx := context.Background()

	// A second of CPU in one stretch, at 10%, is owed nine seconds of sleep.
	// One pause is never longer than throttlePause, so the rest follows.
	work(time.Second, time.Second)
	for i := 0; i < 8; i++ {
		if err := th.wait(ctx, throttleEvery); err != nil {
			t.Fatal(err)
		}
	}
	s := time.Second
	if want := []time.Duration{2 * s, 2 * s, 2 * s, 2 * s, s}; !slices.Equal(*pauses, want) {
		t.Errorf("pauses = %v, want %v", *pauses, want)
	}

	// Stretches too short to be worth a timer add up rather than vanish:
	// 90 µs of CPU in 100 µs owes 800 µs each time.
	*pauses = nil
	for i := 0; i < 5; i++ {
		work(90*time.Microsecond, 100*time.Microsecond)
		th.wait(ctx, throttleEvery)
	}
	if want := []time.Duration{1600 * time.Microsecond, 1600 * time.Microsecond}; !slices.Equal(*pauses, want) {
		t.Errorf("pauses = %v, want %v", *pauses, want)
	}

	// Time spent waiting on the disk pays off what is owed, but is not
	// banked against later work.
	*pauses = nil
	work(time.Millisecond, time.Minute)
	th.wait(ctx, throttleEvery)
	work(10*time.Millisecond, 10*time.Millisecond)
	th.wait(ctx, throttleEvery)
	if want := []time.Duration{90 * time.Millisecond}; !slices.Equal(*pauses, want) {
		t.Errorf("pauses = %v, want %v", *pauses, want)
	}
}

// One directory can be most of a walk, so the throttle has to act inside it
// and not only once it has all been read.
func TestAHugeDirectoryIsPacedFromInside(t *testing.T) {
	dir := t.TempDir()
	const files = 2*throttleEvery + 500
	for i := 0; i < files; i++ {
		if err := os.WriteFile(filepath.Join(dir, fmt.Sprintf("f%05d", i)), nil, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	rest := 500
	if runtime.GOOS != "windows" {
		rest += 2 // "." and ".." are read too
	}

	rd := newDirReader()
	var ticks []int
	rd.tick = func(n int) error {
		ticks = append(ticks, n)
		return nil
	}
	entries := 0
	seen, err := rd.read(cstring(dir), false, func(*dirEntry) { entries++ })
	if err != nil || entries != files || seen != rest || !slices.Equal(ticks, []int{throttleEvery, throttleEvery}) {
		t.Errorf("read %d entries, %d left over, ticks %v, err %v; want %d, %d and two ticks of %d",
			entries, seen, ticks, err, files, rest, throttleEvery)
	}

	// A walk of it sleeps twice on the way through: 5 ms of CPU at 10% is
	// owed 45 ms each time.
	th, work, pauses := fakeThrottle(10)
	w := &walker{maxDepth: 1, progress: new(atomic.Int64), pace: th, rd: rd}
	used := th.used
	th.used = func() time.Duration {
		work(5*time.Millisecond, 5*time.Millisecond)
		return used()
	}
	if _, err := w.walk(context.Background(), dir, false); err != nil {
		t.Fatal(err)
	}
	ms := time.Millisecond
	if want := []time.Duration{45 * ms, 45 * ms}; !slices.Equal(*pauses, want) {
		t.Errorf("pauses = %v, want %v", *pauses, want)
	}

	// Cancelled part-way through, it stops there.
	ctx, cancel := context.WithCancel(context.Background())
	th.sleep = func(context.Context, time.Duration) error {
		cancel()
		return ctx.Err()
	}
	if tree, err := w.walk(ctx, dir, false); tree != nil || !errors.Is(err, context.Canceled) {
		t.Errorf("walk = %v, %v, want it cancelled", tree, err)
	}
}

func TestDeleteSubtreeLeavesSiblingsAndOtherRoots(t *testing.T) {
	c, _ := openCache("")
	sep := roots.Sep
	base := filepath.Join(string(filepath.Separator), "data")
	b := base + sep + "b"
	paths := []string{
		// Removed along with b.
		b, b + sep + "c", b + sep + "c" + sep + "d",
		// Siblings whose names start the same way.
		base, base + sep + "b.x", base + sep + "b0", base + sep + "b0" + sep + "e", base + sep + "bc",
		// Another root inside b, and what is cached under it.
		b + sep + "mnt", b + sep + "mnt" + sep + "f", b + sep + "mnt" + sep + "f" + sep + "g",
	}
	for _, p := range paths {
		c.put(roots.Key(p), sized{size: 1, at: time.Now()})
	}
	c.mu.Lock()
	c.deleteSubtree(roots.Key(b), []string{roots.Key(b + sep + "mnt")})
	c.mu.Unlock()
	for i, p := range paths {
		if _, ok := c.get(roots.Key(p)); ok == (i < 3) {
			t.Errorf("%s: cached = %v", p, ok)
		}
	}
}

func TestAnUnusableCacheFileStartsEmpty(t *testing.T) {
	path := filepath.Join(t.TempDir(), "storage.cache")
	if err := os.WriteFile(path, []byte("not a cache"), 0o644); err != nil {
		t.Fatal(err)
	}
	c, err := openCache(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(c.dirs) != 0 {
		t.Errorf("dirs = %v", c.dirs)
	}
	c.put(roots.Key(filepath.Join(string(filepath.Separator), "x")), sized{size: 7, at: time.Now()})
	if err := c.close(); err != nil {
		t.Fatal(err)
	}
	if c, _ = openCache(path); len(c.dirs) != 1 {
		t.Errorf("the rewritten cache did not load back: %v", c.dirs)
	}
	if matches, _ := filepath.Glob(path + ".*"); len(matches) != 0 {
		t.Errorf("temporary files left behind: %v", matches)
	}
}

// backdate moves every measurement in the cache back by d, as if the walks
// had happened that long ago.
func backdate(s *Scanner, d time.Duration) {
	s.cache.mu.Lock()
	defer s.cache.mu.Unlock()
	for _, m := range s.cache.dirs {
		for name, e := range m {
			e.at = e.at.Add(-d)
			if !e.prevAt.IsZero() {
				e.prevAt = e.prevAt.Add(-d)
			}
			m[name] = e
		}
	}
}

func TestAFolderRemembersWhatItWasBefore(t *testing.T) {
	root := fixture(t)
	db := filepath.Join(t.TempDir(), "storage.cache")
	r := roots.NewResolver([]string{root}, "")
	s := New(testConfig(root, db), r, t.Logf)
	s.cfg.StorageMinRescan = 0
	rescan := func() Listing {
		t.Helper()
		s.Rescan(0, "")
		s.drain(context.Background())
		l, _ := s.List(0, "")
		return l
	}
	entry := func(l Listing, name string) Entry {
		t.Helper()
		for _, d := range l.Dirs {
			if d.Name == name {
				return d
			}
		}
		t.Fatalf("no %s in %+v", name, l.Dirs)
		return Entry{}
	}

	first := list(t, s, 0, "")
	write(t, filepath.Join(root, "a", "more.bin"), sizeA)
	// Measured once, and again straight after: nothing to compare with yet.
	l := rescan()
	if a := entry(l, "a"); a.Size != 2*sizeA+sizeDeep || a.Prev != nil || a.PrevAt != nil || l.Prev != nil {
		t.Fatalf("a = %+v, listing prev %v; want 2A+deep and no earlier size", a, l.Prev)
	}

	backdate(s, 2*time.Hour)
	before := time.Now().Add(-2 * time.Hour).Unix()
	write(t, filepath.Join(root, "a", "big.bin"), sizeBig)
	l = rescan()
	a := entry(l, "a")
	if a.Size != 2*sizeA+sizeDeep+sizeBig || a.Prev == nil || *a.Prev != 2*sizeA+sizeDeep {
		t.Fatalf("two hours on, a = %+v; want %d with %d before", a, 2*sizeA+sizeDeep+sizeBig, 2*sizeA+sizeDeep)
	}
	baseline := *a.PrevAt
	if at := int64(baseline); at < before-5 || at > before+5 {
		t.Errorf("a's earlier size is dated %d, want about %d", at, before)
	}

	// Another rescan within the hour keeps that baseline rather than
	// comparing with a size a minute old.
	write(t, filepath.Join(root, "nested", "more.bin"), sizeA)
	l = rescan()
	a, nested := entry(l, "a"), entry(l, "nested")
	if *a.Prev != 2*sizeA+sizeDeep || *a.PrevAt != baseline {
		t.Errorf("a = %+v after a second rescan, want the baseline of two hours ago kept", a)
	}
	if nested.Size != sizeNested+sizeA || *nested.Prev != sizeNested {
		t.Errorf("nested = %+v, want %d with %d before", nested, sizeNested+sizeA, sizeNested)
	}
	// The folder's own: everything but what its subfolders grew by.
	grown := int64(sizeBig + sizeA)
	if l.Size != first.Size+sizeA+grown || l.Prev == nil || *l.Prev != l.Size-grown || *l.PrevAt != baseline {
		t.Errorf("listing = %d with prev %v at %v, want prev %d", l.Size, l.Prev, l.PrevAt, l.Size-grown)
	}
	if snap := s.Snapshot().Roots[0]; snap.Prev == nil || *snap.Prev != *l.Prev || *snap.PrevAt != *l.PrevAt {
		t.Errorf("root = %+v, want the listing's %d", snap, *l.Prev)
	}

	// Both survive a restart.
	s.Close()
	s = New(testConfig(root, db), r, t.Logf)
	defer s.Close()
	again, _ := s.List(0, "")
	if a := entry(again, "a"); a.Prev == nil || *a.Prev != 2*sizeA+sizeDeep || *a.PrevAt != baseline {
		t.Errorf("after a restart a = %+v", a)
	}
}

// A cache written before folders kept their earlier size still loads, with
// nothing to compare against.
func TestACacheFromBeforeEarlierSizesLoads(t *testing.T) {
	type oldEntry struct {
		Size       int64
		Unreadable int
		SizedAt    int64
	}
	type oldFile struct {
		Version int
		Dirs    map[string]map[string]oldEntry
	}
	path := filepath.Join(t.TempDir(), "storage.cache")
	f, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	at := time.Now().Add(-time.Hour).Unix()
	err = gob.NewEncoder(f).Encode(oldFile{Version: cacheVersion, Dirs: map[string]map[string]oldEntry{
		"/x": {"y": {Size: 4096, Unreadable: 1, SizedAt: at}},
	}})
	if f.Close(); err != nil {
		t.Fatal(err)
	}
	c, err := openCache(path)
	if err != nil {
		t.Fatal(err)
	}
	got, ok := c.dirs["/x"]["y"]
	if !ok || got.size != 4096 || got.unreadable != 1 || got.at.Unix() != at || !got.prevAt.IsZero() {
		t.Errorf("loaded %+v, %v; want 4096 bytes, one unreadable, nothing before", got, ok)
	}
}

func TestBackgroundWalksComeLastAndStepAside(t *testing.T) {
	s := scanner(t, t.TempDir())
	j := func(p string) job {
		p = filepath.Join(string(filepath.Separator), filepath.FromSlash(p))
		return job{path: p, key: roots.Key(p)}
	}
	type got struct {
		path string
		kind jobKind
	}
	queue := func() []got {
		var out []got
		for _, q := range s.queue {
			out = append(out, got{filepath.ToSlash(q.path[1:]), q.kind})
		}
		return out
	}

	s.enqueue([]job{j("p"), j("q"), j("m")}, background)
	s.enqueue([]job{j("r")}, stale)
	s.enqueue([]job{j("u")}, urgent)
	if q, want := queue(), []got{{"u", urgent}, {"r", stale}, {"p", background}, {"q", background}, {"m", background}}; !slices.Equal(q, want) {
		t.Fatalf("queue = %v, want %v", q, want)
	}
	// A stale folder inside a background one makes it a stale walk, ahead
	// of the background ones and given up with the rest when the room
	// empties. Background walks are not.
	s.enqueue([]job{j("m/x")}, stale)
	if q, want := queue(), []got{{"u", urgent}, {"r", stale}, {"m", stale}, {"p", background}, {"q", background}}; !slices.Equal(q, want) {
		t.Fatalf("queue = %v, want %v", q, want)
	}
	s.Watching(false)
	if q, want := queue(), []got{{"u", urgent}, {"p", background}, {"q", background}}; !slices.Equal(q, want) {
		t.Errorf("queue after the last viewer left = %v, want %v", q, want)
	}

	// A background walk under way stops for anything else, and goes back
	// in the queue behind it...
	s = scanner(t, t.TempDir())
	s.enqueue([]job{j("run"), j("other")}, background)
	s.next()
	s.enqueue([]job{j("next")}, background)
	if s.stopped {
		t.Fatal("another background walk stopped the one under way")
	}
	s.enqueue([]job{j("x")}, stale)
	if q, want := queue(), []got{{"x", stale}, {"other", background}, {"next", background}, {"run", background}}; !s.stopped || !slices.Equal(q, want) {
		t.Errorf("stopped = %v, queue = %v; want run stopped and %v", s.stopped, q, want)
	}
	// ...or ahead of it, for a folder inside it that someone is waiting for.
	s = scanner(t, t.TempDir())
	s.enqueue([]job{j("run"), j("other")}, background)
	s.next()
	s.enqueue([]job{j("run/inner")}, urgent)
	if q, want := queue(), []got{{"run", urgent}, {"other", background}}; !s.stopped || !slices.Equal(q, want) {
		t.Errorf("stopped = %v, queue = %v; want run stopped and %v", s.stopped, q, want)
	}
}

// refreshTree builds root/p/p1/f.bin and root/q/q1/f.bin, and lists p and
// then q, so each has one subfolder sized and q was opened last.
func refreshTree(t *testing.T) (string, *Scanner) {
	root := t.TempDir()
	if real, err := filepath.EvalSymlinks(root); err == nil {
		root = real
	}
	write(t, filepath.Join(root, "p", "p1", "f.bin"), sizeA)
	write(t, filepath.Join(root, "q", "q1", "f.bin"), sizeNested)
	cfg := testConfig(root, filepath.Join(t.TempDir(), "storage.cache"))
	cfg.StorageRefresh = true
	s := New(cfg, roots.NewResolver([]string{root}, ""), t.Logf)
	t.Cleanup(func() { s.Close() })
	list(t, s, 0, "p")
	time.Sleep(10 * time.Millisecond) // q is opened after p, by the clock
	list(t, s, 0, "q")
	return root, s
}

func TestOpenedFoldersAreKeptFreshInTheBackground(t *testing.T) {
	root, s := refreshTree(t)
	queue := func() []string {
		var out []string
		for _, q := range s.queue {
			if q.kind != background {
				t.Errorf("%s is queued as %d, want a background walk", q.label, q.kind)
			}
			// By key: Windows keeps only lower-cased names in the cache, so a
			// background walk's path is lower-cased too.
			out = append(out, filepath.ToSlash(strings.TrimPrefix(q.key, roots.Key(root))))
		}
		return out
	}

	// Sized just now, nothing is due.
	s.refresh(time.Now())
	if st := s.Status(); st.Queued != 0 {
		t.Fatalf("status = %+v, want nothing queued for sizes a moment old", st)
	}
	// Three quarters of the interval on, both are, q's first.
	backdate(s, 46*time.Minute)
	s.refresh(time.Now())
	if got, want := queue(), []string{"/q/q1", "/p/p1"}; !slices.Equal(got, want) {
		t.Fatalf("queue = %v, want %v", got, want)
	}
	write(t, filepath.Join(root, "q", "q1", "more.bin"), sizeA)
	s.drain(context.Background())

	// So the next visit finds them fresh, and walks nothing.
	l, _ := s.List(0, "q")
	if st := s.Status(); st.Queued != 0 || st.Scanning || dirSizes(l)["q1"] != sizeNested+sizeA {
		t.Errorf("q1 = %d with status %+v, want %d and nothing queued", dirSizes(l)["q1"], st, sizeNested+sizeA)
	}

	// A folder last opened more than two weeks ago is let go, and forgotten.
	backdate(s, 46*time.Minute)
	s.cache.mu.Lock()
	s.cache.opened[roots.Key(filepath.Join(root, "p"))] = time.Now().Add(-openedFor - time.Minute)
	s.cache.mu.Unlock()
	s.refresh(time.Now())
	if got, want := queue(), []string{"/q/q1"}; !slices.Equal(got, want) {
		t.Errorf("queue = %v, want %v", got, want)
	}
	if _, ok := s.cache.opened[roots.Key(filepath.Join(root, "p"))]; ok {
		t.Error("p is still remembered as opened")
	}

	// What was opened survives a restart.
	s.drain(context.Background())
	s.Close()
	again := New(s.cfg, s.roots, t.Logf)
	defer again.Close()
	if at, ok := again.cache.opened[roots.Key(filepath.Join(root, "q"))]; !ok || time.Since(at) > time.Minute {
		t.Errorf("q opened at %v, %v after a restart", at, ok)
	}
}

// The timer runs while nobody is watching, and only with the setting on.
func TestTheRefreshTimerRunsForAnEmptyRoom(t *testing.T) {
	old := refreshEvery
	refreshEvery = 5 * time.Millisecond
	defer func() { refreshEvery = old }()
	root, s := refreshTree(t)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go s.Loop(ctx)
	sizedAt := func() time.Time {
		c, _ := s.cache.get(roots.Key(filepath.Join(root, "q", "q1")))
		return c.at
	}
	waitFor := func(what string, ok func() bool) {
		t.Helper()
		for deadline := time.Now().Add(5 * time.Second); !ok(); time.Sleep(5 * time.Millisecond) {
			if time.Now().After(deadline) {
				t.Fatalf("gave up waiting for %s", what)
			}
		}
	}

	backdate(s, 46*time.Minute)
	before := sizedAt()
	time.Sleep(50 * time.Millisecond)
	if sizedAt() != before {
		t.Fatal("refreshed while someone was watching")
	}
	s.Watching(false)
	waitFor("q1 to be walked again", func() bool { return time.Since(sizedAt()) < time.Minute })
	// p1 was queued with it; on a slow machine it can still be waiting.
	waitFor("the queue to empty", func() bool { st := s.Status(); return !st.Scanning && st.Queued == 0 })

	s.Watching(true)
	time.Sleep(20 * time.Millisecond) // any tick already under way
	backdate(s, 46*time.Minute)
	before = sizedAt()
	time.Sleep(50 * time.Millisecond)
	if sizedAt() != before || s.Status().Queued != 0 {
		t.Error("refreshed with a viewer back")
	}

	// With the setting off there is no timer at all.
	_, off := refreshTree(t)
	off.cfg.StorageRefresh = false
	off.Watching(false)
	if off.idle || len(off.watch) != 0 {
		t.Error("with the refresh off, an empty room still started its timer")
	}
}
