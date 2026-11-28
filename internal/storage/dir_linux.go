package storage

import (
	"errors"
	"os"
	"strconv"
	"strings"
	"syscall"
	"time"
	"unsafe"
)

const pathSep = '/'

// normKey matches roots.Key for the clean paths the walk builds.
func normKey(p []byte) string { return string(p) }

func sameName(a, b string) bool { return a == b }

// nameKey is how one name appears in a cache key.
func nameKey(name string) string { return name }

// systemRoot is where Windows keeps its hard links. Linux has no such place:
// every multiply-linked file is spotted by its link count instead.
var systemRoot = func() string { return "" }

// rootDevice checks the root is a directory and returns the filesystem it is
// on, which the walk will not leave.
func rootDevice(path string) (uint64, error) {
	var st syscall.Stat_t
	if err := syscall.Stat(path, &st); err != nil {
		return 0, err
	}
	if st.Mode&syscall.S_IFMT != syscall.S_IFDIR {
		return 0, errors.New("not a directory")
	}
	return uint64(st.Dev), nil
}

// Linux dirent64: d_ino (8), d_off (8), d_reclen (2), d_type (1), d_name.
const (
	direntReclen = 16
	direntType   = 18
	direntName   = 19
)

const (
	atSymlinkNofollow = 0x100
	atNoAutomount     = 0x800
)

// A variable, not a constant: a negative constant cannot convert to uintptr.
var atFDCWD = -100

// dirReader lists directories with getdents64 and fstatat.
//
// The loop does no allocation per entry: records are parsed in place from one
// reused buffer, and each is stat'ed relative to its directory's descriptor
// with the NUL-terminated name straight out of that buffer, so the kernel
// resolves one path component rather than the whole path from the root.
// Nothing is kept either: each entry is handed to the caller and forgotten,
// so a directory of a million files costs no more memory than an empty one.
type dirReader struct {
	buf   []byte
	name  []byte
	st    syscall.Stat_t // the entry being shown to visit
	entry dirEntry
	stats int // entries stat'ed so far, which is most of what a read costs

	// tick, when set, is told about every throttleEvery entries as they are
	// read, so a walk can pace itself inside one huge directory. An error
	// from it abandons the read.
	tick func(entries int) error
}

func newDirReader() *dirReader { return &dirReader{buf: make([]byte, 32*1024)} }

// read lists one directory, calling visit for each folder and regular file in
// it. The entry and its name are only valid during that call. path must be
// followed by a NUL in its backing array. A directory that cannot be read
// fails before anything is visited. The count is of the entries read that
// tick has not been told about.
func (r *dirReader) read(path []byte, _ bool, visit func(*dirEntry)) (int, error) {
	fd, err := openDir(path)
	if err != nil {
		return 0, err
	}
	defer syscall.Close(fd)
	return r.scan(fd, path, false, visit)
}

// scan is read on a directory that is already open. With dirsOnly it shows
// only the folders: a regular file is passed over on its d_type alone, which
// leaves out the stat that is most of what reading a directory costs.
func (r *dirReader) scan(fd int, path []byte, dirsOnly bool, visit func(*dirEntry)) (int, error) {
	seen := 0
	for {
		n, err := syscall.Getdents(fd, r.buf)
		if err != nil || n <= 0 {
			break // end of directory, or a read error mid-directory
		}
		for off := 0; off < n; {
			reclen := int(*(*uint16)(unsafe.Pointer(&r.buf[off+direntReclen])))
			typ := r.buf[off+direntType]
			name := r.buf[off+direntName : off+reclen]
			off += reclen
			if end := indexNUL(name); end >= 0 {
				name = name[:end]
			}
			if seen++; seen == throttleEvery && r.tick != nil {
				if err := r.tick(seen); err != nil {
					return 0, err
				}
				seen = 0
			}
			// d_type comes back with the directory entry, so symlinks,
			// sockets and devices are rejected without a stat at all.
			if typ != syscall.DT_DIR && typ != syscall.DT_UNKNOWN && (typ != syscall.DT_REG || dirsOnly) {
				continue
			}
			if len(name) == 0 || (name[0] == '.' && (len(name) == 1 || (len(name) == 2 && name[1] == '.'))) {
				continue
			}
			r.stats++
			if statAt(fd, path, name, &r.st) != nil {
				continue
			}
			// One entry in the reader rather than one per call: handed to
			// visit, a local would be allocated every time.
			r.entry = dirEntry{name: name}
			switch r.st.Mode & syscall.S_IFMT {
			case syscall.S_IFDIR:
				r.entry.dir, r.entry.dev = true, uint64(r.st.Dev)
				r.entry.stamp = stamp{ino: uint64(r.st.Ino), ctime: r.st.Ctim.Nano()}
			case syscall.S_IFREG:
				if dirsOnly {
					continue
				}
				r.entry.size = int64(r.st.Blocks) * 512
				if r.st.Nlink > 1 {
					r.entry.key = uint64(r.st.Dev)<<48 | uint64(r.st.Ino)
				}
			default:
				continue
			}
			visit(&r.entry)
		}
	}
	return seen, nil
}

// statName stats one name in the open directory fd, whose path is dir. The
// result is the reader's own, and lasts until its next call.
func (r *dirReader) statName(fd int, dir []byte, name string) (*syscall.Stat_t, error) {
	r.name = append(append(r.name[:0], name...), 0)
	r.stats++
	if err := statAt(fd, dir, r.name[:len(name)], &r.st); err != nil {
		return nil, err
	}
	return &r.st, nil
}

// lookup finds the folder called seg in dir and returns the filesystem it is
// on. It reads names only: a path through a folder of a million files is
// resolved without a stat for each of them, and the one entry that matches is
// stat'ed to check it is a real directory. That stat is also what settles an
// entry on a filesystem that reports no d_type.
func (r *dirReader) lookup(dir []byte, seg string) (name string, dev uint64, ok bool) {
	if seg == "." || seg == ".." {
		return "", 0, false
	}
	fd, err := openDir(dir)
	if err != nil {
		return "", 0, false
	}
	defer syscall.Close(fd)
	for {
		n, err := syscall.Getdents(fd, r.buf)
		if err != nil || n <= 0 {
			return "", 0, false
		}
		for off := 0; off < n; {
			reclen := int(*(*uint16)(unsafe.Pointer(&r.buf[off+direntReclen])))
			typ := r.buf[off+direntType]
			entry := r.buf[off+direntName : off+reclen]
			off += reclen
			if end := indexNUL(entry); end >= 0 {
				entry = entry[:end]
			}
			if string(entry) != seg {
				continue
			}
			if typ != syscall.DT_DIR && typ != syscall.DT_UNKNOWN {
				return "", 0, false
			}
			r.stats++
			if statAt(fd, dir, entry, &r.st) != nil || r.st.Mode&syscall.S_IFMT != syscall.S_IFDIR {
				return "", 0, false
			}
			return seg, uint64(r.st.Dev), true
		}
	}
}

// openDir opens a directory by a path that is followed by a NUL in its
// backing array, so the kernel reads it in place rather than from a copy.
func openDir(path []byte) (int, error) {
	fd, _, errno := syscall.Syscall6(syscall.SYS_OPENAT, uintptr(atFDCWD), uintptr(unsafe.Pointer(&path[0])),
		syscall.O_RDONLY|syscall.O_DIRECTORY|syscall.O_CLOEXEC|syscall.O_NOFOLLOW, 0, 0, 0)
	if errno != 0 {
		return -1, errno
	}
	return int(fd), nil
}

func indexNUL(b []byte) int {
	for i, c := range b {
		if c == 0 {
			return i
		}
	}
	return -1
}

// join builds a full path without path/filepath's Clean pass: every path here
// is an already-clean parent plus one getdents name.
func join(dir, name string) string {
	if dir == "/" {
		return "/" + name
	}
	return dir + "/" + name
}

const (
	ioprioWhoProcess = 1
	ioprioClassBE    = 2
	ioprioClassIdle  = 3
	ioprioClassShift = 13
)

// deprioritise puts the calling thread at the back of the queue for both the
// CPU (nice 19) and the disk (lowest best-effort I/O priority), so a rescan
// never makes the at-a-glance numbers stutter.
func deprioritise() {
	_ = syscall.Setpriority(syscall.PRIO_PROCESS, 0, 19)
	ioPriority(false)
}

// ioPriority sets the calling thread's disk priority. The idle class only
// reaches the disk when nothing else wants it, so on a busy box it can starve
// a walk outright: it is kept for walks nobody is waiting for.
func ioPriority(idle bool) {
	prio := uintptr(ioprioClassBE<<ioprioClassShift | 7)
	if idle {
		prio = ioprioClassIdle << ioprioClassShift
	}
	syscall.RawSyscall(syscall.SYS_IOPRIO_SET, ioprioWhoProcess, 0, prio)
}

// pressureFile is a variable so a test can stand in a file it controls.
var pressureFile = "/proc/pressure/io"

// ioBusy reports whether every task has been stalled on the disk more than
// 5% of the time over the last ten seconds, the kernel's "full avg10". That
// is no time for a walk nobody is waiting for. A kernel without pressure
// files, or booted with psi=0, never says so.
func ioBusy() bool {
	b, err := os.ReadFile(pressureFile)
	if err != nil {
		return false
	}
	for _, line := range strings.Split(string(b), "\n") {
		rest, ok := strings.CutPrefix(line, "full avg10=")
		if !ok {
			continue
		}
		if i := strings.IndexByte(rest, ' '); i >= 0 {
			rest = rest[:i]
		}
		v, err := strconv.ParseFloat(rest, 64)
		return err == nil && v > 5
	}
	return false
}

// processCPU is the user+system time of the whole process: the walk's own
// thread, plus the garbage collection its allocations cause on the others.
func processCPU() time.Duration {
	var ru syscall.Rusage
	if syscall.Getrusage(syscall.RUSAGE_SELF, &ru) != nil {
		return 0
	}
	return time.Duration(ru.Utime.Nano() + ru.Stime.Nano())
}
