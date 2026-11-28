package storage

import (
	"context"
	"io/fs"
	"maps"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/rene-roid/kanshi/internal/roots"
)

// indexedTemp is a scratch directory on a filesystem the walk keeps an index
// for. A container's /tmp is overlayfs, which it does not; its /dev/shm is
// tmpfs, which it does.
func indexedTemp(t *testing.T) string {
	t.Helper()
	dir := t.TempDir()
	if real, err := filepath.EvalSymlinks(dir); err == nil {
		dir = real
	}
	if keepsDirCtime(dir) {
		return dir
	}
	dir, err := os.MkdirTemp("/dev/shm", "kanshi-test-")
	if err != nil {
		t.Skipf("the temporary directory is on a filesystem walked in full every time, and so is /dev/shm: %v", err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	if !keepsDirCtime(dir) {
		t.Skip("neither the temporary directory nor /dev/shm is on a filesystem an index is kept for")
	}
	return dir
}

// grove builds:
//
//	root/top.bin
//	root/a/a1.bin, a2.bin
//	root/a/sub/s1.bin, s2.bin
//	root/a/sub/deep/d1.bin   — below the depth that gets a node
//	root/b/b1.bin, b2.bin
//	root/c/                  — empty
//	root/d/x/y/z/w.bin
//
// Nine directories under the root, and nine files.
func grove(t *testing.T) string {
	root := indexedTemp(t)
	write(t, filepath.Join(root, "top.bin"), 8<<10)
	write(t, filepath.Join(root, "a", "a1.bin"), 100<<10)
	write(t, filepath.Join(root, "a", "a2.bin"), 12<<10)
	write(t, filepath.Join(root, "a", "sub", "s1.bin"), 20<<10)
	write(t, filepath.Join(root, "a", "sub", "s2.bin"), 4<<10)
	write(t, filepath.Join(root, "a", "sub", "deep", "d1.bin"), 48<<10)
	write(t, filepath.Join(root, "b", "b1.bin"), 28<<10)
	write(t, filepath.Join(root, "b", "b2.bin"), 16<<10)
	write(t, filepath.Join(root, "d", "x", "y", "z", "w.bin"), 8<<10)
	if err := os.Mkdir(filepath.Join(root, "c"), 0o755); err != nil {
		t.Fatal(err)
	}
	return root
}

// count returns how many directories and files are under root, which is how
// many stats a walk from an unchanged index and a full walk take.
func count(t *testing.T, root string) (dirs, all int) {
	t.Helper()
	err := filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil || path == root {
			return err
		}
		if all++; d.IsDir() {
			dirs++
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	return dirs, all
}

// age makes every file under root look written three days ago. It leaves the
// directories' ctimes alone.
func age(t *testing.T, root string) {
	t.Helper()
	old := time.Now().Add(-72 * time.Hour)
	err := filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return err
		}
		return os.Chtimes(path, old, old)
	})
	if err != nil {
		t.Fatal(err)
	}
}

// grow writes n more bytes to the end of a file, where it lies: nothing about
// its directory changes.
func grow(t *testing.T, path string, n int) {
	t.Helper()
	f, err := os.OpenFile(path, os.O_WRONLY|os.O_APPEND, 0)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	if _, err := f.Write(make([]byte, n)); err != nil {
		t.Fatal(err)
	}
}

// walks is one folder walked again and again, each time by a new walker with
// the index the last one left, as each batch of walks has.
type walks struct {
	t        *testing.T
	root     string
	cache    string
	excluded map[string]bool
	// The time the walks believe it is. It starts three days on, when nothing
	// the test has just made is recent: no file is hot and no directory racy.
	now func() time.Time
}

func newWalks(t *testing.T, root string) *walks {
	x := &walks{t: t, root: root, cache: filepath.Join(t.TempDir(), "storage.cache")}
	x.at(72 * time.Hour)
	return x
}

// at sets the walks' clock to a fixed time, this far from now.
func (x *walks) at(ahead time.Duration) {
	at := time.Now().Add(ahead)
	x.now = func() time.Time { return at }
}

func (x *walks) file() string {
	return newIndexStore(x.cache, nil).file(roots.Key(x.root))
}

func (x *walks) run(indexed bool) (*tree, int) {
	x.t.Helper()
	w := &walker{maxDepth: 2, excluded: x.excluded, progress: new(atomic.Int64), pace: newThrottle(100), rd: newDirReader()}
	if indexed {
		w.index = newIndexStore(x.cache, func(err error) { x.t.Errorf("index: %v", err) })
		w.index.now = func() time.Time { return x.now() }
	}
	tree, err := w.walk(context.Background(), x.root, false)
	if err != nil {
		x.t.Fatal(err)
	}
	return tree, w.rd.stats
}

// walk walks from the index, and returns the tree and the stats it took.
func (x *walks) walk() (*tree, int) { return x.run(true) }

// full walks with no index at all.
func (x *walks) full() (*tree, int) { return x.run(false) }

// flat is a tree as path → files directly inside, total and unreadable, so
// two walks compare whatever order they met the folders in.
func flat(t *tree) map[string][3]int64 {
	out := map[string][3]int64{}
	var add func(i int32, path string)
	add = func(i int32, path string) {
		n := t.nodes[i]
		out[path] = [3]int64{n.bytes, n.size, int64(n.unreadable)}
		for _, c := range n.children {
			add(c, path+"/"+t.nodes[c].name)
		}
	}
	add(0, "")
	return out
}

// same walks from the index and then in full, and wants one tree from both.
// It returns the stats each took.
func (x *walks) same(when string) (indexed, full int) {
	x.t.Helper()
	got, indexed := x.walk()
	want, full := x.full()
	if g, w := flat(got), flat(want); !maps.Equal(g, w) {
		x.t.Errorf("%s:\nfrom the index %v\nin full        %v", when, g, w)
	}
	return indexed, full
}

func TestAWalkFromItsIndexFindsWhatAFullWalkWould(t *testing.T) {
	mv := func(t *testing.T, from, to string) {
		if err := os.Rename(from, to); err != nil {
			t.Fatal(err)
		}
	}
	rm := func(t *testing.T, path string) {
		if err := os.RemoveAll(path); err != nil {
			t.Fatal(err)
		}
	}
	for name, change := range map[string]func(t *testing.T, root string){
		"nothing": func(*testing.T, string) {},
		"a file created": func(t *testing.T, root string) {
			write(t, filepath.Join(root, "a", "new.bin"), 36<<10)
		},
		"a file deleted": func(t *testing.T, root string) {
			rm(t, filepath.Join(root, "a", "a1.bin"))
		},
		"a file renamed where it is": func(t *testing.T, root string) {
			mv(t, filepath.Join(root, "a", "a1.bin"), filepath.Join(root, "a", "z.bin"))
		},
		"a file moved to another folder": func(t *testing.T, root string) {
			mv(t, filepath.Join(root, "a", "a1.bin"), filepath.Join(root, "b", "a1.bin"))
		},
		"a file replaced by a rename over it": func(t *testing.T, root string) {
			write(t, filepath.Join(root, "b", "b1.tmp"), 60<<10)
			mv(t, filepath.Join(root, "b", "b1.tmp"), filepath.Join(root, "b", "b1.bin"))
		},
		"a folder created": func(t *testing.T, root string) {
			write(t, filepath.Join(root, "b", "new", "n.bin"), 36<<10)
		},
		"a folder deleted": func(t *testing.T, root string) {
			rm(t, filepath.Join(root, "a", "sub"))
		},
		"a folder renamed where it is": func(t *testing.T, root string) {
			mv(t, filepath.Join(root, "a", "sub"), filepath.Join(root, "a", "moved"))
		},
		"a folder moved to another folder": func(t *testing.T, root string) {
			mv(t, filepath.Join(root, "a", "sub"), filepath.Join(root, "b", "sub"))
		},
		"a folder replaced by a new one of the same name": func(t *testing.T, root string) {
			rm(t, filepath.Join(root, "a", "sub"))
			write(t, filepath.Join(root, "a", "sub", "other.bin"), 36<<10)
		},
		"a file created below the depth that gets a node": func(t *testing.T, root string) {
			write(t, filepath.Join(root, "d", "x", "y", "z", "more.bin"), 36<<10)
		},
		"an empty folder filled": func(t *testing.T, root string) {
			write(t, filepath.Join(root, "c", "first.bin"), 36<<10)
		},
	} {
		t.Run(name, func(t *testing.T) {
			root := grove(t)
			x := newWalks(t, root)
			if _, stats := x.walk(); stats != 18 {
				t.Fatalf("the first walk took %d stats, want one for each of the 18 entries", stats)
			}
			change(t, root)

			// The directories that changed are read in full and the rest are
			// not, so it is never the whole tree again.
			dirs, all := count(t, root)
			if indexed, full := x.same("after the change"); full != all || indexed >= full {
				t.Errorf("after the change the walk from the index took %d stats and the full walk %d, of %d entries", indexed, full, all)
			}
			// And the index it wrote describes the tree as it now is: the
			// folders are stat'ed and nothing else.
			if indexed, _ := x.same("the walk after"); indexed != dirs {
				t.Errorf("with nothing changed since, the walk took %d stats, want %d, one per folder", indexed, dirs)
			}
		})
	}
}

// The point of the index: a folder nothing happened in costs a stat per
// directory, however many files it holds.
func TestAnUnchangedTreeIsNotStatedFileByFile(t *testing.T) {
	root := indexedTemp(t)
	const dirs, files = 20, 100
	for d := 0; d < dirs; d++ {
		dir := filepath.Join(root, "d"+string(rune('a'+d)))
		write(t, filepath.Join(dir, "sized.bin"), 8<<10)
		for f := 1; f < files; f++ {
			if err := os.WriteFile(filepath.Join(dir, "f"+string(rune('0'+f/10))+string(rune('0'+f%10))), nil, 0o644); err != nil {
				t.Fatal(err)
			}
		}
	}
	x := newWalks(t, root)
	if _, stats := x.walk(); stats != dirs*(files+1) {
		t.Fatalf("the first walk took %d stats, want %d", stats, dirs*(files+1))
	}
	indexed, full := x.same("unchanged")
	if indexed != dirs || full != dirs*(files+1) {
		t.Errorf("the walk from the index took %d stats and the full walk %d, want %d and %d", indexed, full, dirs, dirs*(files+1))
	}
	if tree, _ := x.walk(); tree.nodes[0].size != dirs*8<<10 {
		t.Errorf("size = %d, want %d", tree.nodes[0].size, dirs*8<<10)
	}
}

func TestAFileStillBeingWrittenIsMeasuredEveryTime(t *testing.T) {
	root := grove(t)
	age(t, root)
	log := filepath.Join(root, "a", "sub", "s1.bin")
	write(t, log, 20<<10) // written just now, unlike the rest
	// A disk image: mostly holes, last written long ago, and a gigabyte long.
	image := filepath.Join(root, "b", "disk.img")
	write(t, image, 4<<10)
	if err := os.Truncate(image, 1<<30); err != nil {
		t.Fatal(err)
	}
	age(t, filepath.Join(root, "b"))

	x := newWalks(t, root)
	x.at(time.Hour)
	x.walk()
	grow(t, log, 64<<10)
	f, err := os.OpenFile(image, os.O_WRONLY, 0)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := f.WriteAt(make([]byte, 128<<10), 512<<20); err != nil {
		t.Fatal(err)
	}
	f.Close()

	dirs, all := count(t, root)
	indexed, full := x.same("after both grew where they lie")
	if indexed != dirs+2 || full != all {
		t.Errorf("the walk from the index took %d stats, want %d: the folders and the two files", indexed, dirs+2)
	}
	tree, _ := x.walk()
	// a/sub/deep is below the depth that gets a node, so its 48 KiB count here.
	if got := flat(tree)["/a/sub"][0]; got != 20<<10+64<<10+4<<10+48<<10 {
		t.Errorf("a/sub holds %d bytes of files, want the log at its new size", got)
	}
	if got := flat(tree)["/b"][0]; got != 28<<10+16<<10+4<<10+128<<10 {
		t.Errorf("b holds %d bytes of files, want the image with what was written into it", got)
	}

	// Shrinking is seen as well as growing.
	if err := os.Truncate(log, 4<<10); err != nil {
		t.Fatal(err)
	}
	x.same("after the log was cut")
}

// Listing forty files to stat by name is no cheaper than reading the
// directory, so it is read.
func TestAFolderOfRecentFilesIsReadInFull(t *testing.T) {
	root := grove(t)
	age(t, root)
	busy := filepath.Join(root, "a", "busy")
	for i := 0; i < hotPerDir+8; i++ {
		write(t, filepath.Join(busy, "f"+string(rune('A'+i))), 4<<10)
	}
	x := newWalks(t, root)
	x.at(time.Hour)
	x.walk()
	grow(t, filepath.Join(busy, "fA"), 64<<10)
	grow(t, filepath.Join(busy, "f"+string(rune('A'+hotPerDir+7))), 64<<10)

	dirs, _ := count(t, root)
	if indexed, _ := x.same("after two of them grew"); indexed != dirs+hotPerDir+8 {
		t.Errorf("the walk from the index took %d stats, want %d: the folders and every file in the busy one", indexed, dirs+hotPerDir+8)
	}
}

// The one thing a walk from the index cannot see: a file nobody had touched
// for days is written to where it lies. It is wrong until the next full walk,
// which is never more than a day off.
func TestAnOldFileGrownInPlaceWaitsForTheFullWalk(t *testing.T) {
	root := grove(t)
	x := newWalks(t, root)
	x.walk()
	grow(t, filepath.Join(root, "b", "b1.bin"), 64<<10)

	got, _ := x.walk()
	want, _ := x.full()
	if short := flat(want)["/b"][1] - flat(got)["/b"][1]; short != 64<<10 {
		t.Fatalf("b came out %d bytes short, want the 64 KiB that were appended to go unseen", short)
	}

	start := x.now()
	x.now = func() time.Time { return start.Add(fullWalkEvery - time.Minute) }
	if got, _ := x.walk(); flat(got)["/b"][1] != flat(want)["/b"][1]-64<<10 {
		t.Error("the index should still be walked from a minute short of a day")
	}
	x.now = func() time.Time { return start.Add(fullWalkEvery + time.Minute) }
	dirs, all := count(t, root)
	if indexed, _ := x.same("a day later"); indexed != all {
		t.Errorf("a day later the walk took %d stats, want all %d", indexed, all)
	}
	if indexed, _ := x.same("the walk after the full one"); indexed != dirs {
		t.Errorf("after the full walk, the next took %d stats, want %d", indexed, dirs)
	}
}

func TestHardLinksAreCountedOnceFromTheIndex(t *testing.T) {
	// Which link is counted depends on which the walk meets first, so the
	// test is run losing each.
	for _, lose := range []string{"a/a1.bin", "b/link.bin"} {
		t.Run("without "+lose, func(t *testing.T) {
			root := grove(t)
			if err := os.Link(filepath.Join(root, "a", "a1.bin"), filepath.Join(root, "b", "link.bin")); err != nil {
				t.Fatal(err)
			}
			x := newWalks(t, root)
			x.walk()

			// Both folders are read every time: nine folders, and the five
			// files in a and b.
			if indexed, _ := x.same("unchanged"); indexed != 9+5 {
				t.Errorf("the walk from the index took %d stats, want 14", indexed)
			}
			tree, _ := x.walk()
			if got := flat(tree)[""][1]; got != 244<<10 {
				t.Errorf("total = %d, want %d: every file once", got, 244<<10)
			}

			// With one link gone the other still holds the bytes, and with
			// no links left the folders are taken from their records again.
			if err := os.Remove(filepath.Join(root, lose)); err != nil {
				t.Fatal(err)
			}
			x.same("with one link left")
			tree, _ = x.walk()
			if got := flat(tree)[""][1]; got != 244<<10 {
				t.Errorf("total = %d with one link left, want %d", got, 244<<10)
			}
			if indexed, _ := x.same("the walk after"); indexed != 9 {
				t.Errorf("with one link left the walk took %d stats, want 9", indexed)
			}
		})
	}
}

// A link made to a file in a folder that does not otherwise change: the
// folder's record counts the file, and so does the folder the new link is in.
func TestALinkToAnOldFileIsNotCountedTwice(t *testing.T) {
	root := grove(t)
	age(t, root)
	// On the real clock, since the link's own ctime is what gives it away,
	// and far enough from the tree's making for its folders to be trusted.
	time.Sleep(racyWindow + 100*time.Millisecond)
	x := newWalks(t, root)
	x.now = time.Now
	x.walk()
	if indexed, _ := x.same("unchanged"); indexed != 9 {
		t.Fatalf("the walk from the index took %d stats, want 9: this test needs b taken from its record", indexed)
	}

	old, link := filepath.Join(root, "b", "b1.bin"), filepath.Join(root, "a", "linked.bin")
	if err := os.Link(old, link); err != nil {
		t.Fatal(err)
	}
	x.same("after the link")
	tree, _ := x.walk()
	if got := flat(tree)[""][1]; got != 244<<10 {
		t.Errorf("total = %d, want %d: the linked file once", got, 244<<10)
	}

	// The same from the other side: the name the file had is removed, and
	// only the link is left to count it.
	if err := os.Remove(old); err != nil {
		t.Fatal(err)
	}
	x.same("with only the link left")
	if err := os.Link(link, old); err != nil {
		t.Fatal(err)
	}
	x.same("with the old name back")
}

// A folder read in the same moment it was changed may be changed again
// without its ctime moving, so its record is not trusted until it has been
// read once more, later.
func TestAFolderReadTooSoonAfterAChangeIsReadAgain(t *testing.T) {
	root := grove(t)
	age(t, root)
	x := newWalks(t, root)
	x.now = time.Now
	x.walk()

	x.at(time.Hour)
	dirs, all := count(t, root)
	if indexed, _ := x.same("an hour on"); indexed != all {
		t.Errorf("the walk took %d stats, want all %d: every folder was made a moment before the first walk", indexed, all)
	}
	if indexed, _ := x.same("the walk after"); indexed != dirs {
		t.Errorf("read again an hour after they changed, the folders should be trusted: %d stats, want %d", indexed, dirs)
	}
}

func TestAFolderThatCannotBeEnteredIsCountedEveryTime(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("needs a non-root user")
	}
	root := grove(t)
	locked := filepath.Join(root, "a", "sub")
	lock := func(mode os.FileMode) {
		if err := os.Chmod(locked, mode); err != nil {
			t.Fatal(err)
		}
	}
	lock(0)
	defer os.Chmod(locked, 0o755)
	x := newWalks(t, root)
	x.walk()

	for _, step := range []struct {
		when       string
		mode       os.FileMode
		unreadable int64
		size       int64
	}{
		{"still locked", 0, 1, 244<<10 - 72<<10},
		{"unlocked", 0o755, 0, 244 << 10},
		{"locked again", 0, 1, 244<<10 - 72<<10},
	} {
		lock(step.mode)
		x.same(step.when)
		tree, _ := x.walk()
		if got := flat(tree)[""]; got[1] != step.size || got[2] != step.unreadable {
			t.Errorf("%s: %d bytes and %d unreadable, want %d and %d", step.when, got[1], got[2], step.size, step.unreadable)
		}
	}
}

func TestExcludedFoldersStayOutOfAWalkFromTheIndex(t *testing.T) {
	root := grove(t)
	x := newWalks(t, root)
	x.excluded = map[string]bool{roots.Key(filepath.Join(root, "b")): true}
	tree, stats := x.walk()
	if _, in := flat(tree)["/b"]; in || stats != 18-2 {
		t.Fatalf("the first walk took %d stats and b's presence is %v, want 16 and b left out", stats, in)
	}

	write(t, filepath.Join(root, "b", "unseen.bin"), 36<<10)
	write(t, filepath.Join(root, "a", "seen.bin"), 36<<10)
	x.same("with b excluded")
	tree, _ = x.walk()
	if _, in := flat(tree)["/b"]; in || flat(tree)[""][1] != 244<<10-44<<10+36<<10 {
		t.Errorf("tree = %v, want b left out", flat(tree))
	}

	// No longer excluded, b is a folder the index has never seen.
	x.excluded = nil
	x.same("with nothing excluded")
	// And a folder it has seen can be excluded after the fact.
	x.excluded = map[string]bool{roots.Key(filepath.Join(root, "a", "sub")): true}
	x.same("with a/sub excluded")
	tree, _ = x.walk()
	if _, in := flat(tree)["/a/sub"]; in {
		t.Errorf("tree = %v, want a/sub left out", flat(tree))
	}
}

func TestAnIndexThatDoesNotFitIsWalkedPast(t *testing.T) {
	for name, change := range map[string]func(b []byte){
		"from another version":    func(b []byte) { le.PutUint32(b[4:], indexVersion+1) },
		"from another filesystem": func(b []byte) { le.PutUint64(b[8:], le.Uint64(b[8:])+1) },
		"damaged":                 func(b []byte) { b[len(b)-1] ^= 1 },
	} {
		t.Run(name, func(t *testing.T) {
			root := grove(t)
			x := newWalks(t, root)
			x.walk()
			if name == "damaged" {
				b, err := os.ReadFile(x.file())
				if err != nil {
					t.Fatal(err)
				}
				change(b)
				os.WriteFile(x.file(), b, 0o600)
			} else {
				reseal(t, x.file(), change)
			}
			// Something the index would get wrong if it were believed.
			grow(t, filepath.Join(root, "b", "b1.bin"), 64<<10)

			if indexed, _ := x.same("with the index " + name); indexed != 18 {
				t.Errorf("the walk took %d stats, want all 18", indexed)
			}
			if indexed, _ := x.same("the walk after"); indexed != 9 {
				t.Errorf("the walk after took %d stats, want 9: the index should have been written again", indexed)
			}
		})
	}
}

func TestRefreshingAFolderLeavesAnIndexBesideTheCache(t *testing.T) {
	root := grove(t)
	db := filepath.Join(t.TempDir(), "cache", "storage.cache")
	s := New(testConfig(root, db), roots.NewResolver([]string{root}, ""), t.Logf)
	defer s.Close()

	if top := list(t, s, 0, ""); top.Size != 244<<10 {
		t.Fatalf("size = %d, want %d", top.Size, 244<<10)
	}
	indexes, _ := filepath.Glob(filepath.Join(db+".idx", "*.idx"))
	if len(indexes) != 4 {
		t.Errorf("index files = %v, want one each for a, b, c and d", indexes)
	}

	write(t, filepath.Join(root, "d", "x", "y", "z", "more.bin"), 36<<10)
	os.RemoveAll(filepath.Join(root, "a", "sub"))
	s.cfg.StorageInterval = time.Nanosecond
	s.List(0, "")
	s.drain(context.Background())
	s.cfg.StorageInterval = time.Hour
	top, _ := s.List(0, "")
	if got := dirSizes(top); got["d"] != 8<<10+36<<10 || got["a"] != 112<<10 || top.Size != 244<<10-72<<10+36<<10 {
		t.Errorf("after the refresh: %v, %d in all", got, top.Size)
	}

	// With the cache in memory there is nowhere to keep an index.
	mem := scanner(t, root, root)
	if mem.newWalker().index != nil {
		t.Error("a scanner with no cache file should walk without an index")
	}
}

func TestAnIndexThatCannotBeWrittenIsSaidOnce(t *testing.T) {
	root := grove(t)
	db := filepath.Join(t.TempDir(), "storage.cache")
	// A file where the index directory would go.
	if err := os.WriteFile(db+".idx", nil, 0o644); err != nil {
		t.Fatal(err)
	}
	said := 0
	s := New(testConfig(root, db), roots.NewResolver([]string{root}, ""), func(format string, args ...any) {
		if strings.HasPrefix(format, "storage index") {
			said++
		}
		t.Logf(format, args...)
	})
	defer s.Close()

	if top := list(t, s, 0, ""); top.Size != 244<<10 {
		t.Errorf("size = %d, want %d: the walks still count", top.Size, 244<<10)
	}
	s.cfg.StorageMinRescan = 0
	s.Rescan(0, "")
	s.drain(context.Background())
	if said != 1 {
		t.Errorf("eight walks failed to write an index and it was logged %d times, want once", said)
	}
	if st := s.Status(); st.Error != nil {
		t.Errorf("status = %+v: an index is not the cache, and the page has nothing to say about it", st)
	}
}

// drainAt walks everything queued, by one walker whose clock says it is this
// far from now, as drain would.
func drainAt(t *testing.T, s *Scanner, ahead time.Duration) {
	t.Helper()
	at := time.Now().Add(ahead)
	w := s.newWalker()
	w.index.now = func() time.Time { return at }
	for {
		j, ok := s.next()
		if !ok {
			return
		}
		s.walkOne(context.Background(), w, j)
	}
}

func TestARescanCatchesAnOldFileGrownInPlace(t *testing.T) {
	root := grove(t)
	age(t, root)
	db := filepath.Join(t.TempDir(), "storage.cache")
	s := New(testConfig(root, db), roots.NewResolver([]string{root}, ""), t.Logf)
	defer s.Close()
	s.List(0, "")
	drainAt(t, s, 72*time.Hour)
	if l, _ := s.List(0, ""); dirSizes(l)["b"] != 44<<10 {
		t.Fatalf("b = %d, want %d", dirSizes(l)["b"], 44<<10)
	}
	grow(t, filepath.Join(root, "b", "b1.bin"), 64<<10)

	// Gone stale, b is walked from its index, which cannot see the write.
	s.cfg.StorageInterval = time.Nanosecond
	s.List(0, "")
	s.cfg.StorageInterval = time.Hour
	drainAt(t, s, 72*time.Hour)
	if l, _ := s.List(0, ""); dirSizes(l)["b"] != 44<<10 {
		t.Fatalf("b = %d from the index, want the %d it was before the write", dirSizes(l)["b"], 44<<10)
	}

	// A rescan reads it all. Asked for while the same folders are queued as
	// stale, it is still a full walk: the queued ones take it on.
	s.cfg.StorageInterval = time.Nanosecond
	s.List(0, "")
	s.cfg.StorageInterval = time.Hour
	s.cfg.StorageMinRescan = 0
	if st, _ := s.Rescan(0, ""); st.Queued != 4 {
		t.Fatalf("status = %+v, want a, b, c and d queued once each", st)
	}
	for _, q := range s.queue {
		if !q.full || q.kind != urgent {
			t.Errorf("%s is queued as %+v, want an urgent full walk", q.label, q)
		}
	}
	drainAt(t, s, 72*time.Hour)
	if l, _ := s.List(0, ""); dirSizes(l)["b"] != 108<<10 || l.Size != 308<<10 {
		t.Errorf("after the rescan b = %d of %d, want %d of %d", dirSizes(l)["b"], l.Size, 108<<10, 308<<10)
	}
}
