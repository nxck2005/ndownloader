package download

import (
	"bytes"
	"context"
	"net/http/httptest"
	"sync"
	"testing"
	"time"
)

// The cap only means anything when one Limiter is shared. Two downloads against
// the same host must not exceed the per-host budget between them — before this,
// the limiter was built per Download and could never bind.
func TestLimiterPerHostCap(t *testing.T) {
	const perHost = 2

	data := payload(1 << 20) // 16 chunks at 64 KiB
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 5 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	limiter := NewLimiter(16, perHost)

	var wg sync.WaitGroup
	errs := make(chan error, 2)
	for i := 0; i < 2; i++ {
		opts := testOptions(t, srv.URL+"/shared.bin", t.TempDir())
		opts.Limiter = limiter

		wg.Add(1)
		go func() {
			defer wg.Done()
			d := New(opts)
			if err := d.Run(context.Background()); err != nil {
				errs <- err
				return
			}
			if got := readOutput(t, d); !bytes.Equal(got, data) {
				t.Errorf("output differs: got %d bytes, want %d", len(got), len(data))
			}
		}()
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Fatalf("Run: %v", err)
	}

	if _, maxInflight, _ := fs.stats(); maxInflight > perHost {
		t.Errorf("peak concurrent requests to the host = %d, want <= %d", maxInflight, perHost)
	}
}

// The global budget spans hosts, so no single server can observe it; two servers
// share one counter. Two ports are two hosts as far as the limiter is concerned.
func TestLimiterGlobalCapAcrossHosts(t *testing.T) {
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

	limiter := NewLimiter(global, 8)

	var wg sync.WaitGroup
	errs := make(chan error, len(srvs))
	for _, srv := range srvs {
		opts := testOptions(t, srv.URL+"/global.bin", t.TempDir())
		opts.Limiter = limiter

		wg.Add(1)
		go func() {
			defer wg.Done()
			if err := New(opts).Run(context.Background()); err != nil {
				errs <- err
			}
		}()
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Fatalf("Run: %v", err)
	}

	if peak := shared.peak(); peak > global {
		t.Errorf("peak concurrent requests across hosts = %d, want <= %d", peak, global)
	}
}

// A cancelled download must not leave workers parked on a semaphore, and losing
// the race for a global token must not strand the host token that was already
// taken — that leak would shrink the host budget on every cancellation.
func TestLimiterAcquireRespectsContext(t *testing.T) {
	l := NewLimiter(1, 1)

	if err := l.acquire(context.Background(), "example.com"); err != nil {
		t.Fatalf("first acquire: %v", err)
	}

	// Budget exhausted: a cancelled context must return rather than block.
	ctx, cancel := context.WithCancel(context.Background())
	cancel()

	done := make(chan error, 1)
	go func() { done <- l.acquire(ctx, "example.com") }()

	select {
	case err := <-done:
		if err == nil {
			t.Fatal("acquire on a cancelled context succeeded; the cap was exceeded")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("acquire blocked on a cancelled context")
	}

	// The failed attempt must have left the budget exactly as it found it.
	l.release("example.com")
	if err := l.acquire(context.Background(), "example.com"); err != nil {
		t.Fatalf("acquire after release: %v", err)
	}
	l.release("example.com")
}

// hostOf keys the per-host budget, so a redirect to a CDN must land in a
// different pool than the host the user typed.
func TestHostOf(t *testing.T) {
	cases := []struct {
		in, want string
	}{
		{"https://example.com/a/b.bin", "example.com"},
		{"http://127.0.0.1:8080/x", "127.0.0.1:8080"},
		{"https://cdn.example.net:443/signed?exp=1", "cdn.example.net:443"},
		{"://nonsense", ""},
	}
	for _, c := range cases {
		if got := hostOf(c.in); got != c.want {
			t.Errorf("hostOf(%q) = %q, want %q", c.in, got, c.want)
		}
	}
}
