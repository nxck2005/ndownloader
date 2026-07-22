package download

import (
	"bytes"
	"context"
	"net/http"
	"net/http/httptest"
	"testing"
)

// A server that offers HTTP/2 over ALPN must not break us when we force
// HTTP/1.1. Restricting Transport.Protocols without also narrowing the TLS
// ALPN list lets the server select h2, after which the HTTP/1 code path reads
// h2 frames as a malformed response.
func TestForceHTTP1AgainstHTTP2Server(t *testing.T) {
	data := payload(256 << 10)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true}

	srv := httptest.NewUnstartedServer(fs)
	srv.EnableHTTP2 = true
	srv.StartTLS()
	defer srv.Close()

	client := NewClient(ClientOptions{ForceHTTP1: true, MaxIdleConnsPerHost: 8})
	trustTestServer(t, client, srv)

	opts := testOptions(t, srv.URL+"/over-h2.bin", t.TempDir())
	opts.Client = client

	d := New(opts)
	if err := d.Run(context.Background()); err != nil {
		t.Fatalf("Run against an HTTP/2-capable server: %v", err)
	}
	if got := readOutput(t, d); !bytes.Equal(got, data) {
		t.Fatalf("output differs: got %d bytes, want %d", len(got), len(data))
	}
}

// The same server must also work when we let HTTP/2 be negotiated.
func TestAllowHTTP2(t *testing.T) {
	data := payload(256 << 10)
	fs := &fakeServer{data: data, etag: `"v1"`, acceptRanges: true}

	srv := httptest.NewUnstartedServer(fs)
	srv.EnableHTTP2 = true
	srv.StartTLS()
	defer srv.Close()

	client := NewClient(ClientOptions{ForceHTTP1: false, MaxIdleConnsPerHost: 8})
	trustTestServer(t, client, srv)

	opts := testOptions(t, srv.URL+"/h2.bin", t.TempDir())
	opts.Client = client

	d := New(opts)
	if err := d.Run(context.Background()); err != nil {
		t.Fatalf("Run with HTTP/2 allowed: %v", err)
	}
	if got := readOutput(t, d); !bytes.Equal(got, data) {
		t.Fatalf("output differs: got %d bytes, want %d", len(got), len(data))
	}
}

// trustTestServer adds the test server's certificate without disturbing the
// ALPN settings NewClient configured — those are what is under test.
func trustTestServer(t *testing.T, c *http.Client, srv *httptest.Server) {
	t.Helper()
	tr := c.Transport.(*http.Transport)
	srvTr := srv.Client().Transport.(*http.Transport)
	tr.TLSClientConfig.RootCAs = srvTr.TLSClientConfig.RootCAs
}
