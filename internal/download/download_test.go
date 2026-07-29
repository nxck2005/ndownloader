package download

import (
	"bytes"
	"compress/gzip"
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"
)

// fakeServer models the server behaviours the engine has to survive: range
// support or the lack of it, opportunistic gzip, mid-download content changes,
// and transient failures.
type fakeServer struct {
	data []byte
	etag string

	acceptRanges  bool
	gzipIfOffered bool
	delay         time.Duration

	failFrom        int // after N served requests, return 500 (0 = never)
	changeEtagAfter int // after N served requests, rotate the ETag (0 = never)
	hangAfter       int // write N bytes of the body, then hang (0 = never)

	// shared counts inflight requests across several servers, so a test can
	// observe a global cap that no single server can see.
	shared *inflight

	mu             sync.Mutex
	served         int
	inflight       int
	maxInflight    int
	acceptEncoding []string
}

// inflight is a high-water mark of concurrent requests.
type inflight struct {
	mu  sync.Mutex
	cur int
	max int
}

func (c *inflight) enter() {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.cur++
	if c.cur > c.max {
		c.max = c.cur
	}
}

func (c *inflight) leave() {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.cur--
}

func (c *inflight) peak() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.max
}

func (s *fakeServer) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	s.mu.Lock()
	s.served++
	n := s.served
	s.inflight++
	if s.inflight > s.maxInflight {
		s.maxInflight = s.inflight
	}
	s.acceptEncoding = append(s.acceptEncoding, r.Header.Get("Accept-Encoding"))
	etag := s.etag
	if s.changeEtagAfter > 0 && n > s.changeEtagAfter {
		etag = `"rotated"`
	}
	// Snapshot the behaviour knobs under the lock. Tests flip these mid-run (to
	// heal a failing server, or to stop stalling a resumed attempt), and requests
	// from the previous attempt may still be draining when they do.
	delay, failFrom, hangAfter := s.delay, s.failFrom, s.hangAfter
	s.mu.Unlock()

	if s.shared != nil {
		s.shared.enter()
		defer s.shared.leave()
	}

	defer func() {
		s.mu.Lock()
		s.inflight--
		s.mu.Unlock()
	}()

	// Never delay the probe (request 1), only the chunk fetches; tests that
	// want a slow transfer still need to reach the download phase promptly.
	if delay > 0 && n > 1 {
		time.Sleep(delay)
	}
	if failFrom > 0 && n > failFrom {
		w.WriteHeader(http.StatusInternalServerError)
		return
	}

	// Like delay, hanging never applies to the probe (request 1), so tests still
	// reach the download phase.
	if n <= 1 {
		hangAfter = 0
	}

	if !s.acceptRanges {
		s.serveWhole(w, r, hangAfter)
		return
	}

	w.Header().Set("Accept-Ranges", "bytes")
	w.Header().Set("ETag", etag)

	rangeHeader := r.Header.Get("Range")
	if rangeHeader == "" {
		s.serveWhole(w, r, hangAfter)
		return
	}
	// A stale If-Range means the client's view of the file is out of date;
	// answer with the whole (new) entity, exactly as RFC 9110 requires.
	if ir := r.Header.Get("If-Range"); ir != "" && ir != etag {
		s.serveWhole(w, r, hangAfter)
		return
	}

	start, end, ok := parseRange(rangeHeader, int64(len(s.data)))
	if !ok {
		w.WriteHeader(http.StatusRequestedRangeNotSatisfiable)
		return
	}
	w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", start, end, len(s.data)))
	w.Header().Set("Content-Length", strconv.FormatInt(end-start+1, 10))
	w.WriteHeader(http.StatusPartialContent)
	if hangAfter > 0 {
		s.hangBody(w, r, s.data[start:end+1], hangAfter)
		return
	}
	w.Write(s.data[start : end+1])
}

// hangBody writes a prefix of the body, flushes so the client counts real
// progress, then goes quiet — the shape of a connection that dies mid-transfer.
// It blocks on the request context rather than sleeping, so cancelling the
// download actually reaps the handler instead of leaking it past the test.
func (s *fakeServer) hangBody(w http.ResponseWriter, r *http.Request, body []byte, hangAfter int) {
	w.Write(body[:min(hangAfter, len(body))])
	if f, ok := w.(http.Flusher); ok {
		f.Flush()
	}
	<-r.Context().Done()
}

func (s *fakeServer) serveWhole(w http.ResponseWriter, r *http.Request, hangAfter int) {
	if s.gzipIfOffered && strings.Contains(r.Header.Get("Accept-Encoding"), "gzip") {
		w.Header().Set("Content-Encoding", "gzip")
		w.WriteHeader(http.StatusOK)
		zw := gzip.NewWriter(w)
		zw.Write(s.data)
		zw.Close()
		return
	}
	w.Header().Set("Content-Length", strconv.Itoa(len(s.data)))
	w.WriteHeader(http.StatusOK)
	if hangAfter > 0 {
		s.hangBody(w, r, s.data, hangAfter)
		return
	}
	w.Write(s.data)
}

func (s *fakeServer) stats() (served, maxInflight int, encodings []string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.served, s.maxInflight, append([]string(nil), s.acceptEncoding...)
}

func parseRange(h string, size int64) (start, end int64, ok bool) {
	spec, found := strings.CutPrefix(h, "bytes=")
	if !found {
		return 0, 0, false
	}
	lo, hi, found := strings.Cut(spec, "-")
	if !found {
		return 0, 0, false
	}
	var err error
	if start, err = strconv.ParseInt(lo, 10, 64); err != nil {
		return 0, 0, false
	}
	if hi == "" {
		end = size - 1
	} else if end, err = strconv.ParseInt(hi, 10, 64); err != nil {
		return 0, 0, false
	}
	if start >= size {
		return 0, 0, false
	}
	if end >= size {
		end = size - 1
	}
	return start, end, start <= end
}

func payload(n int) []byte {
	b := make([]byte, n)
	for i := range b {
		b[i] = byte(i*7 + i/251) // deterministic, non-repeating enough to catch splices
	}
	return b
}

func testOptions(t *testing.T, url, dir string) Options {
	t.Helper()
	return Options{
		URL:        url,
		Dir:        dir,
		Threads:    8,
		ChunkSize:  64 << 10,
		MaxRetries: 1,
		Client:     NewClient(DefaultClientOptions()),
	}
}

func readOutput(t *testing.T, d *Download) []byte {
	t.Helper()
	_, path := d.Info()
	return readPath(t, path)
}

func readPath(t *testing.T, path string) []byte {
	t.Helper()
	got, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("reading output: %v", err)
	}
	return got
}

func TestParallelRangedDownload(t *testing.T) {
	data := payload(1 << 20) // 16 chunks at 64 KiB
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 10 * time.Millisecond}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	d := New(testOptions(t, srv.URL+"/big.bin", t.TempDir()))
	if err := d.Run(context.Background()); err != nil {
		t.Fatalf("Run: %v", err)
	}

	if got := readOutput(t, d); !bytes.Equal(got, data) {
		t.Fatalf("output differs: got %d bytes, want %d", len(got), len(data))
	}

	served, maxInflight, _ := fs.stats()
	if maxInflight < 2 {
		t.Errorf("max concurrent requests = %d, want >1 (workers did not run in parallel)", maxInflight)
	}
	if served < 16 {
		t.Errorf("served %d requests, expected at least 16 chunks + probe", served)
	}

	target, _ := d.Info()
	if !target.Resumable || target.Size != int64(len(data)) {
		t.Errorf("target = %+v, want resumable with size %d", target, len(data))
	}
}

func TestSingleStreamFallback(t *testing.T) {
	data := payload(300 << 10)
	fs := &fakeServer{data: data, acceptRanges: false}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	d := New(testOptions(t, srv.URL+"/plain.bin", t.TempDir()))
	if err := d.Run(context.Background()); err != nil {
		t.Fatalf("Run: %v", err)
	}

	if got := readOutput(t, d); !bytes.Equal(got, data) {
		t.Fatalf("fallback output differs: got %d bytes, want %d", len(got), len(data))
	}
	if target, _ := d.Info(); target.Resumable {
		t.Error("target reported resumable despite no Accept-Ranges")
	}
}

// The transport must never negotiate gzip on our behalf: byte ranges apply to
// the encoded entity, so transparent decoding would desynchronise chunk offsets
// from the bytes written and silently corrupt the file.
func TestNoTransparentGzip(t *testing.T) {
	data := payload(512 << 10)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, gzipIfOffered: true}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	d := New(testOptions(t, srv.URL+"/maybe-gzip.bin", t.TempDir()))
	if err := d.Run(context.Background()); err != nil {
		t.Fatalf("Run: %v", err)
	}

	if got := readOutput(t, d); !bytes.Equal(got, data) {
		t.Fatalf("output differs: got %d bytes, want %d", len(got), len(data))
	}

	_, _, encodings := fs.stats()
	if len(encodings) == 0 {
		t.Fatal("server recorded no requests")
	}
	for i, enc := range encodings {
		if enc != "identity" {
			t.Errorf("request %d sent Accept-Encoding %q, want %q", i, enc, "identity")
		}
	}
}

// A file that changes underneath us must fail loudly rather than produce a
// plausible-looking splice of two versions.
func TestContentChangedMidDownload(t *testing.T) {
	data := payload(1 << 20)
	fs := &fakeServer{
		data: data, etag: `"v1"`, acceptRanges: true,
		delay:           5 * time.Millisecond,
		changeEtagAfter: 3,
	}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	d := New(testOptions(t, srv.URL+"/moving.bin", t.TempDir()))
	err := d.Run(context.Background())
	if err == nil {
		t.Fatal("expected an error when the ETag changed mid-download, got nil")
	}
	if !errors.Is(err, errContentChanged) {
		t.Fatalf("error = %v, want errContentChanged", err)
	}
}

func TestResumeAfterFailure(t *testing.T) {
	data := payload(1 << 20) // 16 chunks
	dir := t.TempDir()

	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, failFrom: 5}
	srv := httptest.NewServer(fs)
	defer srv.Close()
	url := srv.URL + "/resume.bin"

	// First run dies partway through.
	d1 := New(testOptions(t, url, dir))
	if err := d1.Run(context.Background()); err == nil {
		t.Fatal("expected the first run to fail")
	}

	_, path := d1.Info()
	if _, err := os.Stat(path + stateSuffix); err != nil {
		t.Fatalf("no resume state written: %v", err)
	}
	partial := d1.Snapshot().Done
	if partial == 0 {
		t.Fatal("first run completed no chunks; resume would be untested")
	}

	// Second run against a healthy server must reuse that progress.
	fs.mu.Lock()
	fs.failFrom = 0
	fs.served = 0
	fs.mu.Unlock()

	d2 := New(testOptions(t, url, dir))
	if err := d2.Run(context.Background()); err != nil {
		t.Fatalf("resumed run: %v", err)
	}

	if _, resumedPath := d2.Info(); resumedPath != path {
		t.Fatalf("resumed into %q, want the original %q", resumedPath, path)
	}
	if got := readOutput(t, d2); !bytes.Equal(got, data) {
		t.Fatalf("resumed output differs: got %d bytes, want %d", len(got), len(data))
	}
	if _, err := os.Stat(path + stateSuffix); !os.IsNotExist(err) {
		t.Error("resume state should be removed after a successful download")
	}

	// The whole point: the resumed run refetched less than the whole file.
	served, _, _ := fs.stats()
	if served >= 17 {
		t.Errorf("resumed run made %d requests; it refetched chunks it already had", served)
	}
}

// Run may be called twice on the same Download to resume it. The second attempt
// re-adds the chunks the sidecar records as complete, so without a per-attempt
// counter reset those bytes are counted once by each attempt and Done overshoots
// Total — a progress bar past 100% and a meaningless rate, on a file that is
// nonetheless correct on disk.
func TestResumeDoesNotDoubleCountProgress(t *testing.T) {
	data := payload(1 << 20) // 16 chunks at 64 KiB
	dir := t.TempDir()

	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, failFrom: 5}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	d := New(testOptions(t, srv.URL+"/rerun.bin", dir))
	if err := d.Run(context.Background()); err == nil {
		t.Fatal("expected the first attempt to fail")
	}
	partial := d.Snapshot().Done
	if partial == 0 {
		t.Fatal("first attempt completed no chunks; the double-count would be untested")
	}

	fs.mu.Lock()
	fs.failFrom = 0
	fs.mu.Unlock()

	// Same object, second attempt.
	if err := d.Run(context.Background()); err != nil {
		t.Fatalf("second attempt: %v", err)
	}

	s := d.Snapshot()
	if s.Done != int64(len(data)) {
		t.Errorf("Done = %d, want %d (resumed bytes counted twice)", s.Done, len(data))
	}
	if s.Total != int64(len(data)) {
		t.Errorf("Total = %d, want %d", s.Total, len(data))
	}
	var workerSum int64
	for _, w := range s.Workers {
		workerSum += w
	}
	if workerSum > int64(len(data)) {
		t.Errorf("per-worker bytes sum to %d, want <= %d", workerSum, len(data))
	}
	if got := readOutput(t, d); !bytes.Equal(got, data) {
		t.Fatalf("output differs: got %d bytes, want %d", len(got), len(data))
	}
}

// Elapsed must stop when the download does. A counter that keeps running turns
// every derived figure stale: a completed file's average rate decays towards
// zero for as long as the process lives, which in a queue means the first file
// finished looks slower the longer the rest of the queue takes.
func TestElapsedStopsWhenTheDownloadDoes(t *testing.T) {
	data := payload(256 << 10)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true}
	srv := httptest.NewServer(fs)
	defer srv.Close()

	d := New(testOptions(t, srv.URL+"/quick.bin", t.TempDir()))
	if err := d.Run(context.Background()); err != nil {
		t.Fatalf("Run: %v", err)
	}

	first := d.Snapshot().Elapsed
	time.Sleep(50 * time.Millisecond)
	if second := d.Snapshot().Elapsed; second != first {
		t.Errorf("Elapsed moved after completion: %v then %v", first, second)
	}
	if first <= 0 {
		t.Errorf("Elapsed = %v, want a positive duration", first)
	}

	// A resumed attempt starts the clock again rather than inheriting the frozen
	// one; otherwise Elapsed would be stuck at the first attempt's value forever.
	if err := d.Run(context.Background()); err != nil {
		t.Fatalf("second Run: %v", err)
	}
	if again := d.Snapshot().Elapsed; again <= 0 {
		t.Errorf("Elapsed after a second attempt = %v, want a positive duration", again)
	}
}

func TestUniquePathAvoidsClobbering(t *testing.T) {
	dir := t.TempDir()
	existing := filepath.Join(dir, "file.txt")
	if err := os.WriteFile(existing, []byte("original"), 0o644); err != nil {
		t.Fatal(err)
	}

	got := UniquePath(dir, "file.txt")
	if got == existing {
		t.Fatalf("UniquePath returned the existing file %q; it would be overwritten", got)
	}
	if want := filepath.Join(dir, "file (1).txt"); got != want {
		t.Errorf("UniquePath = %q, want %q", got, want)
	}

	// But a file with resume state alongside it is ours to continue into.
	if err := os.WriteFile(existing+stateSuffix, []byte("{}"), 0o644); err != nil {
		t.Fatal(err)
	}
	if got := UniquePath(dir, "file.txt"); got != existing {
		t.Errorf("UniquePath = %q, want %q so the interrupted download resumes", got, existing)
	}
}

// An interrupt before any chunk finishes must still leave a resume record.
// Truncate() gives the file its final size immediately, so without the sidecar
// the next run cannot tell a preallocated file from a finished one and would
// sidestep it as a name collision, silently abandoning the partial download.
func TestInterruptBeforeAnyChunkCompletes(t *testing.T) {
	data := payload(1 << 20)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true, delay: 2 * time.Second}
	srv := httptest.NewServer(fs)
	defer srv.Close()
	dir := t.TempDir()

	opts := testOptions(t, srv.URL+"/slow.bin", dir)
	opts.ChunkSize = 1 << 20 // one chunk, guaranteed unfinished

	d := New(opts)
	ctx, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
	defer cancel()

	if err := d.Run(ctx); err == nil {
		t.Fatal("expected the interrupted run to fail")
	}

	_, path := d.Info()
	if _, err := os.Stat(path); err != nil {
		t.Fatalf("preallocated file missing: %v", err)
	}
	if _, err := os.Stat(path + stateSuffix); err != nil {
		t.Fatalf("no resume state after interrupt: %v", err)
	}
	if d.Snapshot().Done != 0 {
		t.Fatalf("expected no completed bytes, got %d", d.Snapshot().Done)
	}

	// The next run must target the same file rather than "name (1).ext".
	if got := UniquePath(dir, filepath.Base(path)); got != path {
		t.Errorf("next run would write to %q, abandoning the partial download at %q", got, path)
	}
}
