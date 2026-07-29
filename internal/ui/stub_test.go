package ui

import (
	"io"
	"time"

	tea "github.com/charmbracelet/bubbletea"
	"github.com/charmbracelet/lipgloss"

	"github.com/nxck2005/ndownloader/internal/download"
)

type call struct {
	verb string
	id   download.ID
}

// stubQueue stands in for *download.Manager. Update is a pure function of its
// message, so the whole model can be driven without a server or a terminal.
type stubQueue struct {
	rows []download.ItemSnapshot
	errs map[call]error
	log  []call
}

func (s *stubQueue) Snapshot() []download.ItemSnapshot { return s.rows }

func (s *stubQueue) record(verb string, id download.ID) error {
	c := call{verb, id}
	s.log = append(s.log, c)
	return s.errs[c]
}

func (s *stubQueue) Pause(id download.ID) error  { return s.record(verbPause, id) }
func (s *stubQueue) Resume(id download.ID) error { return s.record(verbResume, id) }
func (s *stubQueue) Cancel(id download.ID) error { return s.record(verbCancel, id) }
func (s *stubQueue) Retry(id download.ID) error  { return s.record(verbRetry, id) }

func (s *stubQueue) verbs() []string {
	out := make([]string, 0, len(s.log))
	for _, c := range s.log {
		out = append(out, c.verb)
	}
	return out
}

// testStyles force the ASCII colour profile. lipgloss's default renderer sniffs
// its profile from os.Stdout at init, so without this the rendering assertions
// would depend on whether the suite happened to run attached to a terminal.
func testStyles() styles { return newStyles(lipgloss.NewRenderer(io.Discard)) }

func testModel(rows ...download.ItemSnapshot) (model, *stubQueue) {
	q := &stubQueue{rows: rows, errs: map[call]error{}}
	m := newModel(q, testStyles(), DefaultInterval)
	m.width, m.height, m.ready = 100, 24, true
	m.fold(snapshotMsg{rows: rows, at: time.Now()})
	return m, q
}

func row(id download.ID, state download.State, done, total int64, workers ...int64) download.ItemSnapshot {
	if workers == nil {
		workers = []int64{}
	}
	return download.ItemSnapshot{
		ID:     id,
		URL:    "https://example.com/file.bin",
		State:  state,
		Path:   "/tmp/file.bin",
		Target: download.Target{Resumable: true, Size: total},
		Progress: download.Snapshot{
			Total: total, Done: done, Workers: workers, Elapsed: time.Second,
		},
	}
}

// key builds the KeyMsg for a printable key or a named one.
func key(s string) tea.KeyMsg {
	switch s {
	case "up", "down", "enter", "tab", "home", "end", "pgup", "pgdown":
		return tea.KeyMsg{Type: map[string]tea.KeyType{
			"up": tea.KeyUp, "down": tea.KeyDown, "enter": tea.KeyEnter,
			"tab": tea.KeyTab, "home": tea.KeyHome, "end": tea.KeyEnd,
			"pgup": tea.KeyPgUp, "pgdown": tea.KeyPgDown,
		}[s]}
	case " ":
		return tea.KeyMsg{Type: tea.KeySpace}
	}
	return tea.KeyMsg{Type: tea.KeyRunes, Runes: []rune(s)}
}

// run applies a key and executes whatever command it returned, feeding the
// resulting message back through Update the way the runtime would.
func run(m model, k string) (model, tea.Msg) {
	next, cmd := m.Update(key(k))
	m = next.(model)
	if cmd == nil {
		return m, nil
	}
	msg := cmd()
	if msg == nil {
		return m, nil
	}
	next, _ = m.Update(msg)
	return next.(model), msg
}
