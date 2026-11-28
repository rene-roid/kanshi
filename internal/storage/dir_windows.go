package storage

import (
	"errors"
	"os"
	"strings"
	"sync"
	"syscall"
	"time"
	"unicode/utf16"
	"unicode/utf8"
	"unsafe"
)

const pathSep = '\\'

// normKey matches roots.Key: NTFS names compare case-insensitively.
func normKey(p []byte) string { return strings.ToLower(string(p)) }

// sameName lets a pasted c:\users\... find C:\Users\... on disk.
func sameName(a, b string) bool { return strings.EqualFold(a, b) }

// nameKey is how one name appears in a cache key, lower-cased like roots.Key.
func nameKey(name string) string { return strings.ToLower(name) }

// systemRoot is C:\Windows. Its component store hard-links most of System32,
// so files there are de-duplicated by file ID; anywhere else hard links are
// rare enough that tracking every file ID would cost more memory than it saves.
// A variable so tests can point it at a scratch directory.
var systemRoot = func() string { return os.Getenv("SystemRoot") }

func rootDevice(path string) (uint64, error) {
	info, err := os.Stat(path)
	if err != nil {
		return 0, err
	}
	if !info.IsDir() {
		return 0, errors.New("not a directory")
	}
	// Windows walks never cross into another volume anyway: mounted folders
	// are reparse points, and those are skipped.
	return 0, nil
}

var (
	kernel32                         = syscall.NewLazyDLL("kernel32.dll")
	procGetFileInformationByHandleEx = kernel32.NewProc("GetFileInformationByHandleEx")
	procSetThreadPriority            = kernel32.NewProc("SetThreadPriority")
	procGetProcessTimes              = kernel32.NewProc("GetProcessTimes")

	advapi32                  = syscall.NewLazyDLL("advapi32.dll")
	procLookupPrivilegeValueW = advapi32.NewProc("LookupPrivilegeValueW")
	procAdjustTokenPrivileges = advapi32.NewProc("AdjustTokenPrivileges")
)

const (
	fileListDirectory       = 0x0001
	fileShareAll            = syscall.FILE_SHARE_READ | syscall.FILE_SHARE_WRITE | 0x4 // | FILE_SHARE_DELETE
	fileFlagBackupSemantics = 0x02000000
	fileIDBothDirectoryInfo = 10
	errorNoMoreFiles        = 18

	attrDirectory    = 0x10
	attrReparsePoint = 0x400
	// Junctions, symlinks and mounted folders all carry the name-surrogate
	// bit: they point somewhere else, and following them would loop or count
	// a directory twice. OneDrive placeholders do not, so they are walked.
	reparseNameSurrogate = 0x20000000

	// FILE_ID_BOTH_DIR_INFO field offsets.
	offNext       = 0
	offAllocation = 48
	offAttributes = 56
	offNameLength = 60
	offEaSize     = 64 // holds the reparse tag when attrReparsePoint is set
	offFileID     = 96
	offName       = 104

	currentProcess            = ^uintptr(0) // GetCurrentProcess's pseudo-handle, -1
	currentThread             = ^uintptr(1) // GetCurrentThread's pseudo-handle, -2
	threadModeBackgroundBegin = 0x00010000
	sePrivilegeEnabled        = 0x2
)

// dirReader lists directories with GetFileInformationByHandleEx, which hands
// back names, attributes and allocation sizes for a whole batch of entries in
// one call — the same no-stat-per-file property the Linux reader gets from
// fstatat, and the size on disk rather than the logical length. Nothing is
// kept: each entry is handed to the caller and forgotten.
type dirReader struct {
	buf    []byte // 8-byte aligned, as the records inside it require
	path16 []uint16
	name   []byte
	entry  dirEntry

	// tick, when set, is told about every throttleEvery entries as they are
	// read, so a walk can pace itself inside one huge directory. An error
	// from it abandons the read.
	tick func(entries int) error
}

func newDirReader() *dirReader {
	words := make([]uint64, 64*1024/8)
	return &dirReader{buf: unsafe.Slice((*byte)(unsafe.Pointer(&words[0])), len(words)*8)}
}

// read lists one directory, calling visit for each folder and file in it.
// The entry and its name are only valid during that call. A directory that
// cannot be read fails before anything is visited. The count is of the
// entries read that tick has not been told about.
func (r *dirReader) read(path []byte, dedupe bool, visit func(*dirEntry)) (int, error) {
	h, err := syscall.CreateFile(r.longPath(path), fileListDirectory, fileShareAll, nil,
		syscall.OPEN_EXISTING, fileFlagBackupSemantics, 0)
	if err != nil {
		return 0, err
	}
	defer syscall.CloseHandle(h)

	seen := 0
	for first := true; ; first = false {
		ok, _, e := procGetFileInformationByHandleEx.Call(uintptr(h), fileIDBothDirectoryInfo,
			uintptr(unsafe.Pointer(&r.buf[0])), uintptr(len(r.buf)))
		if ok == 0 {
			if first && e != syscall.Errno(errorNoMoreFiles) {
				return 0, e // opened, but listing it was refused
			}
			break
		}
		for off := 0; ; {
			rec := r.buf[off:]
			next := u32(rec, offNext)
			nameLen := int(u32(rec, offNameLength)) / 2
			name := unsafe.Slice((*uint16)(unsafe.Pointer(&rec[offName])), nameLen)
			r.visit(name, rec, dedupe, &seen, visit)
			if seen == throttleEvery && r.tick != nil {
				if err := r.tick(seen); err != nil {
					return 0, err
				}
				seen = 0
			}
			if next == 0 {
				break
			}
			off += int(next)
		}
	}
	return seen, nil
}

// lookup finds the folder called seg in dir, as the disk spells it. It reads
// the directory the ordinary way: attributes arrive with the names here, so
// unlike on Linux there is no stat per sibling to save.
func (r *dirReader) lookup(dir []byte, seg string) (name string, dev uint64, ok bool) {
	_, err := r.read(dir, false, func(e *dirEntry) {
		if !ok && e.dir && sameName(string(e.name), seg) {
			name, ok = string(e.name), true
		}
	})
	return name, 0, ok && err == nil
}

func (r *dirReader) visit(name []uint16, rec []byte, dedupe bool, seen *int, visit func(*dirEntry)) {
	if len(name) == 1 && name[0] == '.' || len(name) == 2 && name[0] == '.' && name[1] == '.' {
		return
	}
	*seen++
	attrs := u32(rec, offAttributes)
	if attrs&attrReparsePoint != 0 && u32(rec, offEaSize)&reparseNameSurrogate != 0 {
		return
	}
	r.name = appendUTF8(r.name[:0], name)
	r.entry = dirEntry{name: r.name}
	if attrs&attrDirectory != 0 {
		r.entry.dir = true
	} else {
		r.entry.size = *(*int64)(unsafe.Pointer(&rec[offAllocation]))
		if dedupe {
			r.entry.key = *(*uint64)(unsafe.Pointer(&rec[offFileID]))
		}
	}
	visit(&r.entry)
}

// longPath converts to UTF-16 with the \\?\ prefix, which lifts the 260
// character limit that a deep node_modules tree would otherwise hit.
func (r *dirReader) longPath(path []byte) *uint16 {
	p := r.path16[:0]
	s := string(path)
	if strings.HasPrefix(s, `\\`) {
		p = append(p, []uint16(utf16.Encode([]rune(`\\?\UNC\`)))...)
		s = s[2:]
	} else {
		p = append(p, '\\', '\\', '?', '\\')
	}
	for _, c := range s {
		p = utf16.AppendRune(p, c)
	}
	p = append(p, 0)
	r.path16 = p
	return &p[0]
}

func appendUTF8(dst []byte, name []uint16) []byte {
	for i := 0; i < len(name); i++ {
		c := rune(name[i])
		if c < utf8.RuneSelf {
			dst = append(dst, byte(c))
			continue
		}
		if utf16.IsSurrogate(c) && i+1 < len(name) {
			if pair := utf16.DecodeRune(c, rune(name[i+1])); pair != utf8.RuneError {
				c = pair
				i++
			}
		}
		dst = utf8.AppendRune(dst, c)
	}
	return dst
}

func u32(b []byte, off int) uint32 { return *(*uint32)(unsafe.Pointer(&b[off])) }

var backupOnce sync.Once

// deprioritise puts the calling thread in background mode, which lowers its
// CPU, I/O and memory priority together — Windows' equivalent of nice 19 plus
// the lowest I/O class.
//
// It also enables SeBackupPrivilege where the token holds it (an elevated
// administrator), so folders whose ACLs shut out even administrators are
// still counted. That privilege only grants reading; nothing is ever opened
// for writing.
func deprioritise() {
	procSetThreadPriority.Call(currentThread, threadModeBackgroundBegin)
	backupOnce.Do(enableBackupPrivilege)
}

// ioPriority has nothing to add on Windows: background mode already puts a
// walk's I/O at the lowest priority there is.
func ioPriority(bool) {}

// ioBusy is false: Windows has no counterpart to the kernel's pressure
// figures that is as cheap to read.
func ioBusy() bool { return false }

func enableBackupPrivilege() {
	var token syscall.Token
	proc, _ := syscall.GetCurrentProcess()
	if syscall.OpenProcessToken(proc, syscall.TOKEN_ADJUST_PRIVILEGES|syscall.TOKEN_QUERY, &token) != nil {
		return
	}
	defer token.Close()
	var privileges struct {
		count uint32
		luid  struct {
			low  uint32
			high int32
		}
		attributes uint32
	}
	name, _ := syscall.UTF16PtrFromString("SeBackupPrivilege")
	if ok, _, _ := procLookupPrivilegeValueW.Call(0, uintptr(unsafe.Pointer(name)), uintptr(unsafe.Pointer(&privileges.luid))); ok == 0 {
		return
	}
	privileges.count, privileges.attributes = 1, sePrivilegeEnabled
	procAdjustTokenPrivileges.Call(uintptr(token), 0, uintptr(unsafe.Pointer(&privileges)), 0, 0, 0)
}

// processCPU is the kernel+user time of the whole process.
func processCPU() time.Duration {
	var created, exited, kernel, user syscall.Filetime
	if ok, _, _ := procGetProcessTimes.Call(currentProcess, uintptr(unsafe.Pointer(&created)),
		uintptr(unsafe.Pointer(&exited)), uintptr(unsafe.Pointer(&kernel)), uintptr(unsafe.Pointer(&user))); ok == 0 {
		return 0
	}
	ticks := func(f syscall.Filetime) int64 { return int64(f.HighDateTime)<<32 | int64(f.LowDateTime) }
	return time.Duration(ticks(kernel)+ticks(user)) * 100
}
