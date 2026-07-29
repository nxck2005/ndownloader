package download

import (
	"sync/atomic"
	"time"
)

// Progress is sampled by the UI, never pushed to it. Counters are plain atomics
// so the write path stays free of channel sends — a message per chunk write
// would both flood the render loop and add contention to the hot path.
type Progress struct {
	total   atomic.Int64
	done    atomic.Int64
	workers []atomic.Int64

	// started is Unix nanos rather than a time.Time because reset restamps it
	// while the UI is polling Snapshot; a plain field would be a data race.
	started atomic.Int64
}

func newProgress(workers int) *Progress {
	p := &Progress{workers: make([]atomic.Int64, workers)}
	p.started.Store(time.Now().UnixNano())
	return p
}

func (p *Progress) setTotal(n int64) { p.total.Store(n) }

// reset zeroes the counters for a fresh attempt. Run calls it because a resumed
// download re-adds its already-completed chunks from the sidecar: without a
// reset those bytes would be counted once by the previous attempt and again by
// this one, and Done would overshoot Total.
//
// started is restamped too, so a download paused for an hour does not report an
// hour of elapsed time and a rate near zero.
func (p *Progress) reset() {
	p.done.Store(0)
	for i := range p.workers {
		p.workers[i].Store(0)
	}
	p.started.Store(time.Now().UnixNano())
}

func (p *Progress) add(worker int, n int64) {
	p.done.Add(n)
	if worker >= 0 && worker < len(p.workers) {
		p.workers[worker].Add(n)
	}
}

// Snapshot is a consistent-enough view for rendering; the counters are read
// independently, so a frame may be a few bytes out of date. That is fine.
type Snapshot struct {
	Total   int64 // -1 when unknown
	Done    int64
	Workers []int64
	Elapsed time.Duration
}

func (p *Progress) Snapshot() Snapshot {
	s := Snapshot{
		Total:   p.total.Load(),
		Done:    p.done.Load(),
		Workers: make([]int64, len(p.workers)),
		Elapsed: time.Since(time.Unix(0, p.started.Load())),
	}
	for i := range p.workers {
		s.Workers[i] = p.workers[i].Load()
	}
	return s
}
