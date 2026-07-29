// Package ui renders download progress. Milestone 1 is a single rewriting
// line; a Bubble Tea front-end will replace it without the engine changing,
// because progress is sampled here rather than pushed from there.
package ui

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"strings"
	"time"

	"github.com/nxck2005/ndownloader/internal/download"
)

const barWidth = 32

// Render samples the download until ctx is cancelled. It never writes from the
// engine's goroutines, so rendering cost cannot slow the transfer.
func Render(ctx context.Context, w io.Writer, d *download.Download, interval time.Duration) {
	tick := time.NewTicker(interval)
	defer tick.Stop()

	interactive := isTerminal(w)
	var lastDone int64
	var lastAt time.Time
	var speed float64 // bytes/sec, exponentially smoothed

	for {
		select {
		case <-ctx.Done():
			return
		case now := <-tick.C:
			s := d.Snapshot()
			if !lastAt.IsZero() {
				if dt := now.Sub(lastAt).Seconds(); dt > 0 {
					sample := float64(s.Done-lastDone) / dt
					if speed == 0 {
						speed = sample
					} else {
						speed = 0.7*speed + 0.3*sample
					}
				}
			}
			lastDone, lastAt = s.Done, now

			line := format(d, s, speed)
			if interactive {
				fmt.Fprintf(w, "\r\033[K%s", line)
			} else {
				fmt.Fprintln(w, line)
			}
		}
	}
}

// Final prints the closing summary, replacing any in-progress line.
func Final(w io.Writer, d *download.Download, err error) {
	if isTerminal(w) {
		fmt.Fprint(w, "\r\033[K")
	}
	target, path := d.Info()
	s := d.Snapshot()

	if err != nil {
		// Only a ranged download leaves anything to continue from. Telling the
		// user to rerun after a single-stream interrupt sends them into a restart
		// from zero, writing "name (1).ext" alongside the abandoned partial.
		hint := "; rerun the same command to resume"
		switch {
		case path == "":
			hint = "" // died during the probe; nothing was written
		case !target.Resumable:
			hint = "; this server does not support ranges, so a rerun starts over"
		}

		// Checked before context.Canceled: a pause and a stall are both
		// cancellations underneath, but reporting either as an interrupt would
		// misattribute it — one to the user, the other to a dead connection.
		if errors.Is(err, download.ErrPaused) {
			fmt.Fprintf(w, "paused after %s (%s written); rerun the same command to resume\n",
				round(s.Elapsed), humanBytes(s.Done))
			return
		}
		if errors.Is(err, download.ErrStalled) {
			fmt.Fprintf(w, "%v after %s (%s written)%s\n",
				err, round(s.Elapsed), humanBytes(s.Done), hint)
			return
		}
		if errors.Is(err, context.Canceled) {
			fmt.Fprintf(w, "interrupted after %s (%s written)%s\n",
				round(s.Elapsed), humanBytes(s.Done), hint)
			return
		}
		fmt.Fprintf(w, "failed after %s (%s written): %v\n",
			round(s.Elapsed), humanBytes(s.Done), err)
		return
	}

	avg := float64(s.Done) / s.Elapsed.Seconds()
	fmt.Fprintf(w, "saved %s (%s) in %s, avg %s/s\n",
		path, humanBytes(s.Done), round(s.Elapsed), humanBytes(int64(avg)))
}

func format(d *download.Download, s download.Snapshot, speed float64) string {
	target, path := d.Info()
	name := path
	if name == "" {
		return "connecting..."
	}

	var b strings.Builder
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
	if !target.Resumable {
		b.WriteString("  (single stream)")
	}
	return b.String()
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
	if !ok {
		return false
	}
	info, err := f.Stat()
	return err == nil && info.Mode()&os.ModeCharDevice != 0
}
