package download

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"sync"
)

// DefaultMaxActive is how many downloads run at once when the caller does not
// say. It is a starting point rather than a measured figure: the useful bound is
// usually the Limiter's request budget, since one download already opens Threads
// connections of its own.
const DefaultMaxActive = 4

// ID identifies a download within a Manager. IDs are never reused, so a UI can
// hold one across a pause, a resume, and a removal without it silently coming to
// mean a different file.
type ID int64

// State is where a download sits in the queue. Paused is deliberately not a
// terminal state and deliberately not a failure — it is the reason ErrPaused
// exists.
type State int

const (
	Queued State = iota
	Running
	Paused
	Done
	Failed
	Canceled
)

func (s State) String() string {
	switch s {
	case Queued:
		return "queued"
	case Running:
		return "running"
	case Paused:
		return "paused"
	case Done:
		return "done"
	case Failed:
		return "failed"
	case Canceled:
		return "canceled"
	}
	return "unknown"
}

// Terminal reports whether a state can still change without the caller asking.
// Exported because the UI keys retry eligibility, its "all finished" banner, and
// the process exit code off it; duplicating the switch there would rot the next
// time a state is added.
func (s State) Terminal() bool { return s == Done || s == Failed || s == Canceled }

var ErrNoSuchDownload = errors.New("no such download")

// ManagerOptions configures the queue. MaxConns and PerHost bound *requests*
// while MaxActive bounds *downloads*; they are different dimensions and both
// matter. Three active downloads at eight threads each is twenty-four sockets
// unless MaxConns says otherwise.
type ManagerOptions struct {
	MaxActive int // concurrent downloads (0 = DefaultMaxActive)
	MaxConns  int // total in-flight requests across every download (0 = no cap)
	PerHost   int // in-flight requests per host (0 = no cap)
	Client    *http.Client
}

// Manager owns a queue of downloads, one shared Limiter, and a cap on how many
// run at once.
//
// The shared Limiter is the point of the type. A Limiter built per Download caps
// that download at its own worker count and never binds, so the caps only mean
// anything when one instance reaches every Download — which is why Add overwrites
// Options.Limiter and Options.Client rather than filling them in only when unset.
//
// Progress is polled here exactly as it is on Download: Snapshot walks the queue
// and reads atomics. Nothing is pushed to a UI, so a Bubble Tea front-end can
// replace a line renderer without the engine changing.
type Manager struct {
	limiter   *Limiter
	client    *http.Client
	maxActive int

	mu      sync.Mutex
	cond    *sync.Cond
	items   map[ID]*item
	order   []ID
	nextID  ID
	started bool
	stopped bool

	wg sync.WaitGroup // item goroutines
}

type item struct {
	id    ID
	url   string
	d     *Download
	state State
	err   error

	cancel   context.CancelFunc // non-nil only while running
	canceled bool               // Cancel was called, so context.Canceled is not a failure
}

func NewManager(opts ManagerOptions) *Manager {
	if opts.MaxActive <= 0 {
		opts.MaxActive = DefaultMaxActive
	}
	if opts.Client == nil {
		opts.Client = NewClient(DefaultClientOptions())
	}
	m := &Manager{
		limiter:   NewLimiter(opts.MaxConns, opts.PerHost),
		client:    opts.Client,
		maxActive: opts.MaxActive,
		items:     make(map[ID]*item),
	}
	m.cond = sync.NewCond(&m.mu)
	return m
}

// Add enqueues a download and returns its ID. It may be called before or after
// Start.
//
// The Client and Limiter in opts are replaced by the Manager's own. Honouring a
// caller-supplied Limiter would reintroduce exactly the per-download limiter
// that never binds.
func (m *Manager) Add(opts Options) ID {
	opts.Client = m.client
	opts.Limiter = m.limiter

	m.mu.Lock()
	defer m.mu.Unlock()

	m.nextID++
	id := m.nextID
	m.items[id] = &item{id: id, url: opts.URL, d: New(opts)}
	m.order = append(m.order, id)

	m.cond.Broadcast()
	return id
}

// Start launches the scheduler and returns immediately. The scheduler runs until
// ctx is cancelled; use Wait to block until the queue has nothing left to do.
// Splitting the two is what lets a CLI drain and exit while a TUI keeps the same
// Manager alive across an idle queue.
func (m *Manager) Start(ctx context.Context) {
	m.mu.Lock()
	if m.started {
		m.mu.Unlock()
		return
	}
	m.started = true
	m.mu.Unlock()

	// sync.Cond cannot wait on a context, so cancellation is delivered as a
	// broadcast that wakes every waiter to re-check.
	go func() {
		<-ctx.Done()
		m.cond.Broadcast()
	}()
	go m.loop(ctx)
}

func (m *Manager) loop(ctx context.Context) {
	m.mu.Lock()
	defer m.mu.Unlock()
	for ctx.Err() == nil {
		m.scheduleLocked(ctx)
		m.cond.Wait()
	}
	// Running downloads see the cancellation through their own contexts and
	// settle themselves; this only stops handing out new slots.
	m.stopped = true
	m.cond.Broadcast()
}

// scheduleLocked fills free slots from the queue in insertion order.
func (m *Manager) scheduleLocked(ctx context.Context) {
	active := 0
	for _, it := range m.items {
		if it.state == Running {
			active++
		}
	}
	for _, id := range m.order {
		if active >= m.maxActive {
			return
		}
		it := m.items[id]
		if it == nil || it.state != Queued {
			continue
		}
		it.state = Running
		active++
		m.startLocked(ctx, it)
	}
}

func (m *Manager) startLocked(ctx context.Context, it *item) {
	itemCtx, cancel := context.WithCancel(ctx)
	it.cancel = cancel

	m.wg.Add(1)
	go func() {
		defer m.wg.Done()
		err := it.d.Run(itemCtx)
		cancel()

		m.mu.Lock()
		it.cancel = nil
		switch {
		case errors.Is(err, ErrPaused):
			// Not a failure, and not terminal: the sidecar is flushed and Run can
			// be called again.
			it.state, it.err = Paused, nil
		case it.canceled || errors.Is(err, context.Canceled):
			it.state, it.err = Canceled, nil
		case err != nil:
			it.state, it.err = Failed, err
		default:
			it.state, it.err = Done, nil
		}
		m.mu.Unlock()

		// A finished download frees a slot, so the scheduler has to re-evaluate.
		m.cond.Broadcast()
	}()
}

// Wait blocks until every download has settled — nothing queued, running, or
// paused — or until the scheduler stops because its context was cancelled. A
// paused download holds Wait open, since pausing implies an intent to resume.
//
// It returns nil when every download completed, and an error naming the count
// otherwise. Per-download errors are on the Snapshot.
func (m *Manager) Wait() error {
	m.mu.Lock()
	for !m.idleLocked() && !m.stopped {
		m.cond.Wait()
	}
	m.mu.Unlock()

	// The scheduler can stop while downloads are still winding down; their
	// goroutines still have resume state to flush.
	m.wg.Wait()

	m.mu.Lock()
	defer m.mu.Unlock()
	var failed, canceled int
	for _, it := range m.items {
		switch it.state {
		case Failed:
			failed++
		case Canceled:
			canceled++
		}
	}
	switch {
	case failed > 0 && canceled > 0:
		return fmt.Errorf("%d download(s) failed, %d canceled", failed, canceled)
	case failed > 0:
		return fmt.Errorf("%d download(s) failed", failed)
	case canceled > 0:
		return fmt.Errorf("%d download(s) canceled", canceled)
	}
	return nil
}

func (m *Manager) idleLocked() bool {
	for _, it := range m.items {
		if !it.state.Terminal() {
			return false
		}
	}
	return true
}

// Pause stops a download without failing it. A queued download is held back
// instead, so the UI's pause key means the same thing wherever it is pressed.
func (m *Manager) Pause(id ID) error {
	m.mu.Lock()
	it, ok := m.items[id]
	if !ok {
		m.mu.Unlock()
		return ErrNoSuchDownload
	}
	switch it.state {
	case Running:
		d := it.d
		m.mu.Unlock()
		// The item goroutine records the Paused state when Run returns; doing it
		// here would race with a download that finished a microsecond earlier.
		return d.Pause()
	case Queued:
		it.state = Paused
		m.mu.Unlock()
		m.cond.Broadcast()
		return nil
	default:
		m.mu.Unlock()
		return ErrNotRunning
	}
}

// Resume returns a paused download to the queue. It does not start immediately:
// it takes its turn behind whatever is already waiting for a slot.
func (m *Manager) Resume(id ID) error {
	m.mu.Lock()
	it, ok := m.items[id]
	if !ok {
		m.mu.Unlock()
		return ErrNoSuchDownload
	}
	if it.state != Paused {
		m.mu.Unlock()
		return fmt.Errorf("download %d is %s, not paused", id, it.state)
	}
	it.state = Queued
	m.mu.Unlock()

	m.cond.Broadcast()
	return nil
}

// Retry returns a settled download to the queue. It accepts Failed, Canceled,
// and Done — all three leave a download that a fresh attempt can do something
// with, and the engine treats them identically because Run is re-runnable and
// picks up whatever the sidecar carries.
//
// Retrying a Done download forks its filename. A completed download has no
// sidecar, so UniquePath sees the finished file and returns "name (1).ext"
// rather than continuing into it. That is the safe behaviour — it cannot destroy
// a good file — but callers should say so rather than let it surprise anyone.
func (m *Manager) Retry(id ID) error {
	m.mu.Lock()
	it, ok := m.items[id]
	if !ok {
		m.mu.Unlock()
		return ErrNoSuchDownload
	}
	if !it.state.Terminal() {
		state := it.state
		m.mu.Unlock()
		return fmt.Errorf("download %d is %s, not settled", id, state)
	}

	it.state, it.err = Queued, nil
	// canceled is sticky. Leaving it set would have the item goroutine mark this
	// download Canceled again the instant its next attempt finished, so a retried
	// download would look like it had been cancelled the moment it succeeded.
	it.canceled = false
	m.mu.Unlock()

	m.cond.Broadcast()
	return nil
}

// Cancel stops a download for good. Unlike Pause it is terminal, and it leaves
// the sidecar on disk — a cancelled download is still resumable by a later run,
// it just is not this Manager's business any more.
func (m *Manager) Cancel(id ID) error {
	m.mu.Lock()
	it, ok := m.items[id]
	if !ok {
		m.mu.Unlock()
		return ErrNoSuchDownload
	}
	if it.state.Terminal() {
		m.mu.Unlock()
		return nil // already settled
	}

	it.canceled = true
	if it.state == Running {
		cancel := it.cancel
		m.mu.Unlock()
		if cancel != nil {
			cancel() // the item goroutine records the Canceled state
		}
		return nil
	}

	it.state, it.err = Canceled, nil
	m.mu.Unlock()

	m.cond.Broadcast()
	return nil
}

// ItemSnapshot is one row of the queue, in the same polled-not-pushed spirit as
// Download.Snapshot.
type ItemSnapshot struct {
	ID       ID
	URL      string // as supplied; Target.URL is the resolved one
	State    State
	Err      error
	Target   Target
	Path     string
	Progress Snapshot
}

// Snapshot reports the whole queue in insertion order.
func (m *Manager) Snapshot() []ItemSnapshot {
	m.mu.Lock()
	rows := make([]ItemSnapshot, 0, len(m.order))
	type pending struct {
		row ItemSnapshot
		d   *Download
	}
	all := make([]pending, 0, len(m.order))
	for _, id := range m.order {
		it := m.items[id]
		if it == nil {
			continue
		}
		all = append(all, pending{
			row: ItemSnapshot{ID: it.id, URL: it.url, State: it.state, Err: it.err},
			d:   it.d,
		})
	}
	m.mu.Unlock()

	// Read each Download outside the queue lock: its own accessors take their own
	// lock, and holding both would tie the render loop to the transfer path.
	for _, p := range all {
		p.row.Target, p.row.Path = p.d.Info()
		p.row.Progress = p.d.Snapshot()
		rows = append(rows, p.row)
	}
	return rows
}
