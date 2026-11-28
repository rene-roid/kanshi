package storage

import (
	"hash/crc32"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"testing"
	"time"
)

func testStore(t *testing.T) *indexStore {
	t.Helper()
	return newIndexStore(filepath.Join(t.TempDir(), "storage.cache"), func(err error) { t.Errorf("index: %v", err) })
}

func testIndex(key string, at time.Time) *index {
	return &index{
		key:    key,
		dev:    0xfd00,
		fullAt: at,
		passAt: at.Add(-time.Minute),
		dirs: []dirRecord{
			{ino: 2, ctime: 1_700_000_000_123_456_789, bytes: 4096, flags: recHot},
			{ino: 77, ctime: 1_700_000_001_000_000_000, bytes: 0, flags: recLeaf},
			{ino: 1 << 40, ctime: -5, bytes: 9 << 40, flags: recHardLinks | recRacy},
		},
		hot: []hotFile{
			{dir: 2, blocks: 8, name: "access.log"},
			{dir: 2, blocks: 1 << 22, name: "disk.img"},
		},
	}
}

func indexFiles(t *testing.T, s *indexStore) []string {
	t.Helper()
	entries, err := os.ReadDir(s.dir)
	if err != nil && !os.IsNotExist(err) {
		t.Fatal(err)
	}
	var names []string
	for _, e := range entries {
		names = append(names, e.Name())
	}
	return names
}

func TestAnIndexReadsBackAsWritten(t *testing.T) {
	s := testStore(t)
	// Whole nanoseconds, which is what the file keeps.
	want := testIndex("/srv/media", time.Unix(1_700_000_500, 42))
	if err := s.save(want); err != nil {
		t.Fatal(err)
	}
	got := s.load("/srv/media")
	if got == nil || !reflect.DeepEqual(got, want) {
		t.Errorf("read back %+v, want %+v", got, want)
	}
	if ix := s.load("/srv/other"); ix != nil {
		t.Errorf("a folder that was never walked has an index: %+v", ix)
	}
	if files := indexFiles(t, s); len(files) != 1 {
		t.Errorf("files = %v, want the index and no temporary file", files)
	}

	// No cache file, nowhere to keep one.
	if newIndexStore("", nil) != nil {
		t.Error("an in-memory cache should have no index store")
	}
}

// reseal recomputes the checksum, so a test can change one field and have the
// file fail on that field alone.
func reseal(t *testing.T, path string, change func(b []byte)) {
	t.Helper()
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	b = b[:len(b)-4]
	change(b)
	b = le.AppendUint32(b, crc32.Checksum(b, indexSums))
	if err := os.WriteFile(path, b, 0o600); err != nil {
		t.Fatal(err)
	}
}

func TestAnIndexThatCannotBeTrustedIsNotLoaded(t *testing.T) {
	const key = "/srv/media"
	for name, damage := range map[string]func(t *testing.T, path string){
		"another version": func(t *testing.T, path string) {
			reseal(t, path, func(b []byte) { le.PutUint32(b[4:], indexVersion+1) })
		},
		"cut short": func(t *testing.T, path string) {
			b, _ := os.ReadFile(path)
			os.WriteFile(path, b[:len(b)-30], 0o600)
		},
		"a flipped bit": func(t *testing.T, path string) {
			b, _ := os.ReadFile(path)
			b[indexHeaderLen+len(key)+16] ^= 0x10 // the first record's bytes
			os.WriteFile(path, b, 0o600)
		},
		"records out of order": func(t *testing.T, path string) {
			reseal(t, path, func(b []byte) { le.PutUint64(b[indexHeaderLen+len(key):], 500) })
		},
		"a count past the end of the file": func(t *testing.T, path string) {
			reseal(t, path, func(b []byte) { le.PutUint32(b[32:], 1<<31) })
		},
		"another folder's file": func(t *testing.T, path string) {
			reseal(t, path, func(b []byte) { copy(b[indexHeaderLen:], "/srv/music") })
		},
		"not an index": func(t *testing.T, path string) {
			os.WriteFile(path, []byte("not an index"), 0o600)
		},
		"empty": func(t *testing.T, path string) {
			os.WriteFile(path, nil, 0o600)
		},
	} {
		t.Run(name, func(t *testing.T) {
			s := testStore(t)
			if err := s.save(testIndex(key, time.Now())); err != nil {
				t.Fatal(err)
			}
			if s.load(key) == nil {
				t.Fatal("the index did not load before it was damaged")
			}
			damage(t, s.file(key))
			if ix := s.load(key); ix != nil {
				t.Errorf("loaded %+v", ix)
			}
		})
	}
}

func TestWritingAnIndexRemovesTheOnesInsideIt(t *testing.T) {
	s := testStore(t)
	now := time.Now()
	keys := []string{"/srv", "/srv/media", "/srv/media/films", "/srv/media/films/old", "/srv/media.bak", "/srv/mediafiles", "/srv/music"}
	for _, key := range keys { // outermost first, so none removes another
		if err := s.save(testIndex(key, now)); err != nil {
			t.Fatal(err)
		}
	}
	// A new store, as the next batch of walks has: what is there is read
	// from the files.
	s = newIndexStore(s.dir[:len(s.dir)-len(".idx")], s.warn)
	if err := s.save(testIndex("/srv/media", now)); err != nil {
		t.Fatal(err)
	}
	for _, key := range keys {
		gone := key == "/srv/media/films" || key == "/srv/media/films/old"
		if ix := s.load(key); (ix == nil) != gone {
			t.Errorf("%s: loaded = %v, want gone = %v", key, ix != nil, gone)
		}
	}
	// One written later in the same batch is found too.
	if err := s.save(testIndex("/srv/media/shows", now)); err != nil {
		t.Fatal(err)
	}
	if err := s.save(testIndex("/srv/media", now)); err != nil {
		t.Fatal(err)
	}
	if s.load("/srv/media/shows") != nil || s.load("/srv/media") == nil || s.load("/srv") == nil {
		t.Error("writing /srv/media again should remove /srv/media/shows and nothing else")
	}
}

// An index older than a full walk's interval is never walked from, so the
// file is only taking up room, as is whatever a crash left half-written.
func TestWritingAnIndexClearsOutWhatNoWalkWillUse(t *testing.T) {
	s := testStore(t)
	now := time.Now()
	for key, at := range map[string]time.Time{
		"/srv/fresh":   now.Add(-time.Hour),
		"/srv/expired": now.Add(-fullWalkEvery - time.Hour),
		"/srv/future":  now.Add(time.Hour),
	} {
		if err := s.save(testIndex(key, at)); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(s.dir, "tmp-123"), []byte("half an index"), 0o600); err != nil {
		t.Fatal(err)
	}

	s = newIndexStore(s.dir[:len(s.dir)-len(".idx")], s.warn)
	if err := s.save(testIndex("/srv/new", now)); err != nil {
		t.Fatal(err)
	}
	want := []string{filepath.Base(s.file("/srv/fresh")), filepath.Base(s.file("/srv/new"))}
	slices.Sort(want)
	if got := indexFiles(t, s); !slices.Equal(got, want) {
		t.Errorf("files = %v, want %v", got, want)
	}
}

func TestAnIndexIsOnlyWalkedFromForADay(t *testing.T) {
	at := time.Unix(1_700_000_000, 0)
	ix := &index{fullAt: at}
	for age, want := range map[time.Duration]bool{
		0: true, time.Hour: true, fullWalkEvery: true,
		fullWalkEvery + time.Second: false, -time.Second: false,
	} {
		if got := ix.usable(at.Add(age)); got != want {
			t.Errorf("%v after its full walk: usable = %v, want %v", age, got, want)
		}
	}
}
