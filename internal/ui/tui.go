// Package ui renders download progress two ways: a line renderer for pipes and
// non-terminals, and a full-screen Bubble Tea view for interactive use. Both
// sample the engine through Snapshot on a ticker; neither is pushed to. That is
// what keeps the engine ignorant of any UI.
package ui

import (
	"context"
	"errors"
	"os"
	"time"

	tea "github.com/charmbracelet/bubbletea"
	"github.com/charmbracelet/lipgloss"
)

// DefaultInterval is the poll rate. 100ms matches the line renderer and is
// already far faster than anyone can read; there is no reason to chase 60fps
// when every frame costs a walk of the queue under a lock.
const DefaultInterval = 100 * time.Millisecond

// RunTUI takes over the terminal until the user quits or ctx is cancelled. The
// alt screen is restored before it returns, on the error path too, so a caller
// may print to the normal screen immediately afterwards.
func RunTUI(ctx context.Context, q queue, interval time.Duration) error {
	if interval <= 0 {
		interval = DefaultInterval
	}

	m := newModel(q, newStyles(lipgloss.DefaultRenderer()), interval)

	// WithContext so a SIGTERM tears the program down without extra plumbing.
	// ctrl-c does not arrive that way — raw mode means the terminal does not
	// generate SIGINT — so the key map handles it instead.
	p := tea.NewProgram(m, tea.WithAltScreen(), tea.WithContext(ctx))

	if _, err := p.Run(); err != nil {
		// Both of these mean "torn down on purpose", not a failure.
		if errors.Is(err, tea.ErrProgramKilled) || errors.Is(err, tea.ErrInterrupted) {
			return nil
		}
		return err
	}
	return nil
}

// Interactive reports whether a full-screen UI can actually work here. Both ends
// matter: a terminal on output with input redirected renders perfectly and
// responds to no keys at all.
func Interactive() bool {
	return isTTY(os.Stdout) && isTTY(os.Stdin)
}
