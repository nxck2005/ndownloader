package download

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"strconv"
	"strings"
)

// Target describes a remote file after the initial probe.
type Target struct {
	// URL is the final, post-redirect URL. Workers must use this: if each
	// worker followed its own redirect chain, expiring signed URLs or a
	// multi-backend load balancer could hand different workers bytes from
	// different files.
	URL       string
	Filename  string
	Size      int64 // -1 when the server did not tell us
	Resumable bool
	// Validator is an ETag (preferred) or Last-Modified, sent back as If-Range
	// so a chunk fetched after the content changed fails loudly.
	Validator string
}

// Probe issues a one-byte ranged GET to learn the size, filename, and whether
// the server supports range requests. HEAD is not used: plenty of servers
// misreport it.
func Probe(ctx context.Context, c *http.Client, rawurl string) (*Target, error) {
	res, err := probeRequest(ctx, c, rawurl, true)
	if err != nil {
		return nil, err
	}

	// 416 usually means the resource is empty; retry without a Range header so
	// we can still learn its metadata.
	if res.StatusCode == http.StatusRequestedRangeNotSatisfiable {
		res.Body.Close()
		if res, err = probeRequest(ctx, c, rawurl, false); err != nil {
			return nil, err
		}
	}
	defer res.Body.Close()

	if res.StatusCode > 299 {
		snippet, _ := io.ReadAll(io.LimitReader(res.Body, 512))
		return nil, fmt.Errorf("GET %s: status %d: %s",
			rawurl, res.StatusCode, strings.TrimSpace(string(snippet)))
	}

	t := &Target{
		URL:       res.Request.URL.String(),
		Size:      -1,
		Validator: validatorOf(res),
	}
	t.Filename = Filename(res, t.URL)

	if res.StatusCode == http.StatusPartialContent {
		if total, ok := parseContentRangeTotal(res.Header.Get("Content-Range")); ok {
			t.Size = total
			t.Resumable = true
		}
	} else if res.ContentLength >= 0 {
		// A plain 200 to a ranged request means ranges are ignored entirely.
		t.Size = res.ContentLength
	}

	return t, nil
}

func probeRequest(ctx context.Context, c *http.Client, rawurl string, ranged bool) (*http.Response, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, rawurl, nil)
	if err != nil {
		return nil, err
	}
	if ranged {
		req.Header.Set("Range", "bytes=0-0")
	}
	req.Header.Set("Accept-Encoding", "identity")

	res, err := c.Do(req)
	if err != nil {
		return nil, fmt.Errorf("probe %s: %w", rawurl, err)
	}
	return res, nil
}

func validatorOf(res *http.Response) string {
	if etag := res.Header.Get("ETag"); etag != "" {
		return etag
	}
	return res.Header.Get("Last-Modified")
}

// parseContentRangeTotal pulls N out of "bytes 0-0/N". A total of "*" means the
// server knows the range but not the length, which we cannot plan against.
func parseContentRangeTotal(v string) (int64, bool) {
	_, after, found := strings.Cut(v, "/")
	if !found {
		return 0, false
	}
	total, err := strconv.ParseInt(strings.TrimSpace(after), 10, 64)
	if err != nil || total < 0 {
		return 0, false
	}
	return total, true
}
