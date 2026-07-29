package ui

import (
	"strings"
	"testing"
	"time"

	"github.com/charmbracelet/lipgloss"

	"github.com/nxck2005/ndownloader/internal/download"
)

// A frame that is taller or wider than the terminal wraps inside the alt screen
// and shifts every row below it, so the whole view goes subtly wrong rather than
// obviously wrong.
func TestViewFitsTheTerminalExactly(t *testing.T) {
	sizes := []struct{ w, h int }{
		{100, 24}, {80, 10}, {40, 8}, {200, 50}, {30, 6},
	}
	rows := make([]download.ItemSnapshot, 12)
	for i := range rows {
		rows[i] = row(download.ID(i+1), download.Running, int64(i)*1000, 10000, 100, 200, 300)
	}

	for _, sz := range sizes {
		for _, expanded := range []bool{false, true} {
			m, _ := testModel(rows...)
			m.width, m.height, m.expanded = sz.w, sz.h, expanded
			m.clamp()

			out := m.View()
			lines := strings.Split(out, "\n")
			if len(lines) != sz.h {
				t.Errorf("%dx%d expanded=%v: %d lines, want %d",
					sz.w, sz.h, expanded, len(lines), sz.h)
			}
			for i, l := range lines {
				// lipgloss.Width, not len: len counts escape bytes and would pass
				// a line that actually overflows.
				if w := lipgloss.Width(l); w > sz.w {
					t.Errorf("%dx%d expanded=%v: line %d is %d cells wide, want <= %d: %q",
						sz.w, sz.h, expanded, i, w, sz.w, l)
				}
			}
		}
	}
}

// Nothing may be conveyed by colour alone: under NO_COLOR, TERM=dumb, or a
// redirected stdout the profile degrades and every style silently disappears.
func TestViewIsReadableWithoutColour(t *testing.T) {
	states := map[download.State]string{
		download.Queued:   "queued",
		download.Running:  "%",
		download.Paused:   "paused",
		download.Done:     "done",
		download.Failed:   "failed",
		download.Canceled: "canceled",
	}
	for state, want := range states {
		m, _ := testModel(row(1, state, 500, 1000))
		got := m.row(m.rows[0], false)
		if !strings.Contains(got, want) {
			t.Errorf("a %s row renders as %q, want it to contain %q in plain text",
				state, got, want)
		}
	}

	// And the selection is marked, not merely styled.
	m, _ := testModel(row(1, download.Running, 500, 1000), row(2, download.Running, 0, 1000))
	if sel := m.row(m.rows[0], true); !strings.Contains(sel, "▸") {
		t.Errorf("selected row = %q, want a marker that survives a lost colour profile", sel)
	}
	if un := m.row(m.rows[1], false); strings.Contains(un, "▸") {
		t.Errorf("unselected row = %q, want no marker", un)
	}
}

func TestStatusLineMarksErrorsInText(t *testing.T) {
	m, _ := testModel(row(1, download.Running, 0, 1000))

	next, _ := m.Update(actionMsg{verb: verbPause, name: "a.bin", err: download.ErrNotResumable})
	m = next.(model)
	if got := m.statusLine(); !strings.HasPrefix(strings.TrimSpace(got), "!") {
		t.Errorf("error status = %q, want a textual marker as well as a colour", got)
	}

	next, _ = m.Update(actionMsg{verb: verbPause, name: "a.bin"})
	m = next.(model)
	if got := m.statusLine(); strings.HasPrefix(strings.TrimSpace(got), "!") {
		t.Errorf("success status = %q, want no error marker", got)
	}
}

// The share bars are the part most likely to be misread as progress, so the
// caption has to disclaim it and the pane has to show every worker's bytes.
func TestDetailPaneCaptionsSharesHonestly(t *testing.T) {
	m, _ := testModel(row(1, download.Running, 600, 1000, 300, 200, 100))
	m.expanded = true
	m.clamp()

	pane := strings.Join(m.detail(), "\n")
	if !strings.Contains(pane, "share") {
		t.Errorf("detail pane = %q, want the word 'share'", pane)
	}
	if !strings.Contains(pane, "not to completion") {
		t.Error("detail pane does not disclaim that the bars are not progress")
	}
	if strings.Contains(pane, "%") {
		t.Error("detail pane shows a percentage against a denominator that does not exist")
	}
	for _, w := range []string{"w0", "w1", "w2"} {
		if !strings.Contains(pane, w) {
			t.Errorf("detail pane = %q, want a line for %s", pane, w)
		}
	}
}

// A single-stream download has one connection, so a per-worker breakdown would
// be fiction.
func TestDetailPaneOnASingleStreamDownload(t *testing.T) {
	r := row(1, download.Running, 500, -1)
	r.Target.Resumable = false
	r.Progress.Total = -1
	r.Progress.Workers = []int64{500}

	m, _ := testModel(r)
	m.expanded = true
	m.clamp()

	pane := strings.Join(m.detail(), "\n")
	if !strings.Contains(pane, "single stream") {
		t.Errorf("detail pane = %q, want it to say the download is a single stream", pane)
	}
	if strings.Contains(pane, "w0") {
		t.Error("detail pane invented a per-worker breakdown for a single stream")
	}
}

// Total is -1 for a single stream and 0 for an empty file. Neither may reach the
// bar math, and neither may produce a percentage or an ETA.
func TestRowWithoutAKnownTotal(t *testing.T) {
	for _, total := range []int64{-1, 0} {
		r := row(1, download.Running, 4096, total)
		r.Progress.Total = total
		r.Target.Resumable = false

		m, _ := testModel(r)
		got := m.row(m.rows[0], false)

		if strings.Contains(got, "%") {
			t.Errorf("total=%d renders %q, want no percentage", total, got)
		}
		if strings.Contains(got, "eta") {
			t.Errorf("total=%d renders %q, want no ETA", total, got)
		}
		if !strings.Contains(got, "downloaded") {
			t.Errorf("total=%d renders %q, want a plain byte count", total, got)
		}
	}
}

func TestViewBeforeTheFirstResize(t *testing.T) {
	m, _ := testModel(row(1, download.Running, 0, 100))
	m.ready = false
	if got := m.View(); got == "" {
		t.Error("View returned nothing before the first WindowSizeMsg")
	}
}

func TestViewOnATinyTerminal(t *testing.T) {
	m, _ := testModel(row(1, download.Running, 0, 100))
	for _, sz := range []struct{ w, h int }{{10, 2}, {80, 1}, {5, 40}} {
		m.width, m.height = sz.w, sz.h
		m.clamp()
		if got := m.View(); strings.Count(got, "\n") > sz.h {
			t.Errorf("%dx%d produced more lines than it has room for", sz.w, sz.h)
		}
	}
}

// A long non-ASCII name cut mid-rune puts a replacement character on screen.
func TestViewTruncatesNamesByRune(t *testing.T) {
	r := row(1, download.Running, 0, 1000)
	r.Path = "/tmp/" + strings.Repeat("é", 120)

	m, _ := testModel(r)
	m.width = 60
	m.clamp()

	if got := m.View(); strings.ContainsRune(got, '�') {
		t.Error("View cut a rune in half")
	}
}

func TestHeaderCountsEveryState(t *testing.T) {
	m, _ := testModel(
		row(1, download.Running, 0, 100),
		row(2, download.Running, 0, 100),
		row(3, download.Queued, 0, 100),
		row(4, download.Done, 100, 100),
		row(5, download.Failed, 0, 100),
	)
	h := m.header()
	for _, want := range []string{"2 running", "1 queued", "1 done", "1 failed"} {
		if !strings.Contains(h, want) {
			t.Errorf("header = %q, want it to contain %q", h, want)
		}
	}
	if strings.Contains(h, "paused") {
		t.Errorf("header = %q, want no mention of states with no rows", h)
	}
}

// A finished download's smoothed rate decays towards zero, so counting it would
// drag the queue total down for as long as the TUI stays open.
func TestHeaderRateCountsOnlyRunningDownloads(t *testing.T) {
	m, _ := testModel(
		row(1, download.Running, 0, 1000),
		row(2, download.Done, 1000, 1000),
	)
	m.speeds[1] = 1024 * 1024
	m.speeds[2] = 999 * 1024 * 1024

	if h := m.header(); !strings.Contains(h, "1.0 MiB/s") {
		t.Errorf("header = %q, want only the running download's rate", h)
	}
}

func TestViewDoesNotPanicOnAnEmptyQueue(t *testing.T) {
	m, _ := testModel()
	m.expanded = true
	if got := m.View(); !strings.Contains(got, "empty queue") {
		t.Errorf("View = %q, want it to say the queue is empty", got)
	}
}

func TestDetailPaneNeverSqueezesTheListAway(t *testing.T) {
	rows := make([]download.ItemSnapshot, 6)
	for i := range rows {
		rows[i] = row(download.ID(i+1), download.Running, 0, 1000,
			1, 2, 3, 4, 5, 6, 7, 8)
	}
	m, _ := testModel(rows...)
	m.height, m.expanded = 14, true
	m.clamp()

	if h := m.listHeight(); h < 1 {
		t.Fatalf("listHeight = %d with the detail pane open", h)
	}
	if len(m.list()) == 0 {
		t.Error("the detail pane squeezed the list to nothing")
	}
	if lines := strings.Split(m.View(), "\n"); len(lines) != m.height {
		t.Errorf("View emitted %d lines, want %d", len(lines), m.height)
	}
}

func TestPollCmdSnapshotsOffTheUpdateGoroutine(t *testing.T) {
	q := &stubQueue{rows: []download.ItemSnapshot{row(1, download.Running, 0, 100)}}
	cmd := pollCmd(q, time.Millisecond)
	msg, ok := cmd().(snapshotMsg)
	if !ok {
		t.Fatal("pollCmd did not produce a snapshotMsg")
	}
	if len(msg.rows) != 1 || msg.rows[0].ID != 1 {
		t.Errorf("snapshotMsg carried %v, want the queue's rows", msg.rows)
	}
	if msg.at.IsZero() {
		t.Error("snapshotMsg carried no timestamp; the rate smoothers need one")
	}
}
