package storage

import (
	"bufio"
	"encoding/binary"
	"errors"
	"hash/crc32"
	"hash/fnv"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"
)

// Bumped whenever the file changes shape. Like the cache, an index from
// another version is dropped and rebuilt rather than migrated.
const indexVersion = 1

// An index older than this is not used: the folder is walked in full and the
// index written afresh. A file that grows without its directory changing is
// only noticed by a full walk, so this is how long such a size can be wrong.
const fullWalkEvery = 24 * time.Hour

// dirRecord is what one walk learnt about one directory: enough to tell, next
// time, that nothing was added to it, removed from it or renamed in it, and
// what its files then add up to. Directories are told apart by inode, so a
// record follows a directory that is renamed or moved, and names are not kept.
type dirRecord struct {
	ino   uint64
	ctime int64 // nanoseconds
	bytes int64 // files directly inside, each hard-linked file counted once per walk
	flags uint8
}

const (
	// Reasons a record's bytes cannot be taken as they are, so the directory
	// is read in full whatever its ctime says.
	recHardLinks  = 1 << iota // a file in it has other links, and which link is counted depends on the rest of the walk
	recRacy                   // read too soon after it last changed for its ctime to show another change
	recUnreadable             // could not be opened
	recBusy                   // more recently written files than are worth listing one by one
	// What an unchanged directory still needs.
	recLeaf // no subdirectories, so nothing in it has to be looked at
	recHot  // some of its files are in the hot list, and are stat'ed again
	// Only in memory: reached by the walk in progress.
	recSeen = 1 << 7

	recReread = recHardLinks | recRacy | recUnreadable | recBusy
)

// hotFile is a file that may well grow without its directory changing: one
// written shortly before the walk, or a very large one. Its size is checked
// again every time rather than trusted.
type hotFile struct {
	dir    uint64 // its directory's inode
	blocks int64  // st_blocks when it was last looked at
	name   string
}

// index is every directory under one walked folder, sorted by inode, and
// their hot files, sorted by directory.
type index struct {
	key    string    // the folder that was walked, as a cache key
	dev    uint64    // the filesystem it was on
	fullAt time.Time // when the last full walk finished
	passAt time.Time // when the walk that wrote this started
	dirs   []dirRecord
	hot    []hotFile
}

// usable reports whether the index is recent enough to walk from. One dated
// ahead of the clock is not: nothing says how old it really is.
func (ix *index) usable(now time.Time) bool {
	age := now.Sub(ix.fullAt)
	return age >= 0 && age <= fullWalkEvery
}

// The file is little-endian: a fixed header, the key, the records, the hot
// files, and a CRC-32C of all of it.
//
//	header  "KIDX", version u32, dev u64, fullAt i64, passAt i64, dirs u32, hot u32, key length u16
//	record  ino u64, ctime i64, bytes i64, flags u8
//	hot     dir u64, blocks i64, name length u16, name
const (
	indexMagic     = "KIDX"
	indexHeaderLen = 4 + 4 + 8 + 8 + 8 + 4 + 4 + 2
	indexRecordLen = 8 + 8 + 8 + 1
	indexHotLen    = 8 + 8 + 2
)

var (
	errIndex  = errors.New("not a usable index")
	le        = binary.LittleEndian
	indexSums = crc32.MakeTable(crc32.Castagnoli)
)

// readIndexHeader fills in everything but the records and hot files, and
// returns how many of each follow.
func readIndexHeader(r io.Reader) (ix *index, dirs, hot int, err error) {
	var h [indexHeaderLen]byte
	if _, err := io.ReadFull(r, h[:]); err != nil {
		return nil, 0, 0, err
	}
	if string(h[:4]) != indexMagic || le.Uint32(h[4:]) != indexVersion {
		return nil, 0, 0, errIndex
	}
	key := make([]byte, le.Uint16(h[40:]))
	if _, err := io.ReadFull(r, key); err != nil {
		return nil, 0, 0, err
	}
	ix = &index{
		key:    string(key),
		dev:    le.Uint64(h[8:]),
		fullAt: time.Unix(0, int64(le.Uint64(h[16:]))),
		passAt: time.Unix(0, int64(le.Uint64(h[24:]))),
	}
	return ix, int(le.Uint32(h[32:])), int(le.Uint32(h[36:])), nil
}

func readIndex(f *os.File) (*index, error) {
	info, err := f.Stat()
	if err != nil {
		return nil, err
	}
	body := info.Size() - 4
	sum := crc32.New(indexSums)
	r := bufio.NewReaderSize(io.TeeReader(io.LimitReader(f, body), sum), 64<<10)
	ix, dirs, hot, err := readIndexHeader(r)
	if err != nil {
		return nil, err
	}
	// Checked against the file's size before anything is allocated, so a
	// damaged count cannot ask for gigabytes.
	if int64(indexHeaderLen+len(ix.key))+int64(dirs)*indexRecordLen+int64(hot)*indexHotLen > body {
		return nil, errIndex
	}

	// Room for the directories a walk will add, so that a tree which grew a
	// little does not need a second copy of the whole index to hold them.
	var b [indexRecordLen]byte
	ix.dirs = make([]dirRecord, dirs, dirs+dirs/16+64)
	for i := range ix.dirs {
		if _, err := io.ReadFull(r, b[:]); err != nil {
			return nil, err
		}
		d := &ix.dirs[i]
		d.ino, d.ctime, d.bytes = le.Uint64(b[0:]), int64(le.Uint64(b[8:])), int64(le.Uint64(b[16:]))
		d.flags = b[24] &^ recSeen
		if i > 0 && d.ino <= ix.dirs[i-1].ino {
			return nil, errIndex // looked up by binary search, so the order is part of the format
		}
	}
	ix.hot = make([]hotFile, hot)
	for i := range ix.hot {
		if _, err := io.ReadFull(r, b[:indexHotLen]); err != nil {
			return nil, err
		}
		name := make([]byte, le.Uint16(b[16:]))
		if _, err := io.ReadFull(r, name); err != nil {
			return nil, err
		}
		ix.hot[i] = hotFile{dir: le.Uint64(b[0:]), blocks: int64(le.Uint64(b[8:])), name: string(name)}
		if i > 0 && ix.hot[i].dir < ix.hot[i-1].dir {
			return nil, errIndex
		}
	}
	if _, err := r.ReadByte(); err != io.EOF {
		return nil, errIndex
	}
	if _, err := f.ReadAt(b[:4], body); err != nil || le.Uint32(b[:4]) != sum.Sum32() {
		return nil, errIndex
	}
	return ix, nil
}

func writeIndex(f *os.File, ix *index) error {
	sum := crc32.New(indexSums)
	w := bufio.NewWriterSize(io.MultiWriter(f, sum), 64<<10)

	var h [indexHeaderLen]byte
	copy(h[:], indexMagic)
	le.PutUint32(h[4:], indexVersion)
	le.PutUint64(h[8:], ix.dev)
	le.PutUint64(h[16:], uint64(ix.fullAt.UnixNano()))
	le.PutUint64(h[24:], uint64(ix.passAt.UnixNano()))
	le.PutUint32(h[32:], uint32(len(ix.dirs)))
	le.PutUint32(h[36:], uint32(len(ix.hot)))
	le.PutUint16(h[40:], uint16(len(ix.key)))
	w.Write(h[:])
	w.WriteString(ix.key)

	var b [indexRecordLen]byte
	for i := range ix.dirs {
		d := &ix.dirs[i]
		le.PutUint64(b[0:], d.ino)
		le.PutUint64(b[8:], uint64(d.ctime))
		le.PutUint64(b[16:], uint64(d.bytes))
		b[24] = d.flags &^ recSeen
		w.Write(b[:])
	}
	for i := range ix.hot {
		h := &ix.hot[i]
		le.PutUint64(b[0:], h.dir)
		le.PutUint64(b[8:], uint64(h.blocks))
		le.PutUint16(b[16:], uint16(len(h.name)))
		w.Write(b[:indexHotLen])
		w.WriteString(h.name)
	}
	// bufio remembers the first write that failed and reports it here.
	if err := w.Flush(); err != nil {
		return err
	}
	le.PutUint32(b[:4], sum.Sum32())
	_, err := f.Write(b[:4])
	return err
}

// indexStore is the directory the index files live in, one per walked folder,
// next to the cache file. Nothing in it is kept in memory between walks: an
// index is read when its folder's walk starts and written when it ends.
type indexStore struct {
	dir string

	// The folders that have an index file, sorted, once list has run. Only a
	// write needs them, to find the files it makes redundant.
	keys   []string
	listed bool

	warn func(error) // told when an index cannot be written
	now  func() time.Time
}

// newIndexStore keeps indexes beside the cache at cachePath. With no cache
// file there is nowhere to keep them, so there is no store and every walk is
// done in full.
func newIndexStore(cachePath string, warn func(error)) *indexStore {
	if cachePath == "" {
		return nil
	}
	return &indexStore{dir: cachePath + ".idx", warn: warn, now: time.Now}
}

// file names an index after a hash of its folder: a path can hold anything,
// and can be longer than a file name may be.
func (s *indexStore) file(key string) string {
	h := fnv.New64a()
	h.Write([]byte(key))
	return filepath.Join(s.dir, strconv.FormatUint(h.Sum64(), 16)+".idx")
}

// load returns the index for key, or nil when there is none that can be read:
// missing, cut short, damaged, or from another version.
func (s *indexStore) load(key string) *index {
	f, err := os.Open(s.file(key))
	if err != nil {
		return nil
	}
	defer f.Close()
	ix, err := readIndex(f)
	if err != nil || ix.key != key {
		return nil
	}
	return ix
}

// save writes ix to a temporary file that then replaces the old one, so a
// crash mid-write leaves the previous index rather than half of this one.
//
// A walk of a folder covers every folder inside it, so their index files are
// removed: the same directories would otherwise be recorded once per level
// somebody happened to open.
func (s *indexStore) save(ix *index) error {
	if len(ix.key) > 0xFFFF {
		return errIndex
	}
	if err := os.MkdirAll(s.dir, 0o755); err != nil {
		return err
	}
	s.list()
	tmp, err := os.CreateTemp(s.dir, "tmp-*")
	if err != nil {
		return err
	}
	err = writeIndex(tmp, ix)
	if cerr := tmp.Close(); err == nil {
		err = cerr
	}
	if err == nil {
		err = os.Rename(tmp.Name(), s.file(ix.key))
	}
	if err != nil {
		os.Remove(tmp.Name())
		return err
	}

	inside := ix.key
	if !strings.HasSuffix(inside, "/") {
		inside += "/"
	}
	// Sorted, every key that starts with a prefix sits in one run.
	from, _ := slices.BinarySearch(s.keys, inside)
	to := from
	for ; to < len(s.keys) && strings.HasPrefix(s.keys[to], inside); to++ {
		os.Remove(s.file(s.keys[to]))
	}
	s.keys = slices.Delete(s.keys, from, to)
	if i, found := slices.BinarySearch(s.keys, ix.key); !found {
		s.keys = slices.Insert(s.keys, i, ix.key)
	}
	return nil
}

// list reads which folders have an index, once per store, and clears out what
// no walk will use again: an index too old or too damaged to walk from, and a
// temporary file a crash left behind. It runs before a write creates its own
// temporary file, and only the walk thread writes.
func (s *indexStore) list() {
	if s.listed {
		return
	}
	s.listed = true
	entries, err := os.ReadDir(s.dir)
	if err != nil {
		return
	}
	now := s.now()
	for _, e := range entries {
		path := filepath.Join(s.dir, e.Name())
		if key, ok := indexKey(path, now); ok && path == s.file(key) {
			s.keys = append(s.keys, key)
		} else {
			os.Remove(path)
		}
	}
	slices.Sort(s.keys)
}

// indexKey reads only the head of an index file, which is enough to say
// whose it is and whether it is still of use.
func indexKey(path string, now time.Time) (string, bool) {
	f, err := os.Open(path)
	if err != nil {
		return "", false
	}
	defer f.Close()
	ix, _, _, err := readIndexHeader(f)
	if err != nil || !ix.usable(now) {
		return "", false
	}
	return ix.key, true
}
