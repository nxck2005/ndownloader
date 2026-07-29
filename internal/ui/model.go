package ui

import (
	"errors"
	"fmt"
	"time"

	tea "github.com/charmbracelet/bubbletea"

	"github.com/nxck2005/ndownloader/internal/download"
)

// queue is the slice of *download.Manager the TUI actually uses. Depending on an
// interface rather than the concrete type is what makes Update testable: the
// whole model can be driven against a stub, with no servers, no sockets and no
// terminal.
type queue interface {
	Snapshot() []download.ItemSnapshot
	Pause(download.ID) error
	Resume(download.ID) error
	Cancel(download.ID) error
	Retry(download.ID) error
}

var _ queue = (*download.Manager)(nil)

const (
	verbPause  = "pause"
	verbResume = "resume"
	verbCancel = "cancel"
	verbRetry  = "retry"
)

const (
	// statusLife is how long a status line survives before it expires.
	statusLife = 4 * time.Second
	// pendingLife bounds how long a row may claim to be "pausing…" when the
	// action never landed, so a lost action cannot wedge the row forever.
	pendingLife = 5 * time.Second
)

type (
	// snapshotMsg carries a poll. The Snapshot call happens in the command, not
	// in Update — see pollCmd.
	snapshotMsg struct {
		rows []download.ItemSnapshot
		at   time.Time
	}
	// actionMsg is the result of one key-triggered mutation. It carries the state
	// the row was in when the key was pressed, because the outcome reads
	// differently depending on it — retrying a Done download forks the filename.
	actionMsg struct {
		verb string
		name string
		from download.State
		err  error
	}
	bulkMsg struct {
		verb          string
		done, refused int
	}
)

// gerund is what a verb looks like while it is still in flight.
var gerund = map[string]string{
	verbPause:  "pausing",
	verbResume: "resuming",
	verbCancel: "canceling",
	verbRetry:  "retrying",
}

// pendingAction records a mutation whose effect has not reached a snapshot yet.
// Manager.Pause on a running download returns immediately but the state only
// changes when Run returns, which can be hundreds of milliseconds later. Without
// this the row keeps reading "running", the user presses space again, and the
// second press is refused with ErrNotRunning.
type pendingAction struct {
	verb string
	from download.State
	at   time.Time
}

type workerKey struct {
	id download.ID
	w  int
}

type model struct {
	q        queue
	interval time.Duration
	styles   styles

	rows []download.ItemSnapshot
	at   time.Time

	cursor   int
	top      int // index of the first visible row
	expanded bool

	width, height int
	ready         bool // a WindowSizeMsg has landed

	// Smoothed rates, owned exclusively by Update. Never read from a command
	// goroutine: these are maps, so a command closure would alias them.
	rates   map[download.ID]*rate
	speeds  map[download.ID]float64
	wrates  map[workerKey]*rate
	wspeeds map[download.ID][]float64

	pending map[download.ID]pendingAction

	status    string
	statusErr bool
	statusAt  time.Time
}

func newModel(q queue, st styles, interval time.Duration) model {
	return model{
		q:        q,
		interval: interval,
		styles:   st,
		rates:    map[download.ID]*rate{},
		speeds:   map[download.ID]float64{},
		wrates:   map[workerKey]*rate{},
		wspeeds:  map[download.ID][]float64{},
		pending:  map[download.ID]pendingAction{},
	}
}

func (m model) Init() tea.Cmd { return pollCmd(m.q, m.interval) }

// pollCmd is deliberately a free function taking the interface, not a method.
// A method with a value receiver still closes over the model's maps — they are
// reference types — so the command goroutine would alias m.rates while Update
// mutates it. Passing only the queue and the interval makes that race
// structurally impossible rather than merely avoided.
//
// tea.Tick rather than tea.Every: Tick is one-shot and re-armed on receipt, so a
// slow poll delays the next one instead of building a backlog. It is re-armed
// from the snapshotMsg branch and nowhere else, so exactly one poll is ever in
// flight.
func pollCmd(q queue, d time.Duration) tea.Cmd {
	return tea.Tick(d, func(t time.Time) tea.Msg {
		return snapshotMsg{rows: q.Snapshot(), at: t}
	})
}

func actionCmd(q queue, verb string, id download.ID, name string, from download.State) tea.Cmd {
	return func() tea.Msg {
		var err error
		switch verb {
		case verbPause:
			err = q.Pause(id)
		case verbResume:
			err = q.Resume(id)
		case verbCancel:
			err = q.Cancel(id)
		case verbRetry:
			err = q.Retry(id)
		}
		return actionMsg{verb: verb, name: name, from: from, err: err}
	}
}

func bulkCmd(q queue, verb string, ids []download.ID) tea.Cmd {
	return func() tea.Msg {
		msg := bulkMsg{verb: verb}
		for _, id := range ids {
			var err error
			if verb == verbPause {
				err = q.Pause(id)
			} else {
				err = q.Resume(id)
			}
			if err == nil {
				msg.done++
			} else {
				msg.refused++
			}
		}
		return msg
	}
}

func (m model) Update(msg tea.Msg) (tea.Model, tea.Cmd) {
	switch msg := msg.(type) {
	case tea.WindowSizeMsg:
		m.width, m.height, m.ready = msg.Width, msg.Height, true
		m.clamp()
		return m, nil

	case snapshotMsg:
		m.fold(msg)
		return m, pollCmd(m.q, m.interval)

	case actionMsg:
		text, bad := actionStatus(msg)
		return m.withStatus(text, bad)

	case bulkMsg:
		return m.withStatus(bulkStatus(msg), msg.refused > 0 && msg.done == 0)

	case tea.KeyMsg:
		return m.onKey(msg)
	}
	return m, nil
}

// fold advances the rate smoothers and reconciles bookkeeping against a new
// poll. It is the only place rates move.
func (m *model) fold(msg snapshotMsg) {
	m.rows, m.at = msg.rows, msg.at

	if m.status != "" && msg.at.Sub(m.statusAt) > statusLife {
		m.status, m.statusErr = "", false
	}

	live := make(map[download.ID]bool, len(msg.rows))
	for _, row := range msg.rows {
		live[row.ID] = true

		r := m.rates[row.ID]
		if r == nil {
			r = &rate{}
			m.rates[row.ID] = r
		}
		m.speeds[row.ID] = r.sample(row.Progress.Done, msg.at)

		ws := m.wspeeds[row.ID]
		if len(ws) != len(row.Progress.Workers) {
			ws = make([]float64, len(row.Progress.Workers))
		}
		for i, n := range row.Progress.Workers {
			k := workerKey{row.ID, i}
			wr := m.wrates[k]
			if wr == nil {
				wr = &rate{}
				m.wrates[k] = wr
			}
			ws[i] = wr.sample(n, msg.at)
		}
		m.wspeeds[row.ID] = ws

		// A pending action is satisfied the moment the state moves off what it
		// was when the key was pressed.
		if p, ok := m.pending[row.ID]; ok {
			if row.State != p.from || msg.at.Sub(p.at) > pendingLife {
				delete(m.pending, row.ID)
			}
		}
	}

	// Drop bookkeeping for downloads that left the queue. Nothing removes items
	// today, but pruning here means the TUI does not leak when Manager.Remove
	// arrives (PLAN.md known gap 3).
	for id := range m.rates {
		if !live[id] {
			delete(m.rates, id)
			delete(m.speeds, id)
			delete(m.wspeeds, id)
			delete(m.pending, id)
		}
	}
	for k := range m.wrates {
		if !live[k.id] {
			delete(m.wrates, k)
		}
	}

	m.clamp()
}

// clamp keeps the cursor inside the queue and the viewport around the cursor.
// It is called from the key handler, the resize handler, and every poll — a
// shrinking queue moves the cursor just as surely as an arrow key does.
func (m *model) clamp() {
	if len(m.rows) == 0 {
		m.cursor, m.top = 0, 0
		return
	}
	m.cursor = clamp(m.cursor, 0, len(m.rows)-1)

	h := m.listHeight()
	if m.cursor < m.top {
		m.top = m.cursor
	}
	if m.cursor >= m.top+h {
		m.top = m.cursor - h + 1
	}
	// Never leave blank space below the last row, which is what a grow or a
	// shrink would otherwise produce.
	if maxTop := len(m.rows) - h; m.top > maxTop {
		m.top = maxTop
	}
	if m.top < 0 {
		m.top = 0
	}
}

func (m model) selected() (download.ItemSnapshot, bool) {
	if m.cursor < 0 || m.cursor >= len(m.rows) {
		return download.ItemSnapshot{}, false
	}
	return m.rows[m.cursor], true
}

// withStatus posts a message to the status line. Expiry is handled in fold
// against the poll's own timestamp rather than by arming a timer: a timer would
// need a sequence number so that an old one could not wipe a newer message, and
// the poll is already running at 100ms. No timer, no stale-timer bug to guard.
func (m model) withStatus(text string, bad bool) (tea.Model, tea.Cmd) {
	if text == "" {
		return m, nil
	}
	m.status, m.statusErr, m.statusAt = text, bad, time.Now()
	return m, nil
}

func (m *model) markPending(row download.ItemSnapshot, verb string) {
	m.pending[row.ID] = pendingAction{verb: verb, from: row.State, at: time.Now()}
}

func actionStatus(msg actionMsg) (string, bool) {
	if msg.err != nil {
		return refusal(msg), true
	}
	switch msg.verb {
	case verbPause:
		return "paused " + msg.name, false
	case verbResume:
		return "resumed " + msg.name, false
	case verbCancel:
		return "canceled " + msg.name, false
	case verbRetry:
		if msg.from == download.Done {
			// UniquePath cannot recognise a finished file as one to continue, so
			// this writes a second copy rather than overwriting a good one.
			return "re-downloading " + msg.name + " — the finished file is kept, this writes a new one", false
		}
		return "retrying " + msg.name, false
	}
	return "", false
}

// refusal turns an engine error into something a person can act on. The engine's
// return value is the only signal it gives, so this is where a rejected key
// press becomes visible instead of looking like the UI ignored it.
func refusal(msg actionMsg) string {
	switch {
	case errors.Is(msg.err, download.ErrNotResumable):
		return "cannot pause " + msg.name + ": this server does not support ranges — cancel instead"
	case errors.Is(msg.err, download.ErrNotRunning):
		return "nothing to " + msg.verb + " yet: " + msg.name + " is still resolving its URL"
	case errors.Is(msg.err, download.ErrNoSuchDownload):
		return "that download is no longer in the queue"
	}
	return msg.err.Error()
}

func bulkStatus(msg bulkMsg) string {
	verb := map[string]string{verbPause: "paused", verbResume: "resumed"}[msg.verb]
	switch {
	case msg.done == 0 && msg.refused == 0:
		return "nothing to " + msg.verb
	case msg.refused == 0:
		return fmt.Sprintf("%s %d", verb, msg.done)
	case msg.done == 0:
		return fmt.Sprintf("could not %s any of %d", msg.verb, msg.refused)
	}
	return fmt.Sprintf("%s %d, %d refused", verb, msg.done, msg.refused)
}
