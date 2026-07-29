package ui

import "strings"

const (
	barFilled = "="
	barEmpty  = " "
	shareFill = "#"
)

// progressBar renders a completion fraction. It returns "" when there is no
// fraction to draw — a single-stream download reports Total as -1, and an empty
// file reports 0. Both must be caught here rather than divided by: 0/0 is NaN,
// int(NaN) is not defined to be 0 in Go and in practice lands on a large
// negative number, and strings.Repeat panics on a negative count. A panic inside
// View inside the alt screen leaves the terminal in raw mode.
func progressBar(done, total int64, width int) string {
	if width <= 0 || total <= 0 {
		return ""
	}
	return bar(clampFraction(float64(done)/float64(total)), width, barFilled, barEmpty)
}

// shareBar renders one worker's share of the bytes written this attempt, scaled
// to the busiest worker rather than to any notion of completion. Workers pull
// from a shared chunk queue and own no range, so they have no denominator of
// their own — this is a contribution bar, and must never be captioned as
// progress.
func shareBar(n, busiest int64, width int) string {
	if width <= 0 {
		return ""
	}
	// Before any bytes land, every worker is at zero and so is the busiest, which
	// makes this 0/0. That is deliberately not special-cased here: clampFraction
	// is the single place NaN is handled, so there is exactly one line to get
	// wrong and exactly one line a test can hold to account.
	return bar(clampFraction(float64(n)/float64(busiest)), width, shareFill, barEmpty)
}

// busiestWorker is the scale for shareBar. Returns 0 when nothing has moved.
func busiestWorker(workers []int64) int64 {
	var max int64
	for _, n := range workers {
		if n > max {
			max = n
		}
	}
	return max
}

// bar trusts its fraction to be in [0,1] — clampFraction is what guarantees
// that, and re-clamping here would only hide a caller that skipped it.
func bar(frac float64, width int, fill, empty string) string {
	filled := int(frac * float64(width))
	return strings.Repeat(fill, filled) + strings.Repeat(empty, width-filled)
}

// clampFraction is the single guard for every fraction drawn in this package,
// and the only place NaN is handled.
//
// It tests for the valid range rather than against the invalid one on purpose.
// NaN compares false against every bound, so the natural-looking `if f < 0` lets
// it straight through; `int(NaN)` is not defined to be 0 in Go and on amd64
// yields a large negative number, which reaches strings.Repeat and panics. A
// panic inside View inside the alt screen leaves the terminal in raw mode.
func clampFraction(f float64) float64 {
	if !(f > 0) { // false for NaN, negatives, and zero alike
		return 0
	}
	if f > 1 {
		return 1
	}
	return f
}

func clamp(v, lo, hi int) int {
	if v < lo {
		return lo
	}
	if v > hi {
		return hi
	}
	return v
}
