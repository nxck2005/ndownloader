package ui

import (
	"strings"
	"testing"
	"time"

	tea "github.com/charmbracelet/bubbletea"

	"github.com/nxck2005/ndownloader/internal/download"
)

// The whole point of the key map: which engine call a key makes depends on the
// state of the selected row, and getting that mapping backwards is invisible
// until someone presses the key on a real download.
func TestKeyActionPerState(t *testing.T) {
	cases := []struct {
		name     string
		state    download.State
		key      string
		wantCall string // "" means the key must not reach the engine
		wantSays string
	}{
		{"space pauses a running download", download.Running, " ", verbPause, "paused"},
		{"space pauses a queued download", download.Queued, " ", verbPause, "paused"},
		{"space resumes a paused download", download.Paused, " ", verbResume, "resumed"},
		{"space does nothing to a finished one", download.Done, " ", "", "nothing to pause"},
		{"p is the same as space", download.Running, "p", verbPause, "paused"},

		{"c cancels a running download", download.Running, "c", verbCancel, "canceled"},
		{"c refuses an already settled one", download.Canceled, "c", "", "already"},

		{"r retries a failure", download.Failed, "r", verbRetry, "retrying"},
		{"r retries a cancellation", download.Canceled, "r", verbRetry, "retrying"},
		{"r re-downloads a finished file", download.Done, "r", verbRetry, "re-downloading"},
		{"r refuses a running download", download.Running, "r", "", "cannot retry"},
	}

	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			m, q := testModel(row(1, c.state, 100, 1000))
			m, _ = run(m, c.key)

			if c.wantCall == "" {
				if len(q.log) != 0 {
					t.Errorf("key %q on a %s download called %v, want no engine call",
						c.key, c.state, q.verbs())
				}
			} else {
				if len(q.log) != 1 || q.log[0].verb != c.wantCall {
					t.Errorf("key %q on a %s download called %v, want [%s]",
						c.key, c.state, q.verbs(), c.wantCall)
				}
			}
			if !strings.Contains(m.status, c.wantSays) {
				t.Errorf("status = %q, want it to mention %q", m.status, c.wantSays)
			}
		})
	}
}

// The engine's error return is the only signal it gives that a key press was
// refused. If it is dropped, the UI looks like it ignored the key.
func TestRejectedActionSurfacesInStatus(t *testing.T) {
	m, q := testModel(row(1, download.Running, 100, 1000))
	q.errs[call{verbPause, 1}] = download.ErrNotResumable

	m, _ = run(m, " ")

	if !m.statusErr {
		t.Error("a refused action was not flagged as an error")
	}
	if !strings.Contains(m.status, "does not support ranges") {
		t.Errorf("status = %q, want the ErrNotResumable explanation", m.status)
	}
	if !strings.Contains(m.status, "cancel instead") {
		t.Errorf("status = %q, want it to say what to do instead", m.status)
	}
}

func TestRefusalMessagesAreSpecific(t *testing.T) {
	cases := []struct {
		err  error
		want string
	}{
		{download.ErrNotResumable, "does not support ranges"},
		{download.ErrNotRunning, "still resolving"},
		{download.ErrNoSuchDownload, "no longer in the queue"},
	}
	for _, c := range cases {
		got := refusal(actionMsg{verb: verbPause, name: "x.bin", err: c.err})
		if !strings.Contains(got, c.want) {
			t.Errorf("refusal(%v) = %q, want it to mention %q", c.err, got, c.want)
		}
	}
}

// Asserting the visible ID set, not just the cursor: an off-by-one in the slice
// bounds moves the window without moving the cursor, and looks plausible.
func TestCursorBoundsAndScrolling(t *testing.T) {
	rows := make([]download.ItemSnapshot, 10)
	for i := range rows {
		rows[i] = row(download.ID(i+1), download.Running, 0, 1000)
	}

	newAt := func(height int) model {
		m, _ := testModel(rows...)
		m.height = height
		m.clamp()
		return m
	}

	t.Run("up at the top is a no-op", func(t *testing.T) {
		m := newAt(24)
		m, _ = run(m, "up")
		if m.cursor != 0 || m.top != 0 {
			t.Errorf("cursor=%d top=%d, want 0/0", m.cursor, m.top)
		}
	})

	t.Run("down at the bottom is a no-op", func(t *testing.T) {
		m := newAt(24)
		m, _ = run(m, "G")
		before := m.cursor
		m, _ = run(m, "down")
		if m.cursor != before {
			t.Errorf("cursor moved past the last row: %d then %d", before, m.cursor)
		}
		if m.cursor != len(rows)-1 {
			t.Errorf("cursor = %d, want %d", m.cursor, len(rows)-1)
		}
	})

	t.Run("crossing the bottom edge scrolls by exactly one", func(t *testing.T) {
		// chromeTop+chromeBottom is 5, so height 10 leaves 5 list rows.
		m := newAt(10)
		h := m.listHeight()
		for i := 0; i < h; i++ { // step onto the first row past the window
			m, _ = run(m, "down")
		}
		if m.top != 1 {
			t.Errorf("top = %d, want 1 after crossing the edge by one row", m.top)
		}
		if want := m.top + h - 1; m.cursor != want {
			t.Errorf("cursor = %d, want %d (the last visible row)", m.cursor, want)
		}
		if got := visibleIDs(m); got[len(got)-1] != download.ID(h+1) {
			t.Errorf("last visible id = %d, want %d", got[len(got)-1], h+1)
		}
	})

	t.Run("G shows the final window", func(t *testing.T) {
		m := newAt(10)
		m, _ = run(m, "G")
		h := m.listHeight()
		if want := len(rows) - h; m.top != want {
			t.Errorf("top = %d, want %d", m.top, want)
		}
		ids := visibleIDs(m)
		if ids[len(ids)-1] != download.ID(len(rows)) {
			t.Errorf("last visible id = %d, want %d", ids[len(ids)-1], len(rows))
		}
	})
}

// clamp has to run on resize as well as on a key. Calling it only from the key
// handler leaves the window stranded, with blank space under the last row.
func TestResizeReclampsTheWindow(t *testing.T) {
	rows := make([]download.ItemSnapshot, 20)
	for i := range rows {
		rows[i] = row(download.ID(i+1), download.Running, 0, 1000)
	}
	m, _ := testModel(rows...)
	m.height = 10
	m.clamp()
	m, _ = run(m, "G") // scrolled to the bottom of a short terminal
	if m.top == 0 {
		t.Fatal("setup failed: the list is not scrolled")
	}

	next, _ := m.Update(tea.WindowSizeMsg{Width: 100, Height: 40})
	m = next.(model)

	// The whole queue now fits, so there must be nothing above the first row.
	if m.top != 0 {
		t.Errorf("top = %d after growing the terminal, want 0 (blank space below the last row)", m.top)
	}
	if m.cursor != len(rows)-1 {
		t.Errorf("cursor = %d, want it left alone at %d", m.cursor, len(rows)-1)
	}
}

// A queue that shrinks under the cursor moves it just as surely as an arrow key.
func TestSnapshotShrinkClampsAndPrunes(t *testing.T) {
	rows := make([]download.ItemSnapshot, 5)
	for i := range rows {
		rows[i] = row(download.ID(i+1), download.Running, 100, 1000, 10, 20)
	}
	m, _ := testModel(rows...)
	m, _ = run(m, "G")
	if m.cursor != 4 {
		t.Fatalf("setup: cursor = %d, want 4", m.cursor)
	}

	m.fold(snapshotMsg{rows: rows[:2], at: time.Now()})

	if m.cursor != 1 {
		t.Errorf("cursor = %d after the queue shrank to 2, want 1", m.cursor)
	}
	if len(m.rates) != 2 {
		t.Errorf("kept %d rate smoothers for 2 downloads; bookkeeping leaks", len(m.rates))
	}
	if len(m.wrates) != 4 {
		t.Errorf("kept %d worker smoothers for 2 downloads of 2 workers, want 4", len(m.wrates))
	}
}

// The status line clears itself against the poll clock. Expiring on a timer
// instead would need a sequence number so an old timer could not wipe a newer
// message; expiring here cannot have that bug at all.
func TestStatusExpiresAgainstThePollClock(t *testing.T) {
	m, _ := testModel(row(1, download.Done, 1000, 1000))

	next, _ := m.Update(actionMsg{verb: verbCancel, name: "a"})
	m = next.(model)
	if m.status == "" {
		t.Fatal("status was not set")
	}

	// A poll well inside the status lifetime leaves it alone.
	m.fold(snapshotMsg{rows: m.rows, at: m.statusAt.Add(statusLife / 2)})
	if m.status == "" {
		t.Error("status cleared before its lifetime elapsed")
	}

	// A later one clears it.
	m.fold(snapshotMsg{rows: m.rows, at: m.statusAt.Add(statusLife + time.Second)})
	if m.status != "" {
		t.Errorf("status = %q, want it cleared after %s", m.status, statusLife)
	}
}

// A newer message restarts the clock, so it is never cut short by how long its
// predecessor had already been on screen.
func TestNewStatusRestartsItsLifetime(t *testing.T) {
	m, _ := testModel(row(1, download.Done, 1000, 1000))

	next, _ := m.Update(actionMsg{verb: verbCancel, name: "old"})
	m = next.(model)
	m.statusAt = time.Now().Add(-statusLife) // as if it had been up for its whole life

	next, _ = m.Update(actionMsg{verb: verbRetry, name: "new", from: download.Canceled})
	m = next.(model)
	want := m.status

	m.fold(snapshotMsg{rows: m.rows, at: time.Now().Add(statusLife / 2)})
	if m.status != want {
		t.Errorf("status = %q, want the newer message %q to keep its full lifetime", m.status, want)
	}
}

// Pause on a running download is asynchronous: Manager.Pause returns at once but
// the state only changes when Run returns. Without masking, the row keeps saying
// "running", the user presses space again, and the second press is refused.
func TestPendingActionMasksTheStaleState(t *testing.T) {
	m, _ := testModel(row(1, download.Running, 100, 1000))
	next, _ := m.Update(key(" "))
	m = next.(model)

	if _, ok := m.pending[1]; !ok {
		t.Fatal("no pending action recorded for the pause")
	}
	if got := m.row(m.rows[0], true); !strings.Contains(got, "pausing") {
		t.Errorf("row = %q, want it to show the pause in flight", got)
	}

	// The snapshot still reports Running: the action has not landed yet.
	m.fold(snapshotMsg{rows: []download.ItemSnapshot{row(1, download.Running, 120, 1000)}, at: time.Now()})
	if _, ok := m.pending[1]; !ok {
		t.Error("pending cleared before the state actually changed")
	}

	// Now it lands.
	m.fold(snapshotMsg{rows: []download.ItemSnapshot{row(1, download.Paused, 120, 1000)}, at: time.Now()})
	if _, ok := m.pending[1]; ok {
		t.Error("pending survived the state change it was waiting for")
	}
}

// A pending action that never lands must not wedge the row forever.
func TestPendingActionExpires(t *testing.T) {
	m, _ := testModel(row(1, download.Running, 100, 1000))
	next, _ := m.Update(key(" "))
	m = next.(model)

	m.fold(snapshotMsg{
		rows: []download.ItemSnapshot{row(1, download.Running, 100, 1000)},
		at:   time.Now().Add(pendingLife + time.Second),
	})
	if _, ok := m.pending[1]; ok {
		t.Error("a pending action that never landed was not expired")
	}
}

// Decision: finishing the queue does not quit. The model must keep polling.
func TestQueueCompletionDoesNotQuit(t *testing.T) {
	m, _ := testModel(row(1, download.Done, 1000, 1000), row(2, download.Failed, 0, 1000))

	next, cmd := m.Update(snapshotMsg{rows: m.rows, at: time.Now()})
	m = next.(model)

	if cmd == nil {
		t.Fatal("polling stopped once the queue settled")
	}
	if msg := cmd(); msg == nil {
		t.Fatal("the re-armed poll produced no message")
	}
	if !m.allSettled() {
		t.Error("allSettled = false on an all-terminal queue")
	}
	if !strings.Contains(m.header(), "all done") {
		t.Errorf("header = %q, want it to say the queue is finished", m.header())
	}
}

func TestBulkActionsSkipInapplicableRows(t *testing.T) {
	m, q := testModel(
		row(1, download.Running, 100, 1000),
		row(2, download.Paused, 200, 1000),
		row(3, download.Done, 1000, 1000),
	)

	m, _ = run(m, "P") // pause all
	if len(q.log) != 1 || q.log[0].id != 1 {
		t.Errorf("pause-all called %v, want only the running download", q.log)
	}
	if !strings.Contains(m.status, "paused 1") {
		t.Errorf("status = %q, want a count", m.status)
	}

	q.log = nil
	m, _ = run(m, "S") // start all
	if len(q.log) != 1 || q.log[0].id != 2 {
		t.Errorf("start-all called %v, want only the paused download", q.log)
	}
}

func TestBulkActionReportsRefusals(t *testing.T) {
	m, q := testModel(
		row(1, download.Running, 100, 1000),
		row(2, download.Running, 100, 1000),
	)
	q.errs[call{verbPause, 2}] = download.ErrNotResumable

	m, _ = run(m, "P")
	if !strings.Contains(m.status, "1") || !strings.Contains(m.status, "refused") {
		t.Errorf("status = %q, want it to report the refusal", m.status)
	}
}

func TestKeysOnAnEmptyQueueDoNothing(t *testing.T) {
	m, q := testModel()
	for _, k := range []string{" ", "c", "r", "up", "down", "G", "g", "enter", "P", "S"} {
		var msg tea.Msg
		m, msg = run(m, k)
		_ = msg
	}
	if len(q.log) != 0 {
		t.Errorf("an empty queue reached the engine: %v", q.verbs())
	}
	if m.cursor != 0 || m.top != 0 {
		t.Errorf("cursor=%d top=%d on an empty queue, want 0/0", m.cursor, m.top)
	}
}

func TestQuitKeys(t *testing.T) {
	for _, k := range []string{"q"} {
		m, _ := testModel(row(1, download.Running, 0, 100))
		_, cmd := m.Update(key(k))
		if cmd == nil {
			t.Fatalf("key %q returned no command, want tea.Quit", k)
		}
		if msg := cmd(); msg == nil {
			t.Fatalf("key %q did not produce a quit message", k)
		}
	}
	m, _ := testModel(row(1, download.Running, 0, 100))
	_, cmd := m.Update(tea.KeyMsg{Type: tea.KeyCtrlC})
	if cmd == nil {
		t.Fatal("ctrl-c returned no command; in raw mode it is the only interrupt we get")
	}
}

func visibleIDs(m model) []download.ID {
	h := m.listHeight()
	end := min(len(m.rows), m.top+h)
	out := []download.ID{}
	for i := m.top; i < end; i++ {
		out = append(out, m.rows[i].ID)
	}
	return out
}
