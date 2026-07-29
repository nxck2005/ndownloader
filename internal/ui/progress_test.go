package ui

import (
	"strings"
	"testing"
	"time"

	"github.com/nxck2005/ndownloader/internal/download"
)

// A resumed download restarts its counters from zero, so Done jumps backwards
// mid-stream. Sampling across that discontinuity feeds the smoother a large
// negative rate, which it then carries for many frames: a negative speed on
// screen and an ETA derived from it.
func TestRateSurvivesACounterReset(t *testing.T) {
	var r rate
	start := time.Now()

	// A steady climb, as a running download produces.
	for i := 1; i <= 5; i++ {
		r.sample(int64(i)*100_000, start.Add(time.Duration(i)*100*time.Millisecond))
	}
	if r.speed <= 0 {
		t.Fatalf("speed after a rising series = %v, want positive", r.speed)
	}

	// The download is paused and resumed: Run zeroes the counters and the next
	// sample comes in below the last one.
	at := start.Add(600 * time.Millisecond)
	if got := r.sample(0, at); got < 0 {
		t.Errorf("speed across the reset = %v, want >= 0", got)
	}

	// And it must recover on the way back up rather than staying poisoned.
	for i := 1; i <= 5; i++ {
		at = at.Add(100 * time.Millisecond)
		if got := r.sample(int64(i)*100_000, at); got < 0 {
			t.Fatalf("speed %d samples after the reset = %v, want >= 0", i, got)
		}
	}
	if r.speed <= 0 {
		t.Errorf("speed after recovery = %v, want positive", r.speed)
	}
}

func TestRateIgnoresRepeatedTimestamps(t *testing.T) {
	var r rate
	now := time.Now()
	r.sample(1000, now)
	// dt == 0 must not divide by zero.
	if got := r.sample(2000, now); got != 0 {
		t.Errorf("speed with no elapsed time = %v, want 0", got)
	}
}

func TestHumanBytes(t *testing.T) {
	cases := []struct {
		in   int64
		want string
	}{
		{0, "0 B"},
		{512, "512 B"},
		{1024, "1.0 KiB"},
		{1536, "1.5 KiB"},
		{1 << 20, "1.0 MiB"},
		{10 << 20, "10.0 MiB"},
		{1 << 30, "1.0 GiB"},
	}
	for _, c := range cases {
		if got := humanBytes(c.in); got != c.want {
			t.Errorf("humanBytes(%d) = %q, want %q", c.in, got, c.want)
		}
	}
}

// The hint is the difference between "rerun to continue" and sending the user
// into a restart from zero that forks the filename.
func TestResumeHint(t *testing.T) {
	cases := []struct {
		name string
		row  download.ItemSnapshot
		want string
	}{
		{
			name: "ranged download can resume",
			row:  download.ItemSnapshot{Path: "/tmp/a.bin", Target: download.Target{Resumable: true}},
			want: "rerun",
		},
		{
			name: "single stream cannot",
			row:  download.ItemSnapshot{Path: "/tmp/a.bin", Target: download.Target{Resumable: false}},
			want: "starts over",
		},
		{
			name: "died during the probe",
			row:  download.ItemSnapshot{Path: ""},
			want: "",
		},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			got := resumeHint(c.row)
			if c.want == "" {
				if got != "" {
					t.Errorf("resumeHint = %q, want empty", got)
				}
				return
			}
			if !strings.Contains(got, c.want) {
				t.Errorf("resumeHint = %q, want it to mention %q", got, c.want)
			}
		})
	}
}

// Names are padded so bars line up, and truncated by rune: cutting mid-rune
// puts a replacement character on screen.
func TestDisplayNameTruncatesByRune(t *testing.T) {
	long := strings.Repeat("é", nameWidth+10)
	got := displayName(download.ItemSnapshot{Path: "/tmp/" + long})
	if n := len([]rune(got)); n != nameWidth {
		t.Errorf("displayName produced %d runes, want %d", n, nameWidth)
	}
	if strings.ContainsRune(got, '�') {
		t.Error("displayName cut a rune in half")
	}

	short := displayName(download.ItemSnapshot{Path: "/tmp/a.bin"})
	if n := len([]rune(short)); n != nameWidth {
		t.Errorf("short name padded to %d runes, want %d", n, nameWidth)
	}
}
