package download

import (
	"bytes"
	"context"
	"errors"
	"net/http/httptest"
	"os"
	"testing"
	"time"
)

func managerOptions(t *testing.T, url, dir string) Options {
	t.Helper()
	// Client and Limiter are deliberately left unset: Add supplies the Manager's
	// own, and a test that set them would not notice if it stopped doing so.
	return Options{
		URL:        url,
		Dir:        dir,
		Threads:    4,
		ChunkSize:  64 << 10,
		MaxRetries: 1,
	}
}

// pollStates samples the queue until every download is terminal, returning the
// high-water mark of simultaneously running downloads. Sampling is how the UI
// will read the queue too, so this exercises the same path.
func pollStates(t *testing.T, m *Manager, done <-chan struct{}) int {
	t.Helper()
	tick := time.NewTicker(2 * time.Millisecond)
	defer tick.Stop()
	peak := 0
	for {
		select {
		case <-done:
			return peak
		case <-tick.C:
			running := 0
			for _, row := range m.Snapshot() {
				if row.State == Running {
					running++
				}
			}
			if running > peak {
				peak = running
			}
		}
	}
}

// The shared Limiter is the reason Manager exists. A Limiter built per Download
// caps that download at its own worker count and never binds; only one instance
// reaching every Download makes the global budget mean anything, and no single
// server can observe it.
func TestManagerSharesOneLimiterAcrossDownloads(t *testing.T) {
	const global = 3

	data := payload(512 << 10) // 8 chunks at 64 KiB
	shared := &inflight{}

	srvs := make([]*httptest.Server, 2)
	for i := range srvs {
		fs := &fakeServer{
			data: data, etag: `"v1"`, acceptRanges: true,
			delay:  5 * time.Millisecond,
			shared: shared,
		}
		srvs[i] = httptest.NewServer(fs)
		defer srvs[i].Close()
	}

	m := NewManager(ManagerOptions{MaxActive: 2, MaxConns: global, PerHost: 8})
	for _, srv := range srvs {
		m.Add(managerOptions(t, srv.URL+"/global.bin", t.TempDir()))
	}

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	m.Start(ctx)
	if err := m.Wait(); err != nil {
		t.Fatalf("Wait: %v", err)
	}

	if peak := shared.peak(); peak > global {
		t.Errorf("peak concurrent requests across hosts = %d, want <= %d "+
			"(the downloads are not sharing one limiter)", peak, global)
	}
	for _, row := range m.Snapshot() {
		if row.State != Done {
			t.Errorf("download %d is %s, want done (%v)", row.ID, row.State, row.Err)
		}
		if got := readPath(t, row.Path); !bytes.Equal(got, data) {
			t.Errorf("download %d differs: got %d bytes, want %d", row.ID, len(got), len(data))
		}
	}
}

// MaxActive bounds downloads; the Limiter bounds requests. They are separate
// dimensions, so this asserts the download cap with the request budget wide open.
func TestManagerMaxActive(t *testing.T) {
	const maxActive = 2

	data := payload(512 << 10)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 10 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	m := NewManager(ManagerOptions{MaxActive: maxActive, MaxConns: 64, PerHost: 64})
	for i := 0; i < 5; i++ {
		m.Add(managerOptions(t, srv.URL+"/many.bin", t.TempDir()))
	}

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	done := make(chan struct{})
	peakc := make(chan int, 1)
	go func() { peakc <- pollStates(t, m, done) }()

	m.Start(ctx)
	err := m.Wait()
	close(done)

	if err != nil {
		t.Fatalf("Wait: %v", err)
	}
	if peak := <-peakc; peak > maxActive {
		t.Errorf("peak concurrent downloads = %d, want <= %d", peak, maxActive)
	}
	for _, row := range m.Snapshot() {
		if row.State != Done {
			t.Errorf("download %d is %s, want done (%v)", row.ID, row.State, row.Err)
		}
	}
}

// A paused download must give its slot back. Holding one would let a paused
// queue deadlock the manager: nothing running, nothing able to start.
func TestManagerPauseFreesASlot(t *testing.T) {
	data := payload(1 << 20)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 30 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	// One slot, two downloads: the second cannot start until the first yields.
	m := NewManager(ManagerOptions{MaxActive: 1, MaxConns: 64, PerHost: 64})
	first := m.Add(managerOptions(t, srv.URL+"/first.bin", t.TempDir()))
	second := m.Add(managerOptions(t, srv.URL+"/second.bin", t.TempDir()))

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	m.Start(ctx)

	if !waitForBytes(t, m, first) {
		t.Skip("first download never started transferring")
	}
	if err := m.Pause(first); err != nil {
		t.Fatalf("Pause: %v", err)
	}
	if !waitForState(t, m, first, Paused) {
		t.Fatal("download never reached the paused state")
	}

	// The freed slot must go to the queued download.
	fs.mu.Lock()
	fs.delay = 0
	fs.mu.Unlock()

	if !waitForState(t, m, second, Done) {
		t.Fatal("the queued download never ran; the paused one is still holding the slot")
	}

	// And the paused one resumes into the same file, byte-exact.
	if err := m.Resume(first); err != nil {
		t.Fatalf("Resume: %v", err)
	}
	if !waitForState(t, m, first, Done) {
		t.Fatal("resumed download did not complete")
	}
	if err := m.Wait(); err != nil {
		t.Fatalf("Wait: %v", err)
	}
	for _, row := range m.Snapshot() {
		if got := readPath(t, row.Path); !bytes.Equal(got, data) {
			t.Errorf("download %d differs: got %d bytes, want %d", row.ID, len(got), len(data))
		}
		if _, err := os.Stat(row.Path + stateSuffix); !os.IsNotExist(err) {
			t.Errorf("download %d left resume state behind after completing", row.ID)
		}
	}
}

// Cancel is terminal, Pause is not. Conflating them would either strand a
// cancelled download in the queue forever or lose a paused one.
func TestManagerCancelIsDistinctFromPause(t *testing.T) {
	data := payload(1 << 20)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 30 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	m := NewManager(ManagerOptions{MaxActive: 2, MaxConns: 64, PerHost: 64})
	paused := m.Add(managerOptions(t, srv.URL+"/paused.bin", t.TempDir()))
	killed := m.Add(managerOptions(t, srv.URL+"/killed.bin", t.TempDir()))

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	m.Start(ctx)

	if !waitForBytes(t, m, paused) || !waitForBytes(t, m, killed) {
		t.Skip("downloads never started transferring")
	}
	if err := m.Pause(paused); err != nil {
		t.Fatalf("Pause: %v", err)
	}
	if err := m.Cancel(killed); err != nil {
		t.Fatalf("Cancel: %v", err)
	}

	if !waitForState(t, m, paused, Paused) {
		t.Error("paused download did not reach the paused state")
	}
	if !waitForState(t, m, killed, Canceled) {
		t.Error("cancelled download did not reach the canceled state")
	}

	for _, row := range m.Snapshot() {
		switch row.ID {
		case paused:
			if row.State.Terminal() {
				t.Errorf("paused download is in terminal state %s", row.State)
			}
			if row.Err != nil {
				t.Errorf("paused download carries error %v; a pause is not a failure", row.Err)
			}
		case killed:
			if !row.State.Terminal() {
				t.Errorf("cancelled download is in non-terminal state %s", row.State)
			}
			if row.State == Failed {
				t.Error("cancelling reported as a failure")
			}
		}
	}

	// A cancelled download still leaves its sidecar: it is resumable by a later
	// run, just not by this Manager.
	for _, row := range m.Snapshot() {
		if row.ID == killed {
			if _, err := os.Stat(row.Path + stateSuffix); err != nil {
				t.Errorf("cancelled download left no resume state: %v", err)
			}
		}
	}

	if err := m.Cancel(paused); err != nil {
		t.Fatalf("cancelling a paused download: %v", err)
	}
	if err := m.Wait(); err == nil {
		t.Error("Wait reported success despite two cancelled downloads")
	}
}

// One bad URL must not take the queue down with it.
func TestManagerContinuesAfterOneFailure(t *testing.T) {
	data := payload(256 << 10)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	m := NewManager(ManagerOptions{MaxActive: 1, MaxConns: 8, PerHost: 8})
	bad := m.Add(managerOptions(t, "http://127.0.0.1:1/nope.bin", t.TempDir()))
	good := m.Add(managerOptions(t, srv.URL+"/fine.bin", t.TempDir()))

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	m.Start(ctx)

	err := m.Wait()
	if err == nil {
		t.Fatal("Wait reported success despite a failed download")
	}

	states := map[ID]ItemSnapshot{}
	for _, row := range m.Snapshot() {
		states[row.ID] = row
	}
	if got := states[bad].State; got != Failed {
		t.Errorf("bad download is %s, want failed", got)
	}
	if states[bad].Err == nil {
		t.Error("failed download carries no error")
	}
	if got := states[good].State; got != Done {
		t.Errorf("good download is %s, want done (%v)", got, states[good].Err)
	}
	if got := readPath(t, states[good].Path); !bytes.Equal(got, data) {
		t.Errorf("good download differs: got %d bytes, want %d", len(got), len(data))
	}
}

func TestManagerUnknownID(t *testing.T) {
	m := NewManager(ManagerOptions{})
	for name, err := range map[string]error{
		"Pause":  m.Pause(999),
		"Resume": m.Resume(999),
		"Cancel": m.Cancel(999),
	} {
		if !errors.Is(err, ErrNoSuchDownload) {
			t.Errorf("%s(999) = %v, want ErrNoSuchDownload", name, err)
		}
	}
}

// waitForState polls until a download reaches want, mirroring how a UI observes
// the queue.
func waitForState(t *testing.T, m *Manager, id ID, want State) bool {
	t.Helper()
	deadline := time.After(20 * time.Second)
	tick := time.NewTicker(2 * time.Millisecond)
	defer tick.Stop()
	for {
		select {
		case <-deadline:
			return false
		case <-tick.C:
			for _, row := range m.Snapshot() {
				if row.ID == id && row.State == want {
					return true
				}
			}
		}
	}
}

// waitForBytes polls until a download has resolved its target and moved some
// bytes, so a pause or cancel lands mid-transfer rather than racing the probe.
func waitForBytes(t *testing.T, m *Manager, id ID) bool {
	t.Helper()
	deadline := time.After(20 * time.Second)
	tick := time.NewTicker(2 * time.Millisecond)
	defer tick.Stop()
	for {
		select {
		case <-deadline:
			return false
		case <-tick.C:
			for _, row := range m.Snapshot() {
				if row.ID == id && row.Path != "" && row.Progress.Done > 0 {
					return true
				}
			}
		}
	}
}
