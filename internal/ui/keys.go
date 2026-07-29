package ui

import (
	"fmt"

	tea "github.com/charmbracelet/bubbletea"

	"github.com/nxck2005/ndownloader/internal/download"
)

// The key map, in one place.
//
//	↑ k / ↓ j     move the selection      g G home end  first / last
//	pgup pgdn     page                    enter tab     toggle the detail pane
//	space p       pause, or resume        c x           cancel
//	r             retry                   P             pause every download
//	S             start every paused one  q ctrl-c      quit
//
// P and S rather than P and R: r is retry, and a mistyped shift on it should not
// reach a different action that touches the whole queue.
func (m model) onKey(msg tea.KeyMsg) (tea.Model, tea.Cmd) {
	switch msg.String() {
	case "q", "ctrl+c":
		// ctrl-c arrives here rather than as a signal: raw mode means the
		// terminal does not generate SIGINT while the TUI is up.
		return m, tea.Quit

	case "up", "k":
		m.cursor--
		m.clamp()
	case "down", "j":
		m.cursor++
		m.clamp()
	case "g", "home":
		m.cursor = 0
		m.clamp()
	case "G", "end":
		m.cursor = len(m.rows) - 1
		m.clamp()
	case "pgup":
		m.cursor -= m.listHeight()
		m.clamp()
	case "pgdown":
		m.cursor += m.listHeight()
		m.clamp()

	case "enter", "tab":
		m.expanded = !m.expanded
		m.clamp()

	case " ", "p":
		return m.togglePause()
	case "c", "x":
		return m.cancelSelected()
	case "r":
		return m.retrySelected()
	case "P":
		return m.bulk(verbPause)
	case "S":
		return m.bulk(verbResume)
	}
	return m, nil
}

func (m model) togglePause() (tea.Model, tea.Cmd) {
	row, ok := m.selected()
	if !ok {
		return m, nil
	}
	switch row.State {
	case download.Running, download.Queued:
		m.markPending(row, verbPause)
		return m, actionCmd(m.q, verbPause, row.ID, nameOf(row), row.State)
	case download.Paused:
		m.markPending(row, verbResume)
		return m, actionCmd(m.q, verbResume, row.ID, nameOf(row), row.State)
	}
	return m.withStatus(fmt.Sprintf("nothing to pause: %s is %s", nameOf(row), row.State), false)
}

func (m model) cancelSelected() (tea.Model, tea.Cmd) {
	row, ok := m.selected()
	if !ok {
		return m, nil
	}
	if row.State.Terminal() {
		return m.withStatus(fmt.Sprintf("%s is already %s", nameOf(row), row.State), false)
	}
	m.markPending(row, verbCancel)
	return m, actionCmd(m.q, verbCancel, row.ID, nameOf(row), row.State)
}

func (m model) retrySelected() (tea.Model, tea.Cmd) {
	row, ok := m.selected()
	if !ok {
		return m, nil
	}
	if !row.State.Terminal() {
		return m.withStatus(
			fmt.Sprintf("cannot retry: %s is %s, not finished", nameOf(row), row.State), true)
	}
	return m, actionCmd(m.q, verbRetry, row.ID, nameOf(row), row.State)
}

func (m model) bulk(verb string) (tea.Model, tea.Cmd) {
	var ids []download.ID
	for _, row := range m.rows {
		switch {
		case verb == verbPause && (row.State == download.Running || row.State == download.Queued):
			ids = append(ids, row.ID)
		case verb == verbResume && row.State == download.Paused:
			ids = append(ids, row.ID)
		}
	}
	if len(ids) == 0 {
		return m.withStatus("nothing to "+verb, false)
	}
	return m, bulkCmd(m.q, verb, ids)
}
