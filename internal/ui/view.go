package ui

import (
	"fmt"
	"strings"
	"time"

	"github.com/nxck2005/ndownloader/internal/download"
)

const (
	// chromeTop is the title and the rule under it; chromeBottom is the rule,
	// the status line and the help line.
	chromeTop    = 2
	chromeBottom = 3

	minNameW = 12
	maxNameW = 40
	barW     = 24
	shareW   = 18
)

// View renders exactly height lines, every one clipped to width. Both are
// enforced at the end rather than trusted throughout: a single overflowing line
// wraps and shifts the whole frame below it.
func (m model) View() string {
	if !m.ready {
		return "starting…"
	}
	if m.height < 3 || m.width < 20 {
		return m.styles.truncate("terminal too small", m.width)
	}

	var lines []string
	lines = append(lines, m.header())
	lines = append(lines, m.styles.rule.Render(strings.Repeat("─", m.width)))
	lines = append(lines, m.list()...)

	if d := m.detail(); len(d) > 0 {
		lines = append(lines, m.styles.rule.Render(strings.Repeat("─", m.width)))
		lines = append(lines, d...)
	}

	lines = append(lines, m.styles.rule.Render(strings.Repeat("─", m.width)))
	lines = append(lines, m.statusLine())
	lines = append(lines, m.help())

	// Pad or trim to exactly the terminal height.
	for len(lines) < m.height {
		lines = append(lines, "")
	}
	lines = lines[:m.height]
	for i, l := range lines {
		lines[i] = m.styles.truncate(l, m.width)
	}
	return strings.Join(lines, "\n")
}

func (m model) detailHeight() int {
	if !m.expanded {
		return 0
	}
	row, ok := m.selected()
	if !ok {
		return 0
	}
	needed := 4 // name line, url, path, caption
	if row.Target.Resumable {
		needed += len(row.Progress.Workers)
	} else {
		needed++ // the single-stream note
	}
	// Never let the detail pane squeeze the list to nothing: cap it at half the
	// usable height, plus the rule it costs.
	usable := m.height - chromeTop - chromeBottom
	return clamp(needed, 0, max(0, usable/2)) + 1
}

func (m model) listHeight() int {
	h := m.height - chromeTop - chromeBottom - m.detailHeight()
	if h < 1 {
		return 1
	}
	return h
}

func (m model) header() string {
	var running, queued, paused, done, failed, canceled int
	for _, row := range m.rows {
		switch row.State {
		case download.Running:
			running++
		case download.Queued:
			queued++
		case download.Paused:
			paused++
		case download.Done:
			done++
		case download.Failed:
			failed++
		case download.Canceled:
			canceled++
		}
	}

	parts := []string{}
	for _, p := range []struct {
		n int
		s string
	}{
		{running, "running"}, {queued, "queued"}, {paused, "paused"},
		{done, "done"}, {failed, "failed"}, {canceled, "canceled"},
	} {
		if p.n > 0 {
			parts = append(parts, fmt.Sprintf("%d %s", p.n, p.s))
		}
	}
	summary := strings.Join(parts, " · ")
	if summary == "" {
		summary = "empty queue"
	}

	// Only running downloads contribute to the aggregate rate; a finished one's
	// smoothed rate decays towards zero and would drag the total down.
	var total float64
	for _, row := range m.rows {
		if row.State == download.Running {
			total += m.speeds[row.ID]
		}
	}

	line := m.styles.title.Render("ndownloader") + "  " + summary
	if total > 0 {
		line += fmt.Sprintf("   %s/s", humanBytes(int64(total)))
	}
	if m.allSettled() {
		line += m.styles.good.Render("   all done — press q to exit")
	}
	if hidden := len(m.rows) - m.listHeight(); hidden > 0 {
		line += m.styles.dim.Render(fmt.Sprintf("   %d more", hidden))
	}
	return line
}

func (m model) allSettled() bool {
	if len(m.rows) == 0 {
		return false
	}
	for _, row := range m.rows {
		if !row.State.Terminal() {
			return false
		}
	}
	return true
}

func (m model) nameWidth() int {
	return clamp(m.width-barW-40, minNameW, maxNameW)
}

func (m model) list() []string {
	h := m.listHeight()
	out := make([]string, 0, h)

	end := min(len(m.rows), m.top+h)
	for i := m.top; i < end; i++ {
		out = append(out, m.row(m.rows[i], i == m.cursor))
	}
	for len(out) < h {
		out = append(out, "")
	}
	return out
}

func (m model) row(row download.ItemSnapshot, selected bool) string {
	marker := "  "
	if selected {
		// A marker as well as a style: under a degraded colour profile the style
		// disappears and this is all that is left.
		marker = "▸ "
	}

	name := displayNameWidth(row, m.nameWidth())
	if selected {
		name = m.styles.selected.Render(name)
	}

	var b strings.Builder
	b.WriteString(marker)
	b.WriteString(name)
	b.WriteString("  ")

	if p, ok := m.pending[row.ID]; ok {
		b.WriteString(m.styles.dim.Render(gerund[p.verb] + "…"))
		return b.String()
	}

	s := row.Progress
	switch row.State {
	case download.Queued:
		b.WriteString(m.styles.dim.Render("queued"))
	case download.Paused:
		b.WriteString(fmt.Sprintf("paused at %s", humanBytes(s.Done)))
	case download.Canceled:
		b.WriteString(m.styles.dim.Render(fmt.Sprintf("canceled at %s", humanBytes(s.Done))))
	case download.Failed:
		b.WriteString(m.styles.bad.Render(fmt.Sprintf("failed: %v", row.Err)))
	case download.Done:
		b.WriteString(m.styles.good.Render(
			fmt.Sprintf("done  %s in %s", humanBytes(s.Done), round(s.Elapsed))))
	default:
		b.WriteString(m.runningCells(row))
	}
	return b.String()
}

func (m model) runningCells(row download.ItemSnapshot) string {
	s := row.Progress
	if row.Path == "" {
		return m.styles.dim.Render("connecting…")
	}

	var b strings.Builder
	if s.Total > 0 {
		frac := float64(s.Done) / float64(s.Total)
		fmt.Fprintf(&b, "[%s] %5.1f%%  %s / %s",
			progressBar(s.Done, s.Total, barW), clampFraction(frac)*100,
			humanBytes(s.Done), humanBytes(s.Total))
	} else {
		// Single stream, or a size the server never told us.
		fmt.Fprintf(&b, "%s downloaded", humanBytes(s.Done))
	}

	speed := m.speeds[row.ID]
	fmt.Fprintf(&b, "  %s/s", humanBytes(int64(speed)))
	if s.Total > 0 && speed > 0 {
		eta := time.Duration(float64(s.Total-s.Done)/speed) * time.Second
		if eta > 0 {
			fmt.Fprintf(&b, "  eta %s", round(eta))
		}
	}
	if !row.Target.Resumable && row.Path != "" {
		b.WriteString(m.styles.dim.Render("  (single stream)"))
	}
	return b.String()
}

func (m model) detail() []string {
	h := m.detailHeight()
	if h == 0 {
		return nil
	}
	row, ok := m.selected()
	if !ok {
		return nil
	}
	budget := h - 1 // the rule above the pane is counted in detailHeight

	out := []string{}
	add := func(s string) {
		if len(out) < budget {
			out = append(out, s)
		}
	}

	// The ID and the full URL, not just the basename: two mirrors of one file
	// render identically in the list.
	head := fmt.Sprintf("#%d %s · %s", row.ID, nameOf(row), row.State)
	if row.Target.Resumable {
		head += fmt.Sprintf(" · ranges ok · %d workers", len(row.Progress.Workers))
	}
	if row.Progress.Elapsed > 0 {
		head += fmt.Sprintf(" · %s this attempt", round(row.Progress.Elapsed))
	}
	add(m.styles.title.Render(head))
	add(m.styles.dim.Render(row.URL))
	if row.Path != "" {
		add(m.styles.dim.Render("→ " + row.Path))
	}

	if !row.Target.Resumable {
		add(m.styles.caption.Render("single stream — one connection, no per-worker breakdown"))
		return out
	}

	add(m.styles.caption.Render(
		"worker share of this attempt (scaled to the busiest worker, not to completion)"))

	workers := row.Progress.Workers
	speeds := m.wspeeds[row.ID]
	busiest := busiestWorker(workers)
	shown := 0
	var hiddenBytes int64
	for i, n := range workers {
		if len(out) >= budget-boolToInt(i < len(workers)-1) {
			hiddenBytes += n
			continue
		}
		var sp float64
		if i < len(speeds) {
			sp = speeds[i]
		}
		add(fmt.Sprintf("  w%-2d [%s] %10s  %9s/s",
			i, shareBar(n, busiest, shareW), humanBytes(n), humanBytes(int64(sp))))
		shown++
	}
	if shown < len(workers) {
		// Never let bytes silently vanish off the bottom of the pane.
		add(m.styles.dim.Render(fmt.Sprintf("  +%d more workers, %s combined",
			len(workers)-shown, humanBytes(hiddenBytes))))
	}
	return out
}

func (m model) statusLine() string {
	if m.status == "" {
		return ""
	}
	if m.statusErr {
		// A prefix as well as a colour, for the same reason as the row marker.
		return m.styles.bad.Render("! " + m.status)
	}
	return m.styles.dim.Render("  " + m.status)
}

func (m model) help() string {
	return m.styles.dim.Render(
		"↑↓ move · enter detail · space pause/resume · c cancel · r retry · " +
			"P pause all · S start all · q quit (downloads stay resumable)")
}

func boolToInt(b bool) int {
	if b {
		return 1
	}
	return 0
}
