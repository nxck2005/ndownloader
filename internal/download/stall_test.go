package download

import (
	"context"
	"errors"
	"net/http/httptest"
	"os"
	"testing"
	"time"
)

// The watchdog used to be started inside runWorkers, so this path — a server
// that ignores ranges, then goes quiet mid-body — hung forever. There is no
// http.Client.Timeout to fall back on, deliberately, and ResponseHeaderTimeout
// does not cover a stalled body.
func TestStallTimeoutSingleStream(t *testing.T) {
	fs := &fakeServer{
		data:         payload(4 << 20),
		acceptRanges: false,
		hangAfter:    16 << 10,
	}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	opts := testOptions(t, srv.URL+"/quiet.bin", t.TempDir())
	opts.StallTimeout = time.Second

	d := New(opts)
	// The guard exists so a regression fails the test instead of hanging the
	// suite; the watchdog should fire long before it.
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	err := d.Run(ctx)
	if err == nil {
		t.Fatal("expected the stalled single-stream download to fail, got nil")
	}
	if !errors.Is(err, ErrStalled) {
		t.Fatalf("error = %v, want ErrStalled", err)
	}
	if ctx.Err() != nil {
		t.Fatal("the outer guard fired: the stall watchdog did not")
	}
}

// The same on the ranged path, which is where the watchdog used to live: moving
// it up into Run must not have dropped this coverage.
func TestStallTimeoutParallel(t *testing.T) {
	fs := &fakeServer{
		data:         payload(4 << 20),
		etag:         `"v1"`,
		acceptRanges: true,
		hangAfter:    4 << 10,
	}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	opts := testOptions(t, srv.URL+"/quiet-ranged.bin", t.TempDir())
	opts.StallTimeout = time.Second

	d := New(opts)
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	err := d.Run(ctx)
	if err == nil {
		t.Fatal("expected the stalled parallel download to fail, got nil")
	}
	if !errors.Is(err, ErrStalled) {
		t.Fatalf("error = %v, want ErrStalled", err)
	}
	if ctx.Err() != nil {
		t.Fatal("the outer guard fired: the stall watchdog did not")
	}

	// A stall is not a lost download: the resume sidecar must survive it.
	_, path := d.Info()
	if _, err := os.Stat(path + stateSuffix); err != nil {
		t.Errorf("no resume state after a stall: %v", err)
	}
}

// A user interrupt must keep reading as an interrupt. The stall relabelling in
// Run keys off the watchdog's own flag, so an ordinary cancellation must pass
// through untouched.
func TestUserCancelIsNotReportedAsStall(t *testing.T) {
	fs := &fakeServer{
		data:         payload(1 << 20),
		etag:         `"v1"`,
		acceptRanges: true,
		delay:        2 * time.Second,
	}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	opts := testOptions(t, srv.URL+"/interrupted.bin", t.TempDir())
	opts.StallTimeout = time.Minute // must not be what ends this download

	d := New(opts)
	ctx, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
	defer cancel()

	err := d.Run(ctx)
	if err == nil {
		t.Fatal("expected the interrupted download to fail, got nil")
	}
	if errors.Is(err, ErrStalled) {
		t.Fatalf("user cancellation reported as a stall: %v", err)
	}
	if !errors.Is(err, context.Canceled) && !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("error = %v, want a cancellation", err)
	}
}
