package storage

import (
	"cmp"
	"errors"
	"slices"
	"syscall"
	"time"

	"github.com/rene-roid/kanshi/internal/roots"
)

// A walk stats every file to read its size, and that stat is most of what the
// walk costs. A second walk of the same folder can leave most of them out.
//
// A directory's ctime moves whenever an entry is added to it, removed from it
// or renamed in it, and cannot be set from user space the way mtime can. So a
// directory with the inode and ctime it had last time holds the same files,
// and what they added up to is taken from its record: only its subfolders are
// stat'ed, to see whether they changed in turn. A directory that did change,
// or was never seen, is read in full exactly as before.
//
// What a directory's ctime does not show is a file inside it being written
// to. Three things cover that: files that were written recently or are very
// large are stat'ed again every time, a directory with too many of those is
// simply read in full, and once fullWalkEvery has passed the whole folder is.

// keepsDirCtime reports whether the filesystem at path is one whose directory
// ctime can be relied on that way. FAT and exFAT may not keep it, a network
// or FUSE mount answers for a server nobody here can vouch for, and overlayfs
// can give a directory a new inode, so those are always walked in full.
func keepsDirCtime(path string) bool {
	var fs syscall.Statfs_t
	if syscall.Statfs(path, &fs) != nil {
		return false
	}
	switch uint32(fs.Type) {
	case 0xEF53, // ext2, ext3, ext4
		0x58465342, // xfs
		0x9123683E, // btrfs
		0x01021994, // tmpfs
		0xF2F52010: // f2fs
		return true
	}
	return false
}

const (
	// ext4 with small inodes keeps whole seconds, so a change made in the
	// second a directory was read in can leave its ctime as it was. A record
	// made that soon after its directory changed is not trusted next time.
	racyWindow = 2 * time.Second

	// Files written this recently, or this large, are the ones likely to be
	// written again: logs, databases, disk images, downloads.
	hotAge  = 48 * time.Hour
	hotSize = 1 << 30
	// Past this many in one directory, reading it in full costs about the
	// same and needs no list. The total keeps a freshly copied tree, where
	// every file is recent, from turning the index into a list of its files.
	hotPerDir = 32
	hotLimit  = 1 << 16
)

// stamp is what the next walk compares to see a directory has not changed.
type stamp struct {
	ino   uint64
	ctime int64
}

// pass is one walk reading through the index the last one left, and building
// the one it will leave. It lasts as long as the walk.
type pass struct {
	store *indexStore
	rd    *dirReader
	root  stamp // of the folder being walked
	key   string
	dev   uint64

	started time.Time
	// Ctimes after these are too close to the walk to trust a record by, and
	// mtimes after hotAfter mark a file as recently written.
	racyAfter, hotAfter int64

	// The last walk's records, when they can be walked from. They are
	// updated where they lie as their directories are reached, so a walk that
	// finds nothing changed holds one copy of the index and writes nothing.
	reusing bool
	fullAt  time.Time
	old     []dirRecord
	oldHot  []hotFile
	reached int // how many of old the walk has come to

	added   []dirRecord // directories old does not have
	hot     []hotFile
	changed bool // the index on disk no longer says what this pass found

	// A hard-linked file is counted where the walk first meets it. A record
	// made while a file had one link counts it too, and nothing in that
	// directory changes when a second link is made elsewhere. So for each
	// file that gained its links since the last walk, links counts how many
	// the pass has yet to come across in a directory it reads in full. One
	// left over may sit in a directory taken from its record.
	links       map[uint64]int32
	linkedAfter int64

	// The directory being read in full.
	visit   func(*dirEntry)
	observe func(*dirEntry) // entry, made once so that reading a directory allocates nothing
	ino     uint64
	flags   uint8
	mark    int // where its files start in hot
}

// begin opens the index for a walk of root, or returns nil when the walk is
// to go without one: nowhere to keep it, or a filesystem it cannot rely on.
// With full, and when the last walk's index is missing, unreadable, from
// another filesystem or older than fullWalkEvery, nothing is taken from it
// and every directory is read.
func (w *walker) begin(root string, full bool) *pass {
	var st syscall.Stat_t
	if w.index == nil || !keepsDirCtime(root) || syscall.Stat(root, &st) != nil {
		return nil
	}
	now := w.index.now()
	p := &pass{
		store:     w.index,
		rd:        w.rd,
		root:      stamp{ino: uint64(st.Ino), ctime: st.Ctim.Nano()},
		key:       roots.Key(root),
		dev:       uint64(st.Dev),
		started:   now,
		racyAfter: now.Add(-racyWindow).UnixNano(),
		hotAfter:  now.Add(-hotAge).UnixNano(),
	}
	p.observe = p.entry
	if full {
		return p
	}
	if ix := w.index.load(p.key); ix != nil && ix.dev == p.dev && ix.usable(now) {
		p.reusing, p.fullAt, p.old, p.oldHot = true, ix.fullAt, ix.dirs, ix.hot
		p.linkedAfter = ix.passAt.Add(-racyWindow).UnixNano()
	}
	return p
}

// errChanged says a directory is not what its record describes after all.
var errChanged = errors.New("directory changed")

// read stands in for dirReader.read. files, which the caller has zeroed, is
// where visit adds up the directory's files: an unchanged directory is not
// shown its files at all, and files is given what they came to last time.
func (p *pass) read(path []byte, q queued, visit func(*dirEntry), files *int64) (int, error) {
	p.visit = visit
	rec := findDir(p.old, q.stamp.ino)
	if rec != nil && rec.ctime == q.stamp.ctime && rec.flags&(recReread|recSeen) == 0 {
		if seen, err := p.reuse(path, rec, files); err != errChanged {
			return seen, err
		}
	}

	p.ino, p.flags, p.mark = q.stamp.ino, recLeaf, len(p.hot)
	seen, err := p.rd.read(path, q.dedupe, p.observe)
	now := dirRecord{ino: q.stamp.ino, ctime: q.stamp.ctime, bytes: *files, flags: p.flags}
	// Reached a second time, the same filesystem is mounted at two places in
	// the walk, and what its hard links count for depends on which comes
	// first.
	again := rec != nil && rec.flags&recSeen != 0
	switch {
	case err != nil:
		now.bytes, now.flags = 0, recUnreadable
	case again || q.stamp.ctime > p.racyAfter:
		now.flags |= recRacy
	}
	if now.flags&recReread != 0 {
		p.hot = p.hot[:p.mark]
	} else if len(p.hot) > p.mark {
		now.flags |= recHot
	}
	p.changed = true
	switch {
	case rec == nil:
		p.added = append(p.added, now)
	case again:
		rec.flags |= recRacy
	default:
		*rec = now
		rec.flags |= recSeen
		p.reached++
	}
	return seen, err
}

// reuse sizes a directory from its record. A directory with no subfolders
// and no hot files is not even opened. Otherwise its hot files are stat'ed by
// name and the record corrected by what they grew or shrank, and its
// subfolders, and only those, are shown to visit.
func (p *pass) reuse(path []byte, rec *dirRecord, files *int64) (int, error) {
	seen, bytes, hot := 1, rec.bytes, false
	if rec.flags&recHot != 0 || rec.flags&recLeaf == 0 {
		fd, err := openDir(path)
		if err != nil {
			return 0, errChanged // reading it in full fails the same way, and counts it
		}
		defer syscall.Close(fd)
		mark := len(p.hot)
		if rec.flags&recHot != 0 {
			for _, h := range hotIn(p.oldHot, rec.ino) {
				st, err := p.rd.statName(fd, path, h.name)
				// A second link made since is counted wherever the walk
				// meets the file first, which only a full read works out.
				if err != nil || st.Mode&syscall.S_IFMT != syscall.S_IFREG || st.Nlink != 1 {
					p.hot = p.hot[:mark]
					return 0, errChanged
				}
				seen++
				blocks := int64(st.Blocks)
				bytes += (blocks - h.blocks) * 512
				if p.isHot(st) {
					p.hot = append(p.hot, hotFile{dir: rec.ino, blocks: blocks, name: h.name})
				}
				if blocks != h.blocks || !p.isHot(st) {
					p.changed = true
				}
			}
			hot = len(p.hot) > mark
		}
		if rec.flags&recLeaf == 0 {
			n, err := p.rd.scan(fd, path, true, p.visit)
			if err != nil {
				return 0, err
			}
			seen += n
		}
	}
	rec.bytes = bytes
	rec.flags |= recSeen
	if !hot {
		rec.flags &^= recHot
	}
	p.reached++
	*files += bytes
	return seen, nil
}

func (p *pass) isHot(st *syscall.Stat_t) bool {
	return st.Mtim.Nano() > p.hotAfter || st.Size >= hotSize || int64(st.Blocks)*512 >= hotSize
}

// entry looks at each entry of a directory being read in full, on its way to
// the walk, for what its record has to say.
func (p *pass) entry(e *dirEntry) {
	switch st := &p.rd.st; {
	case e.dir:
		p.flags &^= recLeaf
	case e.key != 0:
		p.flags |= recHardLinks
		if p.reusing && st.Ctim.Nano() > p.linkedAfter {
			if left, met := p.links[e.key]; met {
				p.links[e.key] = left - 1
			} else {
				if p.links == nil {
					p.links = map[uint64]int32{}
				}
				p.links[e.key] = int32(st.Nlink) - 1
			}
		}
	case p.flags&recBusy == 0 && p.isHot(st):
		if len(p.hot)-p.mark == hotPerDir || len(p.hot) >= hotLimit {
			p.flags |= recBusy
		} else {
			p.hot = append(p.hot, hotFile{dir: p.ino, blocks: int64(st.Blocks), name: string(e.name)})
		}
	}
	p.visit(e)
}

// done ends a walk that ran to its end, and writes the index for the next
// one. It reports false when the walk's result cannot stand: a file was given
// another link since the last walk, and not every link turned up in a
// directory that was read. One of them may be in an unchanged directory whose
// record already counts the file, which would count it twice.
//
// An index that cannot be written is not the walk's failure. The next one
// reads everything, as it would have without this.
func (p *pass) done() bool {
	for _, left := range p.links {
		if left > 0 {
			return false
		}
	}
	if p.reusing && !p.changed && p.reached == len(p.old) {
		return true
	}

	// Records the walk never came to belong to directories that are gone.
	dirs := p.old[:0]
	for _, d := range p.old {
		if d.flags&recSeen != 0 {
			d.flags &^= recSeen
			dirs = append(dirs, d)
		}
	}
	if len(p.added) > 0 {
		dirs = append(dirs, p.added...)
		slices.SortFunc(dirs, func(a, b dirRecord) int { return cmp.Compare(a.ino, b.ino) })
		unique := dirs[:1]
		for _, d := range dirs[1:] {
			if last := &unique[len(unique)-1]; last.ino == d.ino {
				last.flags |= recRacy // reached twice, as in read
			} else {
				unique = append(unique, d)
			}
		}
		dirs = unique
	}
	slices.SortStableFunc(p.hot, func(a, b hotFile) int { return cmp.Compare(a.dir, b.dir) })
	hot := p.hot[:0]
	for _, h := range p.hot {
		if d := findDir(dirs, h.dir); d != nil && d.flags&(recHot|recReread) == recHot {
			hot = append(hot, h)
		}
	}

	ix := &index{key: p.key, dev: p.dev, fullAt: p.fullAt, passAt: p.started, dirs: dirs, hot: hot}
	if !p.reusing {
		ix.fullAt = p.store.now()
	}
	if err := p.store.save(ix); err != nil {
		p.store.warn(err)
	}
	return true
}

// findDir returns the record for one inode, by binary search.
func findDir(dirs []dirRecord, ino uint64) *dirRecord {
	lo, hi := 0, len(dirs)
	for lo < hi {
		if mid := int(uint(lo+hi) >> 1); dirs[mid].ino < ino {
			lo = mid + 1
		} else {
			hi = mid
		}
	}
	if lo < len(dirs) && dirs[lo].ino == ino {
		return &dirs[lo]
	}
	return nil
}

// hotIn returns the hot files of one directory.
func hotIn(hot []hotFile, dir uint64) []hotFile {
	from, _ := slices.BinarySearchFunc(hot, dir, func(h hotFile, dir uint64) int { return cmp.Compare(h.dir, dir) })
	to := from
	for to < len(hot) && hot[to].dir == dir {
		to++
	}
	return hot[from:to]
}
