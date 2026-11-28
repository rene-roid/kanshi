package vitals

import (
	"fmt"
	"math"
	"os"
	"testing"
	"time"

	"github.com/rene-roid/kanshi/internal/roots"
)

func TestParsing(t *testing.T) {
	f := splitFields([]byte("  cpu0 10\t20  30 "), nil)
	if len(f) != 4 || string(f[0]) != "cpu0" || atou(f[3]) != 30 {
		t.Errorf("fields = %q", f)
	}
	if v := atof([]byte("12.34")); v < 12.339 || v > 12.341 {
		t.Errorf("atof = %v", v)
	}
	if v := atou([]byte("1234 kB")); v != 1234 {
		t.Errorf("atou = %v", v)
	}
}

func TestCountedDevices(t *testing.T) {
	got := countedDevices([]string{"sda", "sda1", "sda2", "sdb", "nvme0n1", "nvme0n1p1", "mmcblk0", "mmcblk0p1", "dm-1", "dm-10"})
	want := []string{"sda1", "sda2", "sdb", "nvme0n1p1", "mmcblk0p1", "dm-1", "dm-10"}
	if len(got) != len(want) {
		t.Errorf("devices = %v, want %v", got, want)
	}
	for _, name := range want {
		if !got[name] {
			t.Errorf("devices = %v, missing %s", got, name)
		}
	}
}

const psiSample = "some avg10=1.00 avg60=0.50 avg300=0.10 total=%d\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=%d\n"

func TestParsePressure(t *testing.T) {
	some, full, ok := parsePressure([]byte("some avg10=39.12 avg60=41.00 avg300=40.50 total=987654321\nfull avg10=0.04 avg60=0.01 avg300=0.00 total=4242\n"))
	if !ok || some != 987654321 || full != 4242 {
		t.Errorf("some=%d full=%d ok=%v", some, full, ok)
	}
	// Older kernels give the cpu file no "full" line at all.
	some, full, ok = parsePressure([]byte("some avg10=0.00 avg60=0.00 avg300=0.00 total=77\n"))
	if !ok || some != 77 || full != 0 {
		t.Errorf("some-only: some=%d full=%d ok=%v", some, full, ok)
	}
	if _, _, ok = parsePressure(nil); ok {
		t.Error("an empty file parsed as pressure")
	}
}

func writePressure(t *testing.T, dir string, cpu, io, ioFull, mem, memFull int) {
	t.Helper()
	for name, v := range map[string][2]int{"cpu": {cpu, 0}, "io": {io, ioFull}, "memory": {mem, memFull}} {
		body := fmt.Sprintf(psiSample, v[0], v[1])
		if err := os.WriteFile(dir+"/"+name, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

func TestPressureIsADeltaOverTheTick(t *testing.T) {
	dir := t.TempDir()
	defer func(orig string) { pressureDir = orig }(pressureDir)
	pressureDir = dir
	r := New(roots.NewResolver([]string{"auto"}, ""))

	writePressure(t, dir, 1_000_000, 500_000, 100_000, 0, 0)
	if p := r.pressure(); p != nil {
		t.Fatalf("the baseline reported %+v", p)
	}

	// A second later the kernel's totals have moved by these many microseconds.
	// The baseline is stepped back after the files are written, so the time
	// writing them takes is not part of the window.
	writePressure(t, dir, 1_390_000, 600_000, 150_000, 20_000, 5_000)
	r.sys.psi.at = r.sys.psi.at.Add(-time.Second)
	p := r.pressure()
	if p == nil {
		t.Fatal("no pressure after a full tick")
	}
	want := Pressure{CPU: 39, IO: 10, IOFull: 5, Mem: 2, MemFull: 0.5}
	got := [5]float64{p.CPU, p.IO, p.IOFull, p.Mem, p.MemFull}
	for i, w := range [5]float64{want.CPU, want.IO, want.IOFull, want.Mem, want.MemFull} {
		if math.Abs(got[i]-w) > 0.2 {
			t.Errorf("pressure = %+v, want %+v", *p, want)
			break
		}
	}

	// A reading moments later has nothing to divide by and repeats the last one.
	writePressure(t, dir, 9_000_000, 9_000_000, 9_000_000, 9_000_000, 9_000_000)
	if again := r.pressure(); again != p {
		t.Errorf("a short window gave %+v, want the held %+v", again, p)
	}

	// A counter that went backwards (the kernel restarted its books) reads zero
	// rather than a huge number, and a stall longer than the tick cannot pass 100.
	writePressure(t, dir, 100, 100, 100, 100, 100)
	r.sys.psi.at = r.sys.psi.at.Add(-time.Second)
	if p := r.pressure(); p == nil || *p != (Pressure{}) {
		t.Errorf("after a counter reset = %+v, want zeros", p)
	}
}

func TestPressureIsNullWithoutKernelSupport(t *testing.T) {
	defer func(orig string) { pressureDir = orig }(pressureDir)
	pressureDir = t.TempDir() // no files: a kernel built without PSI, or booted with psi=0
	r := New(roots.NewResolver([]string{"auto"}, ""))
	if p := r.pressure(); p != nil {
		t.Fatalf("pressure = %+v on a kernel without it", p)
	}
	if r.sys.psi.nextTry.IsZero() {
		t.Error("an absent kernel feature is asked about again every tick")
	}
	if s := r.Sample(); s.CPU.Pressure != nil {
		t.Errorf("sample carries pressure %+v", s.CPU.Pressure)
	}
}

// rewindPressure steps the pressure baseline back, as BenchmarkSample does for
// the other counters.
func rewindPressure(r *Reader) { r.sys.psi.at = r.sys.psi.at.Add(-time.Second) }
