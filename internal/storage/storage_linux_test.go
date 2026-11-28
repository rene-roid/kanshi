package storage

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"syscall"
	"testing"
	"time"
)

// Opening a folder used to stat everything in every folder above it, to find
// one name in each.
func TestPathsAreResolvedWithoutStatingSiblings(t *testing.T) {
	root := fixture(t)
	for i := 0; i < 50; i++ {
		write(t, filepath.Join(root, "a", fmt.Sprintf("f%02d", i)), 0)
		write(t, filepath.Join(root, "a", "b", fmt.Sprintf("f%02d", i)), 0)
	}
	s := scanner(t, root, root)

	rd := newDirReader()
	o, ok := s.open(rd, 0, "a/b/c", nil)
	if !ok || o.partial || !slices.Equal(o.resolved, []string{"a", "b", "c"}) || !slices.Equal(o.subdirs, []string{"d"}) {
		t.Fatalf("opened = %+v", o)
	}
	// One each to check a, b and c, and one for d, the only thing in c.
	if rd.stats != 4 {
		t.Errorf("opening a/b/c took %d stats, want 4", rd.stats)
	}

	if err := os.Symlink(filepath.Join(root, "a"), filepath.Join(root, "link")); err != nil {
		t.Fatal(err)
	}
	dev, err := rootDevice(root)
	if err != nil {
		t.Fatal(err)
	}
	for seg, want := range map[string]bool{
		"a": true, "nested": true,
		"big.bin": false, "link": false, "nope": false, ".": false, "..": false, "": false, "a\x00": false,
	} {
		name, on, ok := rd.lookup(cstring(root), seg)
		if ok != want || (ok && (name != seg || on != dev)) {
			t.Errorf("lookup(%q) = %q on %d, %v; want %v on %d", seg, name, on, ok, want, dev)
		}
	}
}

func TestABackgroundWalkGetsTheIdleDiskClassAndAFiftiethOfACore(t *testing.T) {
	s := scanner(t, t.TempDir())
	s.cfg.StorageCPU = 10
	type pacing struct {
		share  float64
		ioprio uintptr
	}
	got := make(chan [2]pacing)
	go func() {
		runtime.LockOSThread() // ioprio is per thread; this one is let go with the goroutine
		w := s.newWalker()
		var out [2]pacing
		for i, kind := range []jobKind{background, stale} {
			s.pace(w, kind)
			prio, _, _ := syscall.RawSyscall(syscall.SYS_IOPRIO_GET, ioprioWhoProcess, 0, 0)
			out[i] = pacing{w.pace.share, prio}
		}
		got <- out
	}()
	out := <-got
	if want := (pacing{0.02, ioprioClassIdle << ioprioClassShift}); out[0] != want {
		t.Errorf("a background walk runs at %+v, want %+v", out[0], want)
	}
	if want := (pacing{0.1, ioprioClassBE<<ioprioClassShift | 7}); out[1] != want {
		t.Errorf("a stale walk runs at %+v, want %+v", out[1], want)
	}
}

func TestBackgroundWalksWaitForABusyDisk(t *testing.T) {
	file := filepath.Join(t.TempDir(), "io")
	old := pressureFile
	pressureFile = file
	defer func() { pressureFile = old }()
	pressure := func(full string) {
		t.Helper()
		text := "some avg10=40.00 avg60=30.00 avg300=20.00 total=123\nfull avg10=" + full + " avg60=0.00 avg300=0.00 total=45\n"
		if err := os.WriteFile(file, []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	s := scanner(t, t.TempDir())
	j := func(p string) job { return job{path: p, key: p, label: p} }

	pressure("5.01")
	s.enqueue([]job{j("/bg")}, background)
	s.enqueue([]job{j("/u")}, urgent)
	if got, ok := s.next(); !ok || got.key != "/u" {
		t.Fatalf("next = %+v, %v; want /u, which nobody makes wait", got, ok)
	}
	s.current = nil
	if got, ok := s.next(); ok || s.Status().Queued != 1 {
		t.Fatalf("next = %+v with full avg10 at 5.01; want /bg left queued", got)
	}
	pressure("5.00")
	if got, ok := s.next(); !ok || got.key != "/bg" {
		t.Errorf("next = %+v, %v at 5.00; want /bg", got, ok)
	}
	s.current = nil
	// No pressure file, no gate.
	pressureFile = filepath.Join(t.TempDir(), "missing")
	s.enqueue([]job{j("/bg2")}, background)
	if got, ok := s.next(); !ok || got.key != "/bg2" {
		t.Errorf("next = %+v, %v without a pressure file; want /bg2", got, ok)
	}
}

// A refresh that finds the disk busy queues nothing, and one held back on its
// way to the walk is started by the next minute's look.
func TestARefreshWaitsForTheDiskToQuietDown(t *testing.T) {
	file := filepath.Join(t.TempDir(), "io")
	old := pressureFile
	pressureFile = file
	defer func() { pressureFile = old }()
	pressure := func(full string) {
		t.Helper()
		if err := os.WriteFile(file, []byte("some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10="+full+" avg60=0.00 avg300=0.00 total=0\n"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	_, s := refreshTree(t)
	backdate(s, 46*time.Minute)
	<-s.wake // what the listings left

	pressure("12.50")
	s.refresh(time.Now())
	if st := s.Status(); st.Queued != 0 || len(s.wake) != 0 {
		t.Fatalf("status = %+v with the disk busy, want nothing queued or woken", st)
	}
	pressure("0.40")
	s.refresh(time.Now())
	pressure("12.50")
	s.drain(context.Background())
	if st := s.Status(); st.Queued != 2 || st.UpdatedAt == nil {
		t.Fatalf("status = %+v, want both refreshes still queued behind the busy disk", st)
	}
	before := *s.Status().UpdatedAt

	pressure("0.40")
	<-s.wake
	s.refresh(time.Now())
	if len(s.wake) != 1 {
		t.Fatal("the next look did not wake the walk for what was already queued")
	}
	s.drain(context.Background())
	if st := s.Status(); st.Queued != 0 || *st.UpdatedAt == before {
		t.Errorf("status = %+v, want both walked", st)
	}
}
