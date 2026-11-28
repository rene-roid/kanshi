package vitals

import (
	"testing"
	"time"

	"github.com/rene-roid/kanshi/internal/roots"
)

// BenchmarkPressure is the pressure reading alone: three preads and the
// parse, against the whole-sample figure BenchmarkSample gives.
func BenchmarkPressure(b *testing.B) {
	r := New(roots.NewResolver([]string{"auto"}, ""))
	r.pressure(time.Now())
	b.ReportAllocs()
	for i := 0; i < b.N; i++ {
		rewindPressure(r)
		r.pressure(time.Now())
	}
}
