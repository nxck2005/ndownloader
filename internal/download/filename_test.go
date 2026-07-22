package download

import (
	"net/http"
	"strings"
	"testing"
	"time"
)

func TestFilename(t *testing.T) {
	dated := "download-" + time.Now().Format("2006-01-02")

	tests := []struct {
		name        string
		disposition string
		url         string
		want        string
	}{
		{"plain disposition", `attachment; filename="report.pdf"`, "http://x/y", "report.pdf"},
		{"rfc2231 encoded", `attachment; filename*=UTF-8''na%C3%AFve%20file.txt`, "http://x/y", "naïve file.txt"},
		{"traversal is stripped", `attachment; filename="../../../.bashrc"`, "http://x/y", ".bashrc"},
		{"absolute path is stripped", `attachment; filename="/etc/passwd"`, "http://x/y", "passwd"},
		{"backslash path is stripped", `attachment; filename="..\\..\\evil.exe"`, "http://x/y", "evil.exe"},
		{"control chars removed", "attachment; filename=\"a\x01b.txt\"", "http://x/y", "ab.txt"},
		{"dotdot alone falls through", `attachment; filename=".."`, "http://x/file.zip", "file.zip"},
		{"empty falls through", `attachment; filename=""`, "http://x/file.zip", "file.zip"},
		{"malformed header falls through", `attachment; filename=`, "http://x/file.zip", "file.zip"},
		{"no header uses url", "", "http://x/dir/song.mp3", "song.mp3"},
		{"query string ignored", "", "http://x/dir/song.mp3?token=abc", "song.mp3"},
		{"bare host falls back to date", "", "http://x/", dated},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			res := &http.Response{Header: http.Header{}}
			if tc.disposition != "" {
				res.Header.Set("Content-Disposition", tc.disposition)
			}
			if got := Filename(res, tc.url); got != tc.want {
				t.Errorf("Filename() = %q, want %q", got, tc.want)
			}
		})
	}
}

// A traversal attempt must never escape the destination directory, whatever
// form it arrives in.
func TestFilenameNeverEscapes(t *testing.T) {
	evil := []string{
		`attachment; filename="../../../../tmp/pwned"`,
		`attachment; filename="/../../pwned"`,
		`attachment; filename*=UTF-8''..%2F..%2Fpwned`,
	}
	for _, header := range evil {
		res := &http.Response{Header: http.Header{"Content-Disposition": {header}}}
		got := Filename(res, "http://x/y")
		if strings.ContainsAny(got, `/\`) || got == ".." || got == "." {
			t.Errorf("Filename(%q) = %q, which is not a safe single element", header, got)
		}
	}
}

func TestPlanChunks(t *testing.T) {
	// A size that is not a multiple of the chunk size must still be covered
	// exactly, with an inclusive final byte.
	chunks := planChunks(250, 100)
	if len(chunks) != 3 {
		t.Fatalf("got %d chunks, want 3", len(chunks))
	}
	if chunks[2].Start != 200 || chunks[2].End != 249 {
		t.Errorf("last chunk = %+v, want start 200 end 249", chunks[2])
	}

	var total int64
	for _, c := range chunks {
		total += c.Len()
	}
	if total != 250 {
		t.Errorf("chunks cover %d bytes, want 250", total)
	}

	if planChunks(0, 100) != nil {
		t.Error("zero size should plan no chunks")
	}
}

func TestParseContentRangeTotal(t *testing.T) {
	tests := []struct {
		in   string
		want int64
		ok   bool
	}{
		{"bytes 0-0/1234", 1234, true},
		{"bytes 0-0/*", 0, false}, // unknown total cannot be planned against
		{"", 0, false},
		{"garbage", 0, false},
	}
	for _, tc := range tests {
		got, ok := parseContentRangeTotal(tc.in)
		if got != tc.want || ok != tc.ok {
			t.Errorf("parseContentRangeTotal(%q) = %d,%t want %d,%t", tc.in, got, ok, tc.want, tc.ok)
		}
	}
}
