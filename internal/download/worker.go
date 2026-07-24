package download

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"time"
)

// errContentChanged means the remote file moved underneath us mid-download.
// It is never retried: every chunk already on disk is suspect.
var errContentChanged = errors.New("remote content changed during download")

// offsetWriter streams a response body straight to its place in the output file.
// Concurrent WriteAt at distinct offsets is safe (it maps to pwrite), which is
// what lets every worker share one file handle.
type offsetWriter struct {
	f      *os.File
	off    int64
	n      int64 // bytes written by the current attempt, for rollback on retry
	prog   *Progress
	worker int
}

func (w *offsetWriter) Write(p []byte) (int, error) {
	n, err := w.f.WriteAt(p, w.off)
	w.off += int64(n)
	w.n += int64(n)
	w.prog.add(w.worker, int64(n))
	return n, err
}

// fetchChunk downloads one chunk, retrying transient failures. Each retry
// restarts the chunk from its beginning, so the partial bytes counted by the
// failed attempt are rolled back first.
func (d *Download) fetchChunk(ctx context.Context, worker int, t *Target, c Chunk) error {
	var lastErr error
	for attempt := 0; attempt <= d.opts.MaxRetries; attempt++ {
		if attempt > 0 {
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-time.After(backoff(attempt)):
			}
		}

		written, err := d.tryChunk(ctx, worker, t, c)
		if err == nil {
			return nil
		}
		d.prog.add(worker, -written)

		if ctx.Err() != nil {
			return ctx.Err()
		}
		if !retryable(err) {
			return fmt.Errorf("chunk %d: %w", c.Index, err)
		}
		lastErr = err
	}
	return fmt.Errorf("chunk %d: giving up after %d retries: %w", c.Index, d.opts.MaxRetries, lastErr)
}

func (d *Download) tryChunk(ctx context.Context, worker int, t *Target, c Chunk) (int64, error) {
	// Keyed on the resolved post-redirect host, which is often a CDN rather than
	// the host the user typed.
	if err := d.opts.Limiter.acquire(ctx, d.targetHost()); err != nil {
		return 0, err
	}
	defer d.opts.Limiter.release(d.targetHost())

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, t.URL, nil)
	if err != nil {
		return 0, err
	}
	req.Header.Set("Range", fmt.Sprintf("bytes=%d-%d", c.Start, c.End))
	req.Header.Set("Accept-Encoding", "identity")
	if t.Validator != "" {
		// If-Range turns a changed file into a 200 instead of a silent splice of
		// bytes from a different version.
		req.Header.Set("If-Range", t.Validator)
	}

	res, err := d.opts.Client.Do(req)
	if err != nil {
		return 0, err
	}
	defer res.Body.Close()

	switch {
	case res.StatusCode == http.StatusPartialContent:
		// expected
	case res.StatusCode == http.StatusOK:
		// The server ignored our range, which for a resumable target means the
		// validator no longer matches.
		return 0, errContentChanged
	default:
		io.Copy(io.Discard, io.LimitReader(res.Body, 512))
		return 0, &statusError{code: res.StatusCode}
	}

	w := &offsetWriter{f: d.file, off: c.Start, prog: d.prog, worker: worker}
	n, err := io.Copy(w, io.LimitReader(res.Body, c.Len()))
	if err != nil {
		return w.n, err
	}
	if n != c.Len() {
		return w.n, fmt.Errorf("short chunk: got %d bytes, want %d", n, c.Len())
	}
	return w.n, nil
}

type statusError struct{ code int }

func (e *statusError) Error() string { return fmt.Sprintf("status %d", e.code) }

func retryable(err error) bool {
	if errors.Is(err, errContentChanged) || errors.Is(err, context.Canceled) {
		return false
	}
	var se *statusError
	if errors.As(err, &se) {
		return se.code >= 500 || se.code == http.StatusTooManyRequests
	}
	return true // transport and I/O errors are worth another attempt
}

func backoff(attempt int) time.Duration {
	d := time.Duration(1<<uint(attempt-1)) * 500 * time.Millisecond
	if d > 8*time.Second {
		d = 8 * time.Second
	}
	return d
}
