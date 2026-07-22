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
	started time.Time
}

func newProgress(workers int) *Progress {
	return &Progress{
		workers: make([]atomic.Int64, workers),
		started: time.Now(),
	}
}

func (p *Progress) setTotal(n int64) { p.total.Store(n) }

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
		Elapsed: time.Since(p.started),
	}
	for i := range p.workers {
		s.Workers[i] = p.workers[i].Load()
	}
	return s
}
