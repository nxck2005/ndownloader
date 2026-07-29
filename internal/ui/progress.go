package ui

import (
	"context"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/nxck2005/ndownloader/internal/download"
)

const (
	barWidth  = 32
	nameWidth = 28
)

// Render samples the queue until ctx is cancelled. It never writes from the
// engine's goroutines, so rendering cost cannot slow a transfer.
func Render(ctx context.Context, w io.Writer, m *download.Manager, interval time.Duration) {
	tick := time.NewTicker(interval)
	defer tick.Stop()

	interactive := isTerminal(w)
	rates := map[download.ID]*rate{}
	painted := 0

	for {
		select {
		case <-ctx.Done():
			return
		case now := <-tick.C:
			rows := m.Snapshot()
			lines := make([]string, 0, len(rows))
			for _, row := range rows {
				r, ok := rates[row.ID]
				if !ok {
					r = &rate{}
					rates[row.ID] = r
				}
				lines = append(lines, line(row, r.sample(row.Progress.Done, now)))
			}

			if !interactive {
				for _, l := range lines {
					fmt.Fprintln(w, l)
				}
				continue
			}
			// Rewind over the block drawn last frame, then redraw it in place.
			if painted > 0 {
				fmt.Fprintf(w, "\033[%dA", painted)
			}
			for _, l := range lines {
				fmt.Fprintf(w, "\r\033[K%s\n", l)
			}
			painted = len(lines)
		}
	}
}

// Final prints the closing summary, replacing the block Render left on screen.
// Use it only after Render: the cursor-up escapes assume that block is there.
func Final(w io.Writer, m *download.Manager) {
	rows := m.Snapshot()
	if isTerminal(w) && len(rows) > 0 {
		fmt.Fprintf(w, "\033[%dA", len(rows))
		for range rows {
			fmt.Fprint(w, "\r\033[K\n")
		}
		fmt.Fprintf(w, "\033[%dA", len(rows))
	}
	writeSummaries(w, rows)
}

// Summary prints the same closing lines with no cursor motion at all, for
// callers that have nothing on screen to erase. The TUI needs this: by the time
// it prints a summary its alt screen is gone, so Final's cursor-ups would walk
// back over the user's own shell scrollback and overwrite it.
func Summary(w io.Writer, m *download.Manager) {
	writeSummaries(w, m.Snapshot())
}

func writeSummaries(w io.Writer, rows []download.ItemSnapshot) {
	for _, row := range rows {
		fmt.Fprintln(w, summary(row))
	}
}

// rate is an exponentially smoothed bytes-per-second estimate over successive
// samples of one download's Done counter.
type rate struct {
	lastDone int64
	lastAt   time.Time
	speed    float64
}

func (r *rate) sample(done int64, now time.Time) float64 {
	// A counter that went backwards means a new attempt: Run zeroes the progress
	// counters at entry, so a paused-and-resumed download restarts from whatever
	// its sidecar carries. Sampling across that discontinuity would feed the
	// smoother a large negative rate that it then carries for many frames — a
	// negative speed on screen, and an ETA computed from it.
	if done < r.lastDone {
		r.speed = 0
		r.lastDone, r.lastAt = done, now
		return 0
	}

	if !r.lastAt.IsZero() {
		if dt := now.Sub(r.lastAt).Seconds(); dt > 0 {
			s := float64(done-r.lastDone) / dt
			if r.speed == 0 {
				r.speed = s
			} else {
				r.speed = 0.7*r.speed + 0.3*s
			}
		}
	}
	r.lastDone, r.lastAt = done, now
	return r.speed
}

func line(row download.ItemSnapshot, speed float64) string {
	name := displayName(row)
	s := row.Progress

	switch row.State {
	case download.Queued:
		return fmt.Sprintf("%s  queued", name)
	case download.Paused:
		return fmt.Sprintf("%s  paused at %s", name, humanBytes(s.Done))
	case download.Canceled:
		return fmt.Sprintf("%s  canceled at %s", name, humanBytes(s.Done))
	case download.Failed:
		return fmt.Sprintf("%s  failed: %v", name, row.Err)
	case download.Done:
		return fmt.Sprintf("%s  done  %s in %s", name, humanBytes(s.Done), round(s.Elapsed))
	}

	if row.Path == "" {
		return fmt.Sprintf("%s  connecting...", name)
	}

	var b strings.Builder
	b.WriteString(name)
	b.WriteString("  ")
	if s.Total > 0 {
		frac := float64(s.Done) / float64(s.Total)
		filled := int(frac * barWidth)
		fmt.Fprintf(&b, "[%s%s] %5.1f%%  %s / %s",
			strings.Repeat("=", filled),
			strings.Repeat(" ", barWidth-filled),
			frac*100,
			humanBytes(s.Done), humanBytes(s.Total))
	} else {
		// Size unknown: the single-stream fallback has nothing to divide by.
		fmt.Fprintf(&b, "%s downloaded", humanBytes(s.Done))
	}

	fmt.Fprintf(&b, "  %s/s", humanBytes(int64(speed)))
	if s.Total > 0 && speed > 0 {
		eta := time.Duration(float64(s.Total-s.Done)/speed) * time.Second
		fmt.Fprintf(&b, "  eta %s", round(eta))
	}
	if !row.Target.Resumable {
		b.WriteString("  (single stream)")
	}
	return b.String()
}

func summary(row download.ItemSnapshot) string {
	s := row.Progress
	name := strings.TrimSpace(displayName(row))

	switch row.State {
	case download.Done:
		avg := float64(s.Done) / s.Elapsed.Seconds()
		return fmt.Sprintf("saved %s (%s) in %s, avg %s/s",
			row.Path, humanBytes(s.Done), round(s.Elapsed), humanBytes(int64(avg)))
	case download.Queued:
		return fmt.Sprintf("%s: never started", name)
	case download.Failed:
		// A stall is a cancellation underneath, but reporting it as an interrupt
		// would blame the user for a dead connection.
		return fmt.Sprintf("%s: failed after %s (%s written): %v%s",
			name, round(s.Elapsed), humanBytes(s.Done), row.Err, resumeHint(row))
	case download.Paused:
		return fmt.Sprintf("%s: paused after %s (%s written); rerun the same command to resume",
			name, round(s.Elapsed), humanBytes(s.Done))
	case download.Canceled:
		return fmt.Sprintf("%s: interrupted after %s (%s written)%s",
			name, round(s.Elapsed), humanBytes(s.Done), resumeHint(row))
	}
	return fmt.Sprintf("%s: %s", name, row.State)
}

// resumeHint is only honest for a ranged download. Telling the user to rerun
// after a single-stream interrupt sends them into a restart from zero, writing
// "name (1).ext" alongside the abandoned partial.
func resumeHint(row download.ItemSnapshot) string {
	switch {
	case row.Path == "":
		return "" // died during the probe; nothing was written
	case !row.Target.Resumable:
		return "; this server does not support ranges, so a rerun starts over"
	}
	return "; rerun the same command to resume"
}

// nameOf is what to call a download on screen: its output filename once the
// probe has resolved one, and the URL it was given until then. Unpadded and
// untruncated — callers that need a column use displayNameWidth.
func nameOf(row download.ItemSnapshot) string {
	if row.Path != "" {
		return filepath.Base(row.Path)
	}
	return row.URL
}

// displayName is the output filename once the probe has resolved one, and the
// URL until then. It is padded so the bars line up down the queue.
func displayName(row download.ItemSnapshot) string {
	return displayNameWidth(row, nameWidth)
}

// displayNameWidth is displayName with a caller-chosen column, so the TUI can
// give the name more room on a wide terminal and less on a narrow one.
func displayNameWidth(row download.ItemSnapshot, width int) string {
	name := nameOf(row)
	if width <= 0 {
		return ""
	}
	// Truncate by rune, not by byte: filenames are frequently not ASCII, and
	// cutting one mid-rune puts a replacement character on screen.
	if r := []rune(name); len(r) > width {
		name = string(r[:width-1]) + "…"
	}
	// Pad by rune count too; %-*s would count bytes and misalign the column.
	if pad := width - len([]rune(name)); pad > 0 {
		name += strings.Repeat(" ", pad)
	}
	return name
}

func humanBytes(n int64) string {
	const unit = 1024
	if n < unit {
		return fmt.Sprintf("%d B", n)
	}
	div, exp := int64(unit), 0
	for m := n / unit; m >= unit; m /= unit {
		div *= unit
		exp++
	}
	return fmt.Sprintf("%.1f %ciB", float64(n)/float64(div), "KMGTP"[exp])
}

func round(d time.Duration) time.Duration {
	if d >= time.Minute {
		return d.Round(time.Second)
	}
	return d.Round(100 * time.Millisecond)
}

// isTerminal avoids carriage-return redraws when output is piped to a file.
// os.File.Stat is enough for this; no terminal library needed.
func isTerminal(w io.Writer) bool {
	f, ok := w.(*os.File)
	return ok && isTTY(f)
}

func isTTY(f *os.File) bool {
	info, err := f.Stat()
	return err == nil && info.Mode()&os.ModeCharDevice != 0
}
