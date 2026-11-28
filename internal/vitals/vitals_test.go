package vitals

import (
	"testing"
	"time"

	"github.com/rene-roid/kanshi/internal/roots"
)

func TestSampleLooksLikeAMachine(t *testing.T) {
	r := New(roots.NewResolver([]string{"auto"}, ""))
	r.Prime()
	s := r.Sample()
	if s.CPU.Count == 0 || len(s.CPU.Cores) != s.CPU.Count {
		t.Errorf("cpu = %+v", s.CPU)
	}
	for _, c := range s.CPU.Cores {
		if c < 0 || c > 100 {
			t.Errorf("core at %v%%", c)
		}
	}
	if s.Memory.Total == 0 || s.Memory.Used > s.Memory.Total {
		t.Errorf("memory = %+v", s.Memory)
	}
	if s.Uptime <= 0 {
		t.Errorf("uptime = %v", s.Uptime)
	}
	if len(s.Filesystems) == 0 {
		t.Error("no volume meters")
	}
}

// The rates are deltas and may well be zero on a quiet machine, but the
// counters behind them are totals since boot: any running machine has read
// from its disk and talked on its network.
func TestCountersAreLive(t *testing.T) {
	r := New(roots.NewResolver([]string{"auto"}, ""))
	if rx, tx, ok := r.netCounters(); !ok || rx+tx == 0 {
		t.Errorf("network counters: rx=%d tx=%d ok=%v", rx, tx, ok)
	}
	if read, write, ok := r.diskCounters(); !ok || read+write == 0 {
		t.Errorf("disk counters: read=%d write=%d ok=%v", read, write, ok)
	}
}

// A network mount that has gone away can hang statfs for good. The poller
// must keep sampling, with the last volume reading, rather than hang with it.
func TestHungVolumeReadKeepsTheLastReading(t *testing.T) {
	used := func(n uint64) func(string) (roots.Usage, error) {
		return func(p string) (roots.Usage, error) {
			return roots.Usage{Volume: "v", Total: 100, Used: n, Free: 100 - n}, nil
		}
	}
	defer func(orig func(string) (roots.Usage, error)) { diskUsage = orig }(diskUsage)
	diskUsage = used(40)

	r := New(roots.NewResolver([]string{t.TempDir()}, ""))
	if fs := r.Sample().Filesystems; len(fs) != 1 || fs[0].Percent != 40 {
		t.Fatalf("first reading = %+v, want one volume at 40%%", fs)
	}

	hang, entered := make(chan struct{}), make(chan struct{}, 8)
	diskUsage = func(p string) (roots.Usage, error) {
		entered <- struct{}{}
		<-hang
		return used(70)(p)
	}
	r.fsMu.Lock()
	r.fsAt = r.fsAt.Add(-fsEvery) // a reading is due
	r.fsMu.Unlock()

	sample := func() (Sample, time.Duration) {
		start := time.Now()
		got := make(chan Sample, 1)
		go func() { got <- r.Sample() }()
		select {
		case s := <-got:
			return s, time.Since(start)
		case <-time.After(5 * time.Second):
			close(hang)
			t.Fatal("Sample hangs along with statfs")
			return Sample{}, 0
		}
	}
	primed := make(chan struct{})
	go func() {
		<-entered
		r.Prime() // the counters must not wait on the stuck read either
		close(primed)
	}()

	s, took := sample()
	if fs := s.Filesystems; len(fs) != 1 || fs[0].Percent != 40 {
		t.Errorf("while statfs hangs = %+v, want the last reading at 40%%", fs)
	}
	if took < fsWait/2 || took > fsWait+time.Second {
		t.Errorf("the sample that started the read took %v, want about %v", took, fsWait)
	}
	select {
	case <-primed:
	case <-time.After(time.Second):
		t.Error("Prime waits on the stuck volume read")
	}

	// Later samples neither wait again nor pile up more reads.
	s, took = sample()
	if took > fsWait/2 || len(s.Filesystems) != 1 || s.Filesystems[0].Percent != 40 {
		t.Errorf("next sample took %v with %+v, want at once at 40%%", took, s.Filesystems)
	}
	if n := len(entered); n != 0 {
		t.Errorf("%d more volume reads started while one was stuck", n)
	}

	close(hang)
	deadline := time.Now().Add(2 * time.Second)
	for {
		r.fsMu.Lock()
		busy := r.fsDone != nil
		r.fsMu.Unlock()
		if !busy {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("the volume read never finished")
		}
		time.Sleep(5 * time.Millisecond)
	}
	if fs := r.Sample().Filesystems; len(fs) != 1 || fs[0].Percent != 70 {
		t.Errorf("once statfs returns = %+v, want the new reading at 70%%", fs)
	}
}
