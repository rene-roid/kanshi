package storage

import (
	"os"
	"testing"
)

// The host's own disk pressure must not decide whether a test's background
// walk may start: a busy CI runner would hold it back. Tests of the gate
// point pressureFile at a file they write.
func TestMain(m *testing.M) {
	pressureFile = "/nonexistent/kanshi-test-io-pressure"
	os.Exit(m.Run())
}
