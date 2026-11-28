package storage

import (
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"testing"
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
