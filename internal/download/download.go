package download

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"sync"
	"sync/atomic"
	"time"
)

const (
	DefaultChunkSize = 4 << 20 // 4 MiB
	DefaultThreads   = 8
)

type Options struct {
	URL          string
	Dir          string
	Threads      int
	ChunkSize    int64
	MaxRetries   int
	StallTimeout time.Duration
	Client       *http.Client
	Limiter      *Limiter
}

func (o *Options) applyDefaults() {
	if o.Threads <= 0 {
		o.Threads = DefaultThreads
	}
	if o.ChunkSize <= 0 {
		o.ChunkSize = DefaultChunkSize
	}
	if o.MaxRetries <= 0 {
		o.MaxRetries = 3
	}
	if o.StallTimeout <= 0 {
		o.StallTimeout = 60 * time.Second
	}
	if o.Client == nil {
		o.Client = NewClient(DefaultClientOptions())
	}
	// No Limiter default: a per-Download limiter would cap at that download's own
	// worker count and never bind. Threads already bounds one download; a shared
	// Limiter is the caller's to build and hand to every Download.
}

// ErrStalled reports that no bytes arrived for StallTimeout. It is deliberately
// distinct from context.Canceled: a dead connection and a user pressing Ctrl-C
// are the same cancellation underneath, but they are not the same event to
// whoever is watching. Either way the resume state has been flushed.
var ErrStalled = errors.New("stalled: no bytes received")

// Download is one file transfer. It knows nothing about any UI: progress is
// exposed as a pollable Snapshot rather than pushed as events.
type Download struct {
	opts Options
	prog *Progress
	file *os.File

	stalled atomic.Bool

	mu     sync.RWMutex
	target Target
	path   string
	host   string // resolved post-redirect host, for the limiter
}

func New(opts Options) *Download {
	opts.applyDefaults()
	return &Download{opts: opts, prog: newProgress(opts.Threads)}
}

func (d *Download) Snapshot() Snapshot { return d.prog.Snapshot() }

// Info reports the resolved target and output path. Both are zero until the
// probe completes.
func (d *Download) Info() (Target, string) {
	d.mu.RLock()
	defer d.mu.RUnlock()
	return d.target, d.path
}

// Run performs the transfer. It may be called again on the same Download to
// resume one that was interrupted or paused: the sidecar written by the previous
// attempt is what carries the completed chunks across, and UniquePath returns
// the same output path as long as that sidecar is on disk. Per-attempt state is
// reset here rather than in New, so nothing from the previous attempt leaks into
// this one's progress or error classification.
func (d *Download) Run(ctx context.Context) error {
	d.prog.reset()
	d.stalled.Store(false)

	// The probe is one request like any other, so it goes through the limiter
	// too — keyed on the host we were given, since the redirect target is
	// exactly what we are about to learn.
	probeHost := hostOf(d.opts.URL)
	if err := d.opts.Limiter.acquire(ctx, probeHost); err != nil {
		return err
	}
	t, err := Probe(ctx, d.opts.Client, d.opts.URL)
	d.opts.Limiter.release(probeHost)
	if err != nil {
		return err
	}

	path := UniquePath(d.opts.Dir, t.Filename)
	d.mu.Lock()
	d.target, d.path, d.host = *t, path, hostOf(t.URL)
	d.mu.Unlock()
	d.prog.setTotal(t.Size)

	// O_RDWR, never O_APPEND: WriteAt returns an error on append-mode files.
	f, err := os.OpenFile(path, os.O_RDWR|os.O_CREATE, 0o644)
	if err != nil {
		return err
	}
	d.file = f
	defer f.Close()

	// The watchdog belongs here, not in runWorkers: a single-stream download can
	// go quiet just as easily, and there is no Client.Timeout to save it. Started
	// after the probe, which ResponseHeaderTimeout already covers.
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	done := make(chan struct{})
	defer close(done)
	go d.watchStall(cancel, done)

	if !t.Resumable || t.Size < 0 {
		return d.asStall(d.single(ctx, t))
	}
	return d.asStall(d.parallel(ctx, t))
}

// asStall relabels the cancellation the watchdog caused. The error surfacing
// from a transport mid-transfer is a *url.Error wrapping context.Canceled, so
// errors.Is is the only reliable test.
func (d *Download) asStall(err error) error {
	if err == nil || !d.stalled.Load() || !errors.Is(err, context.Canceled) {
		return err
	}
	return fmt.Errorf("%w for %s", ErrStalled, d.opts.StallTimeout)
}

// single is the fallback for servers that do not honour ranges or do not tell
// us the size. It is a normal path, not an edge case.
func (d *Download) single(ctx context.Context, t *Target) error {
	// One token held for the whole transfer: this is one in-flight request, and
	// counting it that way is the point of the limiter.
	if err := d.opts.Limiter.acquire(ctx, d.targetHost()); err != nil {
		return err
	}
	defer d.opts.Limiter.release(d.targetHost())

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, t.URL, nil)
	if err != nil {
		return err
	}
	req.Header.Set("Accept-Encoding", "identity")

	res, err := d.opts.Client.Do(req)
	if err != nil {
		return err
	}
	defer res.Body.Close()

	if res.StatusCode > 299 {
		snippet, _ := io.ReadAll(io.LimitReader(res.Body, 512))
		return fmt.Errorf("status %d: %s", res.StatusCode, snippet)
	}

	w := &offsetWriter{f: d.file, prog: d.prog, worker: 0}
	n, err := io.Copy(w, res.Body)
	if err != nil {
		return err
	}
	// The file may have pre-existed and been longer than what we just wrote.
	if err := d.file.Truncate(n); err != nil {
		return err
	}
	return d.file.Sync()
}

func (d *Download) parallel(ctx context.Context, t *Target) error {
	chunks := planChunks(t.Size, d.opts.ChunkSize)

	st := loadState(d.pathLocked(), t, d.opts.ChunkSize)
	if st == nil {
		st = newState(d.pathLocked(), t, d.opts.ChunkSize)
	}

	// Write the sidecar before preallocating. Truncate() makes the file its
	// final size immediately, so without a state file already on disk an
	// interrupt here would leave something indistinguishable from a completed
	// download — and the next run would skip it as a name collision.
	if err := st.save(); err != nil {
		return err
	}

	// Preallocate as a sparse file so workers can write at any offset.
	if err := d.file.Truncate(t.Size); err != nil {
		return err
	}

	// Count already-complete chunks so progress reflects resumed bytes.
	d.prog.add(-1, st.completedBytes(chunks))

	pending := make([]Chunk, 0, len(chunks))
	for _, c := range chunks {
		if !st.isComplete(c.Index) {
			pending = append(pending, c)
		}
	}

	if len(pending) > 0 {
		if err := d.runWorkers(ctx, t, st, pending); err != nil {
			st.save() // keep whatever progress we made resumable
			return err
		}
	}

	if got := d.prog.Snapshot().Done; got != t.Size {
		st.save()
		return fmt.Errorf("size mismatch: wrote %d bytes, expected %d", got, t.Size)
	}
	if err := d.file.Sync(); err != nil {
		return err
	}
	st.remove()
	return nil
}

func (d *Download) runWorkers(ctx context.Context, t *Target, st *state, pending []Chunk) error {
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()

	// The queue is pre-filled and closed, so workers self-balance: a fast worker
	// simply pulls more chunks.
	queue := make(chan Chunk, len(pending))
	for _, c := range pending {
		queue <- c
	}
	close(queue)

	n := min(d.opts.Threads, len(pending))
	errc := make(chan error, n)
	var wg sync.WaitGroup

	for i := 0; i < n; i++ {
		wg.Add(1)
		go func(id int) {
			defer wg.Done()
			for c := range queue {
				if err := d.fetchChunk(ctx, id, t, c); err != nil {
					errc <- err
					cancel() // first failure stops the rest
					return
				}
				st.complete(c.Index)
			}
		}(i)
	}

	done := make(chan struct{})
	go d.saveLoop(st, done)

	wg.Wait()
	close(done)

	if err := st.save(); err != nil {
		return err
	}
	select {
	case err := <-errc:
		return err
	default:
	}
	return ctx.Err()
}

// saveLoop flushes resume state periodically so a kill -9 loses seconds of work
// rather than the whole download.
func (d *Download) saveLoop(st *state, done <-chan struct{}) {
	tick := time.NewTicker(2 * time.Second)
	defer tick.Stop()
	for {
		select {
		case <-done:
			return
		case <-tick.C:
			st.save()
		}
	}
}

// watchStall cancels the download when no bytes have arrived for StallTimeout.
// This is what replaces http.Client.Timeout, which would have capped the total
// transfer time instead of detecting a dead connection. It guards both the
// parallel and the single-stream path; see Run.
func (d *Download) watchStall(cancel context.CancelFunc, done <-chan struct{}) {
	interval := d.opts.StallTimeout / 4
	if interval < time.Second {
		interval = time.Second
	}
	tick := time.NewTicker(interval)
	defer tick.Stop()

	last := d.prog.Snapshot().Done
	lastChange := time.Now()
	for {
		select {
		case <-done:
			return
		case <-tick.C:
			now := d.prog.Snapshot().Done
			if now != last {
				last, lastChange = now, time.Now()
				continue
			}
			if time.Since(lastChange) >= d.opts.StallTimeout {
				// Set before cancelling: Run reads this to tell a stall apart
				// from a user interrupt, and the cancellation is what wakes it.
				d.stalled.Store(true)
				cancel()
				return
			}
		}
	}
}

func (d *Download) pathLocked() string {
	d.mu.RLock()
	defer d.mu.RUnlock()
	return d.path
}

func (d *Download) targetHost() string {
	d.mu.RLock()
	defer d.mu.RUnlock()
	return d.host
}
