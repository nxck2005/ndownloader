package download

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sync"
	"testing"
	"time"
)

// pauseWhenMoving calls Pause once the download has both resolved its target and
// written some bytes, so the test exercises a pause mid-transfer rather than a
// race against the probe. It reports whether it ever fired.
func pauseWhenMoving(t *testing.T, d *Download, wg *sync.WaitGroup, fired *bool) {
	t.Helper()
	wg.Add(1)
	go func() {
		defer wg.Done()
		deadline := time.After(10 * time.Second)
		tick := time.NewTicker(5 * time.Millisecond)
		defer tick.Stop()
		for {
			select {
			case <-deadline:
				return
			case <-tick.C:
				if _, path := d.Info(); path == "" || d.Snapshot().Done == 0 {
					continue
				}
				if err := d.Pause(); err == nil {
					*fired = true
				}
				return
			}
		}
	}()
}

// A pause is not a failure. It travels as a context cancellation like everything
// else, so without explicit relabelling it would surface as context.Canceled and
// the UI would report the user's own deliberate action as an interrupt.
func TestPauseIsNotAFailure(t *testing.T) {
	data := payload(1 << 20) // 16 chunks at 64 KiB
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 30 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	d := New(testOptions(t, srv.URL+"/pause.bin", t.TempDir()))

	var wg sync.WaitGroup
	var fired bool
	pauseWhenMoving(t, d, &wg, &fired)

	err := d.Run(context.Background())
	wg.Wait()

	if !fired {
		t.Skip("download finished before the pause could fire")
	}
	if !errors.Is(err, ErrPaused) {
		t.Fatalf("Run = %v, want ErrPaused", err)
	}
	// The distinction is the whole point: a caller that only checked for
	// context.Canceled would treat this as an interrupt.
	if errors.Is(err, ErrStalled) {
		t.Error("a pause was reported as a stall")
	}
}

// Pause must flush the sidecar before returning. Truncate has already given the
// file its full size, so a paused download with no state record on disk is
// indistinguishable from a finished one, and the resume would fork into
// "name (1).ext" instead of continuing.
func TestPauseFlushesState(t *testing.T) {
	data := payload(1 << 20)
	dir := t.TempDir()
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 30 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	d := New(testOptions(t, srv.URL+"/flush.bin", dir))

	var wg sync.WaitGroup
	var fired bool
	pauseWhenMoving(t, d, &wg, &fired)

	err := d.Run(context.Background())
	wg.Wait()
	if !fired || !errors.Is(err, ErrPaused) {
		t.Skip("download finished before the pause could fire")
	}

	_, path := d.Info()
	raw, err := os.ReadFile(path + stateSuffix)
	if err != nil {
		t.Fatalf("no resume state after pause: %v", err)
	}
	var st state
	if err := json.Unmarshal(raw, &st); err != nil {
		t.Fatalf("resume state is not readable: %v", err)
	}
	if len(st.Completed) == 0 {
		t.Error("resume state records no completed chunks; the pause lost the attempt's work")
	}

	// And the next run must continue into the same file rather than forking.
	if got := UniquePath(dir, filepath.Base(path)); got != path {
		t.Errorf("resume would write to %q, abandoning the paused download at %q", got, path)
	}
}

// The end-to-end claim: pause, resume, and the bytes on disk are still exactly
// the bytes the server has. Asserting only that the resumed Run returned nil
// would pass against a splice.
func TestPauseThenResumeIsByteExact(t *testing.T) {
	data := payload(1 << 20)
	dir := t.TempDir()
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 30 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	d := New(testOptions(t, srv.URL+"/roundtrip.bin", dir))

	var wg sync.WaitGroup
	var fired bool
	pauseWhenMoving(t, d, &wg, &fired)

	err := d.Run(context.Background())
	wg.Wait()
	if !fired || !errors.Is(err, ErrPaused) {
		t.Skip("download finished before the pause could fire")
	}

	_, pausedPath := d.Info()
	pausedBytes := d.Snapshot().Done

	// Same object, resumed. The delay goes away so the second attempt finishes.
	fs.mu.Lock()
	fs.delay = 0
	fs.mu.Unlock()

	if err := d.Run(context.Background()); err != nil {
		t.Fatalf("resumed run: %v", err)
	}

	if _, path := d.Info(); path != pausedPath {
		t.Fatalf("resumed into %q, want the original %q", path, pausedPath)
	}
	if got := readOutput(t, d); !bytes.Equal(got, data) {
		t.Fatalf("resumed output differs: got %d bytes, want %d", len(got), len(data))
	}
	if s := d.Snapshot(); s.Done != int64(len(data)) {
		t.Errorf("Done = %d, want %d", s.Done, len(data))
	}
	if pausedBytes == 0 {
		t.Error("nothing was transferred before the pause; resume was not exercised")
	}
	if _, err := os.Stat(pausedPath + stateSuffix); !os.IsNotExist(err) {
		t.Error("resume state should be removed once the download completes")
	}
}

// A paused download must hold no Limiter tokens. Parking the workers instead of
// unwinding them would leave the pause silently throttling every download that
// is still running — one paused transfer could hold the entire per-host budget.
func TestPausedDownloadReleasesLimiterTokens(t *testing.T) {
	data := payload(1 << 20)
	dir := t.TempDir()
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 30 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	// A budget of 2 on one host: if the paused download keeps its tokens, the
	// second download can never acquire one and will hang until the deadline.
	limiter := NewLimiter(2, 2)

	first := testOptions(t, srv.URL+"/first.bin", dir)
	first.Threads, first.Limiter = 2, limiter
	d1 := New(first)

	var wg sync.WaitGroup
	var fired bool
	pauseWhenMoving(t, d1, &wg, &fired)

	err := d1.Run(context.Background())
	wg.Wait()
	if !fired || !errors.Is(err, ErrPaused) {
		t.Skip("download finished before the pause could fire")
	}

	fs.mu.Lock()
	fs.delay = 0
	fs.mu.Unlock()

	second := testOptions(t, srv.URL+"/second.bin", dir)
	second.Threads, second.Limiter = 2, limiter
	d2 := New(second)

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	if err := d2.Run(ctx); err != nil {
		t.Fatalf("second download while the first is paused: %v "+
			"(the paused download is still holding limiter tokens)", err)
	}
	if got := readOutput(t, d2); !bytes.Equal(got, data) {
		t.Fatalf("second download differs: got %d bytes, want %d", len(got), len(data))
	}
}

// Pausing a single-stream download would be a lie: there is no sidecar and no
// way to ask for the rest of the file, so "resume" means restarting from zero
// into a forked filename. Refuse it and let the caller cancel instead.
func TestPauseRejectedForNonResumable(t *testing.T) {
	data := payload(512 << 10)
	fs := &fakeServer{data: data, acceptRanges: false, delay: 30 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	d := New(testOptions(t, srv.URL+"/plain.bin", t.TempDir()))

	var wg sync.WaitGroup
	pauseErr := make(chan error, 1)
	wg.Add(1)
	go func() {
		defer wg.Done()
		deadline := time.After(10 * time.Second)
		tick := time.NewTicker(5 * time.Millisecond)
		defer tick.Stop()
		for {
			select {
			case <-deadline:
				pauseErr <- errors.New("target never resolved")
				return
			case <-tick.C:
				if _, path := d.Info(); path == "" {
					continue
				}
				pauseErr <- d.Pause()
				return
			}
		}
	}()

	runErr := d.Run(context.Background())
	wg.Wait()

	if err := <-pauseErr; !errors.Is(err, ErrNotResumable) {
		t.Fatalf("Pause = %v, want ErrNotResumable", err)
	}
	// The refusal must be inert: the download carries on to completion.
	if runErr != nil {
		t.Fatalf("Run = %v, want nil (a refused pause must not disturb the transfer)", runErr)
	}
	if got := readOutput(t, d); !bytes.Equal(got, data) {
		t.Fatalf("output differs: got %d bytes, want %d", len(got), len(data))
	}
}

func TestPauseBeforeRunIsNotRunning(t *testing.T) {
	d := New(testOptions(t, "http://example.invalid/x.bin", t.TempDir()))
	if err := d.Pause(); !errors.Is(err, ErrNotRunning) {
		t.Fatalf("Pause before Run = %v, want ErrNotRunning", err)
	}
}

func TestPauseAfterCompletionIsNotRunning(t *testing.T) {
	data := payload(256 << 10)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	d := New(testOptions(t, srv.URL+"/done.bin", t.TempDir()))
	if err := d.Run(context.Background()); err != nil {
		t.Fatalf("Run: %v", err)
	}
	if err := d.Pause(); !errors.Is(err, ErrNotRunning) {
		t.Fatalf("Pause after completion = %v, want ErrNotRunning", err)
	}
}
