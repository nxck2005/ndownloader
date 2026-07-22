package download

import (
	"fmt"
	"mime"
	"net/http"
	"net/url"
	"os"
	"path"
	"path/filepath"
	"strings"
	"time"
)

// Filename decides what to call the downloaded file, preferring the server's
// Content-Disposition, then the URL path, then a dated fallback. Every result
// is sanitised — the header value is attacker-controlled.
func Filename(res *http.Response, rawurl string) string {
	if name := fromDisposition(res.Header.Get("Content-Disposition")); name != "" {
		return name
	}
	if name := fromURL(rawurl); name != "" {
		return name
	}
	return "download-" + time.Now().Format("2006-01-02")
}

func fromDisposition(header string) string {
	if header == "" {
		return ""
	}
	// ParseMediaType already decodes RFC 2231 extended values (filename*).
	// A malformed header is not fatal; we just fall through to the next source.
	_, params, err := mime.ParseMediaType(header)
	if err != nil {
		return ""
	}
	return sanitize(params["filename"])
}

func fromURL(rawurl string) string {
	u, err := url.Parse(rawurl)
	if err != nil {
		return ""
	}
	return sanitize(path.Base(u.Path))
}

// sanitize reduces an untrusted name to a single safe path element. Without
// this, a Content-Disposition of "../../../.bashrc" would write outside the
// destination directory.
func sanitize(name string) string {
	// Discard any directory portion first. Deleting separators instead would
	// turn "../../x" into "...x" rather than "x".
	name = strings.ReplaceAll(name, `\`, "/")
	if i := strings.LastIndex(name, "/"); i >= 0 {
		name = name[i+1:]
	}

	name = strings.Map(func(r rune) rune {
		if r < 0x20 || r == 0x7f {
			return -1
		}
		return r
	}, name)
	name = strings.TrimSpace(name)

	switch name {
	case "", ".", "..":
		return ""
	}
	return filepath.Base(name)
}

// UniquePath returns a path that does not collide with an existing file. A path
// whose resume state we already hold is returned as-is so downloads continue
// into the same file rather than forking a copy.
func UniquePath(dir, name string) string {
	full := filepath.Join(dir, name)
	if _, err := os.Stat(full); os.IsNotExist(err) {
		return full
	}
	if _, err := os.Stat(statePath(full)); err == nil {
		return full // an interrupted download of this file; resume into it
	}

	ext := filepath.Ext(name)
	stem := strings.TrimSuffix(name, ext)
	for i := 1; ; i++ {
		candidate := filepath.Join(dir, fmt.Sprintf("%s (%d)%s", stem, i, ext))
		if _, err := os.Stat(candidate); os.IsNotExist(err) {
			return candidate
		}
	}
}
