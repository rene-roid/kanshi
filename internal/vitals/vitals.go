// Package vitals reads host-wide CPU / memory / disk / network figures.
//
// On Linux they come straight out of /proc and /sys. Kanshi runs with
// `network_mode: host` and without lxcfs, so those report real host values
// with no special configuration. On Windows they come from the same kernel32,
// ntdll and iphlpapi calls Task Manager uses.
package vitals

import (
	"math"
	"sync"
	"time"

	"github.com/rene-roid/kanshi/internal/roots"
)

// Below this gap the counter deltas are too small to divide by: a 20ms window
// turns a routine 2MB read into a fake 100MB/s spike. Hold the previous rate.
const minDT = 500 * time.Millisecond

// Volume usage moves slowly, and statfs on a network mount that has gone away
// can block for good with nothing able to cancel it. So it is read at most
// once a minute, on its own goroutine, and a sample waits fsWait for it before
// reporting the previous reading instead.
const (
	fsEvery = time.Minute
	fsWait  = 2 * time.Second
)

// diskUsage is a variable so a test can stand in a statfs that never returns.
var diskUsage = roots.DiskUsage

// Reader owns the counter baselines every rate is measured against. One is
// created per process; the mutex only ever guards against a REST handler
// sampling at the same moment as the poller.
type Reader struct {
	roots *roots.Resolver

	mu       sync.Mutex
	sys      sysState // the platform's own baselines and cached handles
	prevNet  counterPair
	prevDisk counterPair
	netRate  [2]float64
	diskRate [2]float64

	fsMu   sync.Mutex
	fs     []Filesystem
	fsAt   time.Time     // when the last volume read started
	fsDone chan struct{} // set while one is in flight
}

type counterPair struct {
	at   time.Time
	a, b uint64
	ok   bool
}

func New(r *roots.Resolver) *Reader { return &Reader{roots: r} }

/* ── payload ────────────────────────────────────────────────────────────── */

// Sample is the JSON the browser consumes; field names are part of the wire
// contract with web/app.js.
type Sample struct {
	TS          float64      `json:"ts"`
	CPU         CPU          `json:"cpu"`
	Memory      Memory       `json:"memory"`
	Swap        Swap         `json:"swap"`
	Network     RxTx         `json:"network"`
	DiskIO      ReadWrite    `json:"diskio"`
	Filesystems []Filesystem `json:"filesystems"`
	Uptime      float64      `json:"uptime"`
}

type CPU struct {
	Percent float64   `json:"percent"`
	Cores   []float64 `json:"cores"`
	// Load average and temperature are null where the platform has no such
	// thing (Windows has no load average) or no readable sensor.
	Load  *[3]float64 `json:"load"`
	Count int         `json:"count"`
	Temp  *float64    `json:"temp"`
	// Pressure is null where the platform has no pressure stall information,
	// and for the one tick that has nothing to measure against yet.
	Pressure *Pressure `json:"pressure"`
}

// Pressure is the share of wall time, in percent over the last tick, that work
// was stalled waiting for a resource. "Some" means at least one task was
// waiting; "full" means every task was, so nothing got done.
type Pressure struct {
	CPU     float64 `json:"cpu"`
	IO      float64 `json:"io"`
	IOFull  float64 `json:"io_full"`
	Mem     float64 `json:"mem"`
	MemFull float64 `json:"mem_full"`
}

type Memory struct {
	Total     uint64  `json:"total"`
	Used      uint64  `json:"used"`
	Available uint64  `json:"available"`
	Cached    uint64  `json:"cached"`
	Percent   float64 `json:"percent"`
}

type Swap struct {
	Total   uint64  `json:"total"`
	Used    uint64  `json:"used"`
	Percent float64 `json:"percent"`
}

type RxTx struct {
	RX float64 `json:"rx"`
	TX float64 `json:"tx"`
}

type ReadWrite struct {
	Read  float64 `json:"read"`
	Write float64 `json:"write"`
}

type Filesystem struct {
	Label   string  `json:"label"`
	Path    string  `json:"path"`
	Total   uint64  `json:"total"`
	Used    uint64  `json:"used"`
	Free    uint64  `json:"free"`
	Percent float64 `json:"percent"`
}

/* ── entry points ───────────────────────────────────────────────────────── */

// Prime seeds the counter baselines so the first published frame shows real
// numbers instead of a screen of zeros.
func (r *Reader) Prime() {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.primeCPU()
	rx, tx, ok := r.netCounters()
	rate(&r.prevNet, &r.netRate, rx, tx, ok)
	read, write, ok := r.diskCounters()
	rate(&r.prevDisk, &r.diskRate, read, write, ok)
	r.pressure(time.Now())
}

// Sample takes one full reading of the host.
func (r *Reader) Sample() Sample {
	volumes := r.filesystems()

	r.mu.Lock()
	defer r.mu.Unlock()

	cores := r.cpuCores()
	mem, sw := r.memory()

	rx, tx, netOK := r.netCounters()
	net := rate(&r.prevNet, &r.netRate, rx, tx, netOK)
	read, write, diskOK := r.diskCounters()
	disk := rate(&r.prevDisk, &r.diskRate, read, write, diskOK)
	stall := r.pressure(time.Now())

	var mean float64
	if len(cores) > 0 {
		var sum float64
		for _, c := range cores {
			sum += c
		}
		mean = round1(sum / float64(len(cores)))
	}
	if cores == nil {
		cores = []float64{} // the browser iterates this; never ship null
	}

	return Sample{
		TS: float64(time.Now().UnixNano()) / 1e9,
		CPU: CPU{
			Percent:  mean,
			Cores:    cores,
			Load:     r.loadAvg(),
			Count:    len(cores),
			Temp:     r.temperature(),
			Pressure: stall,
		},
		Memory:      mem,
		Swap:        sw,
		Network:     RxTx{RX: net[0], TX: net[1]},
		DiskIO:      ReadWrite{Read: disk[0], Write: disk[1]},
		Filesystems: volumes,
		Uptime:      r.uptime(),
	}
}

// filesystems is the volume usage a sample reports: a fresh reading when one
// is due and comes back within fsWait, otherwise the last one there is.
func (r *Reader) filesystems() []Filesystem {
	r.fsMu.Lock()
	if r.fsDone != nil || (!r.fsAt.IsZero() && time.Since(r.fsAt) < fsEvery) {
		out := r.fs
		r.fsMu.Unlock()
		return orEmpty(out)
	}
	done := make(chan struct{})
	r.fsDone, r.fsAt = done, time.Now()
	r.fsMu.Unlock()

	go func() {
		list := r.Filesystems()
		r.fsMu.Lock()
		r.fs, r.fsDone = list, nil
		r.fsMu.Unlock()
		close(done)
	}()
	wait := time.NewTimer(fsWait)
	defer wait.Stop()
	select {
	case <-done:
	case <-wait.C:
	}
	r.fsMu.Lock()
	defer r.fsMu.Unlock()
	return orEmpty(r.fs)
}

// orEmpty keeps a list the browser iterates from going out as null.
func orEmpty(list []Filesystem) []Filesystem {
	if list == nil {
		return []Filesystem{}
	}
	return list
}

// Filesystems reports usage for each storage root's volume. Roots that share a
// volume — C:\ and the profile folder on it — get one meter, labelled with the
// first of them.
func (r *Reader) Filesystems() []Filesystem {
	list := r.roots.Roots()
	out := make([]Filesystem, 0, len(list))
	seen := make(map[string]bool, len(list))
	for _, root := range list {
		u, err := diskUsage(root.Path)
		if err != nil || u.Total == 0 || seen[u.Volume] {
			continue
		}
		seen[u.Volume] = true
		fs := Filesystem{Label: root.Label, Path: root.Path, Total: u.Total, Used: u.Used, Free: u.Free}
		if u.Used+u.Free > 0 {
			fs.Percent = round1(float64(u.Used) / float64(u.Used+u.Free) * 100)
		}
		out = append(out, fs)
	}
	return out
}

/* ── shared arithmetic ──────────────────────────────────────────────────── */

// busyPercent turns two counter deltas into a utilisation, clamped to 0–100.
func busyPercent(busyDelta, allDelta float64) float64 {
	if allDelta <= 0 || busyDelta <= 0 {
		return 0
	}
	return round1(math.Min(busyDelta/allDelta*100, 100))
}

func memoryFigures(total, avail, cached uint64) Memory {
	if avail > total {
		avail = total
	}
	used := total - avail
	m := Memory{Total: total, Used: used, Available: avail, Cached: cached}
	if total > 0 {
		m.Percent = round1(float64(used) / float64(total) * 100)
	}
	return m
}

func swapFigures(total, free uint64) Swap {
	if free > total {
		free = total
	}
	s := Swap{Total: total, Used: total - free}
	if total > 0 {
		s.Percent = round1(float64(s.Used) / float64(total) * 100)
	}
	return s
}

// rate turns two counter readings into bytes/second, holding the previous
// answer when the window is too short to divide by.
func rate(prev *counterPair, held *[2]float64, a, b uint64, ok bool) [2]float64 {
	if !ok {
		return [2]float64{0, 0}
	}
	now := time.Now()
	if prev.ok && now.Sub(prev.at) < minDT {
		return *held
	}
	was := *prev
	*prev = counterPair{at: now, a: a, b: b, ok: true}
	if !was.ok {
		return [2]float64{0, 0}
	}
	dt := now.Sub(was.at).Seconds()
	if dt <= 0 {
		return *held
	}
	// Counters are 64-bit but reset when an interface or disk disappears;
	// clamp rather than reporting a negative or an absurd spike.
	*held = [2]float64{diff(a, was.a) / dt, diff(b, was.b) / dt}
	return *held
}

func diff(now, prev uint64) float64 {
	if now < prev {
		return 0
	}
	return float64(now - prev)
}

func round1(v float64) float64 { return math.Round(v*10) / 10 }
func round2(v float64) float64 { return math.Round(v*100) / 100 }
