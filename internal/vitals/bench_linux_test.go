package vitals

import (
	"testing"

	"github.com/rene-roid/kanshi/internal/roots"
)

// BenchmarkPressure is the pressure reading alone: three preads and the
// parse, against the whole-sample figure BenchmarkSample gives.
func BenchmarkPressure(b *testing.B) {
	r := New(roots.NewResolver([]string{"auto"}, ""))
	r.pressure()
	b.ReportAllocs()
	for i := 0; i < b.N; i++ {
		rewindPressure(r)
		r.pressure()
	}
}
