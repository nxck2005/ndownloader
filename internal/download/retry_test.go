package download

import (
	"bytes"
	"context"
	"errors"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestManagerRetryRequeuesAFailedDownload(t *testing.T) {
	data := payload(512 << 10)
	// Every request after the probe answers 500, so the download fails outright.
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, failFrom: 1}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	m := NewManager(ManagerOptions{MaxActive: 1, MaxConns: 8, PerHost: 8})
	id := m.Add(managerOptions(t, srv.URL+"/flaky.bin", t.TempDir()))

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	m.Start(ctx)

	if err := m.Wait(); err == nil {
		t.Fatal("expected the first attempt to fail")
	}
	if !waitForState(t, m, id, Failed) {
		t.Fatal("download did not reach the failed state")
	}

	// Heal the server and retry.
	fs.mu.Lock()
	fs.failFrom = 0
	fs.mu.Unlock()

	if err := m.Retry(id); err != nil {
		t.Fatalf("Retry: %v", err)
	}
	if !waitForState(t, m, id, Done) {
		t.Fatal("retried download did not complete")
	}

	rows := m.Snapshot()
	if got := readPath(t, rows[0].Path); !bytes.Equal(got, data) {
		t.Fatalf("retried output differs: got %d bytes, want %d", len(got), len(data))
	}
	if rows[0].Err != nil {
		t.Errorf("retried download still carries its old error: %v", rows[0].Err)
	}
}

// canceled is sticky on the item. If Retry does not clear it, the item goroutine
// re-marks the download Canceled the instant its next attempt finishes — so the
// retry appears to run, transfers every byte, and then reports as cancelled.
func TestManagerRetryClearsTheCanceledFlag(t *testing.T) {
	data := payload(1 << 20)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 30 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	m := NewManager(ManagerOptions{MaxActive: 1, MaxConns: 64, PerHost: 64})
	id := m.Add(managerOptions(t, srv.URL+"/cancelled.bin", t.TempDir()))

	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	m.Start(ctx)

	if !waitForBytes(t, m, id) {
		t.Skip("download never started transferring")
	}
	if err := m.Cancel(id); err != nil {
		t.Fatalf("Cancel: %v", err)
	}
	if !waitForState(t, m, id, Canceled) {
		t.Fatal("download did not reach the canceled state")
	}

	fs.mu.Lock()
	fs.delay = 0
	fs.mu.Unlock()

	if err := m.Retry(id); err != nil {
		t.Fatalf("Retry: %v", err)
	}
	if !waitForState(t, m, id, Done) {
		t.Fatal("retried download did not reach done; the canceled flag is still set")
	}
	if got := readPath(t, m.Snapshot()[0].Path); !bytes.Equal(got, data) {
		t.Fatalf("retried output differs: got %d bytes, want %d", len(got), len(data))
	}
}

// Retrying a completed download has nothing to resume from, so it forks rather
// than overwriting a good file. Surprising, but never destructive.
func TestManagerRetryOfDoneForksTheFilename(t *testing.T) {
	data := payload(256 << 10)
	dir := t.TempDir()
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	m := NewManager(ManagerOptions{MaxActive: 1, MaxConns: 8, PerHost: 8})
	id := m.Add(managerOptions(t, srv.URL+"/once.bin", dir))

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	m.Start(ctx)

	if err := m.Wait(); err != nil {
		t.Fatalf("Wait: %v", err)
	}
	first := m.Snapshot()[0].Path

	if err := m.Retry(id); err != nil {
		t.Fatalf("Retry: %v", err)
	}
	if !waitForState(t, m, id, Done) {
		t.Fatal("retried download did not complete")
	}

	second := m.Snapshot()[0].Path
	if second == first {
		t.Fatalf("retry reused %q; a completed file must not be overwritten", first)
	}
	if want := filepath.Join(dir, "once (1).bin"); second != want {
		t.Errorf("retry wrote to %q, want %q", second, want)
	}
	// Both files must be intact: the original was not touched.
	if got := readPath(t, first); !bytes.Equal(got, data) {
		t.Error("the original file was disturbed by the retry")
	}
	if got := readPath(t, second); !bytes.Equal(got, data) {
		t.Error("the retried file differs from the source")
	}
}

func TestManagerRetryRejectsUnsettledDownloads(t *testing.T) {
	data := payload(1 << 20)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 30 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	m := NewManager(ManagerOptions{MaxActive: 1, MaxConns: 64, PerHost: 64})
	running := m.Add(managerOptions(t, srv.URL+"/running.bin", t.TempDir()))
	queued := m.Add(managerOptions(t, srv.URL+"/queued.bin", t.TempDir()))

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	m.Start(ctx)

	if !waitForBytes(t, m, running) {
		t.Skip("download never started transferring")
	}
	if err := m.Retry(running); err == nil {
		t.Error("Retry accepted a running download")
	}
	if err := m.Retry(queued); err == nil {
		t.Error("Retry accepted a queued download")
	}
	if err := m.Retry(9999); !errors.Is(err, ErrNoSuchDownload) {
		t.Errorf("Retry(9999) = %v, want ErrNoSuchDownload", err)
	}

	// The rejections must be inert.
	for _, row := range m.Snapshot() {
		if row.State == Failed {
			t.Errorf("download %d failed after a rejected retry: %v", row.ID, row.Err)
		}
	}

	m.Cancel(running)
	m.Cancel(queued)
}

// A retried download must not leave the sidecar behind once it finally
// completes, or the next run of the same command would try to resume a file
// that is already whole.
func TestManagerRetryCleansUpStateOnSuccess(t *testing.T) {
	data := payload(512 << 10)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, failFrom: 1}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	m := NewManager(ManagerOptions{MaxActive: 1, MaxConns: 8, PerHost: 8})
	id := m.Add(managerOptions(t, srv.URL+"/tidy.bin", t.TempDir()))

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	m.Start(ctx)

	if err := m.Wait(); err == nil {
		t.Fatal("expected the first attempt to fail")
	}
	path := m.Snapshot()[0].Path
	if _, err := os.Stat(path + stateSuffix); err != nil {
		t.Fatalf("failed download left no resume state: %v", err)
	}

	fs.mu.Lock()
	fs.failFrom = 0
	fs.mu.Unlock()

	if err := m.Retry(id); err != nil {
		t.Fatalf("Retry: %v", err)
	}
	if !waitForState(t, m, id, Done) {
		t.Fatal("retried download did not complete")
	}
	if _, err := os.Stat(path + stateSuffix); !os.IsNotExist(err) {
		t.Error("resume state survived a successful retry")
	}
}
