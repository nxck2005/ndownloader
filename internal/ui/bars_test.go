package ui

import (
	"strings"
	"testing"
)

// The divide-by-zero. Before any bytes land, every worker sits at zero and there
// is no busiest one: n/busiest is 0/0, which is NaN. int(NaN) is not defined to
// be 0 in Go and in practice lands on a large negative number, which reaches
// strings.Repeat and panics. A panic inside View inside the alt screen leaves
// the terminal in raw mode, so this is the sharpest edge in the package.
func TestShareBarWithNoBusiestWorker(t *testing.T) {
	workers := []int64{0, 0, 0}
	busiest := busiestWorker(workers)
	if busiest != 0 {
		t.Fatalf("busiestWorker = %d, want 0", busiest)
	}
	for i, n := range workers {
		got := shareBar(n, busiest, 18)
		if len([]rune(got)) != 18 {
			t.Errorf("worker %d bar has %d runes, want 18", i, len([]rune(got)))
		}
		if strings.Contains(got, shareFill) {
			t.Errorf("worker %d bar = %q, want no fill when nothing has moved", i, got)
		}
	}
}

func TestShareBarScalesToBusiest(t *testing.T) {
	cases := []struct {
		name       string
		n, busiest int64
		width      int
		wantFill   int
	}{
		{"busiest fills", 100, 100, 10, 10},
		{"half", 50, 100, 10, 5},
		{"zero against a busy peer", 0, 100, 10, 0},
		{"truncates down", 3, 10, 10, 3},
		{"single worker", 42, 42, 6, 6},
		// A worker cannot exceed the busiest by definition, but a torn read across
		// two atomics could momentarily suggest it. Clamp rather than overflow.
		{"clamped above the scale", 200, 100, 10, 10},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			got := shareBar(c.n, c.busiest, c.width)
			if n := strings.Count(got, shareFill); n != c.wantFill {
				t.Errorf("shareBar(%d, %d, %d) = %q, filled %d, want %d",
					c.n, c.busiest, c.width, got, n, c.wantFill)
			}
			if l := len([]rune(got)); l != c.width {
				t.Errorf("bar width = %d, want %d", l, c.width)
			}
		})
	}
}

// A single-stream download reports Total as -1 and an empty file reports 0.
// Neither may reach the division.
func TestProgressBarWithoutAKnownTotal(t *testing.T) {
	for _, total := range []int64{-1, 0} {
		if got := progressBar(100, total, 20); got != "" {
			t.Errorf("progressBar(100, %d, 20) = %q, want empty", total, got)
		}
	}
}

func TestProgressBarFractions(t *testing.T) {
	cases := []struct {
		done, total int64
		width       int
		wantFill    int
	}{
		{0, 100, 10, 0},
		{50, 100, 10, 5},
		{100, 100, 10, 10},
		{99, 100, 10, 9},
		// Done can momentarily exceed Total: the counters are read independently,
		// so a frame can catch a chunk landing. Clamp, do not overflow the bar.
		{150, 100, 10, 10},
	}
	for _, c := range cases {
		got := progressBar(c.done, c.total, c.width)
		if n := strings.Count(got, barFilled); n != c.wantFill {
			t.Errorf("progressBar(%d, %d, %d) = %q, filled %d, want %d",
				c.done, c.total, c.width, got, n, c.wantFill)
		}
		if l := len([]rune(got)); l != c.width {
			t.Errorf("bar width = %d, want %d", l, c.width)
		}
	}
}

func TestBarsSurviveDegenerateWidths(t *testing.T) {
	for _, w := range []int{0, -1, -100} {
		if got := progressBar(50, 100, w); got != "" {
			t.Errorf("progressBar width %d = %q, want empty", w, got)
		}
		if got := shareBar(50, 100, w); got != "" {
			t.Errorf("shareBar width %d = %q, want empty", w, got)
		}
	}
	// Width 1 is legal and must not round its way out of bounds.
	if got := progressBar(100, 100, 1); got != barFilled {
		t.Errorf("progressBar at width 1 = %q, want %q", got, barFilled)
	}
}

func TestBusiestWorker(t *testing.T) {
	cases := []struct {
		in   []int64
		want int64
	}{
		{nil, 0},
		{[]int64{}, 0},
		{[]int64{0, 0}, 0},
		{[]int64{3, 9, 1}, 9},
		{[]int64{9, 3, 1}, 9},
	}
	for _, c := range cases {
		if got := busiestWorker(c.in); got != c.want {
			t.Errorf("busiestWorker(%v) = %d, want %d", c.in, got, c.want)
		}
	}
}
