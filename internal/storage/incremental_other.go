//go:build !linux

package storage

// Walking from an index of the last walk is Linux only. What it saves is the
// stat per file, and the Windows reader has none to save: sizes arrive with
// the names, a batch at a time.

type stamp struct{}

type indexStore struct{}

func newIndexStore(string, func(error)) *indexStore { return nil }

type pass struct{ root stamp }

func (w *walker) begin(string, bool) *pass { return nil }

func (p *pass) read([]byte, queued, func(*dirEntry), *int64) (int, error) { return 0, nil }

func (p *pass) done() bool { return true }
