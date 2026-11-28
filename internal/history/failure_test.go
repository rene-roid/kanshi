package history

import (
	"fmt"
	"math/rand"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// bulkyFrame is about the size of a real one and compresses about as badly,
// so a few dozen fill a tiny filesystem.
func bulkyFrame(r *rand.Rand) []byte {
	var b strings.Builder
	b.WriteString(`{"docker":{"containers":[`)
	for i := range 31 {
		if i > 0 {
			b.WriteByte(',')
		}
		fmt.Fprintf(&b, `{"id":"%012x","cpu":%.2f,"mem_used":%d,"net":{"rx":%d,"tx":%d}}`,
			r.Int63(), r.Float64()*30, r.Int63n(1<<30), r.Int63(), r.Int63())
	}
	b.WriteString(`]}}`)
	return []byte(b.String())
}

// A gzip writer keeps its first error for good. One full disk must cost the
// records written while it was full, not every record until the next hour.
//
// It needs a tiny filesystem of its own, named by $SMALLFS, e.g.
// docker run --tmpfs /small:size=160k -e SMALLFS=/small/h ...
func TestHistoryRecoversFromAFullDisk(t *testing.T) {
	dir := os.Getenv("SMALLFS")
	if dir == "" {
		t.Skip("needs a tiny filesystem in $SMALLFS")
	}
	s := open(t, dir, 7*24*time.Hour)
	r := rand.New(rand.NewSource(1))
	filler := filepath.Join(filepath.Dir(dir), "filler")
	if err := os.WriteFile(filler, make([]byte, 120<<10), 0o644); err != nil {
		t.Fatal(err)
	}
	defer os.Remove(filler)

	// All inside one clock hour, so nothing rotates on its own.
	base := time.Now().Add(-2 * time.Hour).Truncate(time.Hour).Add(time.Minute)
	var full, ok, failedAfter int
	for i := range 60 {
		if i == 30 {
			os.Remove(filler)
		}
		if err := s.Add(base.Add(time.Duration(i)*30*time.Second), 1, 1, bulkyFrame(r)); err != nil {
			full++
			if i >= 30 {
				failedAfter++
			}
		} else {
			ok++
		}
	}
	if full == 0 {
		t.Fatal("the filesystem never filled up; the test proves nothing")
	}
	if failedAfter != 0 {
		t.Errorf("%d of 30 records failed after space was freed, want 0", failedAfter)
	}
	s.Close()

	again := open(t, dir, 7*24*time.Hour)
	defer again.Close()
	if n := len(again.points); n != ok {
		t.Errorf("reopened with %d records, want the %d that were written", n, ok)
	}
	if _, frame, found := again.At(base.Add(59*30*time.Second).Unix(), 0); !found || len(frame) == 0 {
		t.Error("the last record, written after the disk was full, cannot be read back")
	}
}

// The same failure without a tiny filesystem: the open segment's file is
// swapped for /dev/full, which fails every write with ENOSPC.
func TestHistoryStartsAFreshFileAfterAWriteError(t *testing.T) {
	devFull, err := os.OpenFile("/dev/full", os.O_WRONLY, 0)
	if err != nil {
		t.Skip("no /dev/full here")
	}
	dir := t.TempDir()
	base := time.Now().Add(-2 * time.Hour).Truncate(time.Hour).Add(time.Minute)
	s := open(t, dir, 24*time.Hour)
	if err := s.Add(base, 1, 1, frame(0)); err != nil {
		t.Fatal(err)
	}
	s.mu.Lock()
	s.f.Close()
	s.f = devFull
	s.gz.Reset(devFull)
	s.mu.Unlock()

	if err := s.Add(base.Add(30*time.Second), 2, 2, frame(1)); err == nil {
		t.Fatal("a write to /dev/full succeeded")
	}
	for i := 2; i < 5; i++ {
		if err := s.Add(base.Add(time.Duration(i)*30*time.Second), 3, 3, frame(i)); err != nil {
			t.Fatalf("record %d after the failed one: %v", i, err)
		}
	}
	s.Close()

	files, _ := filepath.Glob(filepath.Join(dir, "*"+ext))
	if len(files) != 2 {
		t.Errorf("segments = %v, want the first and a fresh one", files)
	}
	again := open(t, dir, 24*time.Hour)
	defer again.Close()
	var got []int64
	for _, p := range again.points {
		got = append(got, p.T-base.Unix())
	}
	if fmt.Sprint(got) != "[0 60 90 120]" {
		t.Errorf("records read back at %v s, want [0 60 90 120]", got)
	}
	if _, raw, ok := again.At(base.Add(2*time.Minute).Unix(), 0); !ok || frameN(t, raw) != 4 {
		t.Errorf("last record's frame = %s, want n=4", raw)
	}
}
