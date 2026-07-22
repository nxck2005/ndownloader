package download

import (
	"crypto/tls"
	"net/http"
	"time"
)

// ClientOptions tunes the shared transport used by every request.
type ClientOptions struct {
	// ForceHTTP1 keeps workers on separate TCP connections. Over HTTP/2 they
	// would multiplex onto one connection and share a single congestion window
	// and flow-control budget, which erases most of the benefit of ranged
	// parallelism.
	ForceHTTP1            bool
	MaxIdleConnsPerHost   int
	ResponseHeaderTimeout time.Duration
}

func DefaultClientOptions() ClientOptions {
	return ClientOptions{
		ForceHTTP1:            true,
		MaxIdleConnsPerHost:   64,
		ResponseHeaderTimeout: 30 * time.Second,
	}
}

// NewClient builds the client used for probing and for every chunk fetch.
func NewClient(opts ClientOptions) *http.Client {
	// Clone DefaultTransport rather than building a zero-value Transport: the
	// zero value has no proxy support (ignores HTTP_PROXY), no HTTP/2, and
	// MaxIdleConnsPerHost of 2, which would thrash connections under N workers.
	t := http.DefaultTransport.(*http.Transport).Clone()

	if opts.MaxIdleConnsPerHost > 0 {
		t.MaxIdleConnsPerHost = opts.MaxIdleConnsPerHost
	}
	t.ResponseHeaderTimeout = opts.ResponseHeaderTimeout

	// Never let the transport negotiate gzip on our behalf. Byte ranges apply to
	// the encoded entity, so transparent decoding would desynchronise chunk
	// offsets from the bytes we write and silently corrupt the output.
	t.DisableCompression = true

	if opts.ForceHTTP1 {
		p := new(http.Protocols)
		p.SetHTTP1(true)
		t.Protocols = p
		t.ForceAttemptHTTP2 = false

		// Restricting Protocols alone is not enough: DefaultTransport's cloned
		// TLS config still advertises "h2" via ALPN, so the server would pick
		// HTTP/2 and we would try to parse HTTP/2 frames as HTTP/1 responses.
		// The ALPN list has to agree with the protocols we actually speak.
		if t.TLSClientConfig == nil {
			t.TLSClientConfig = &tls.Config{}
		} else {
			t.TLSClientConfig = t.TLSClientConfig.Clone()
		}
		t.TLSClientConfig.NextProtos = []string{"http/1.1"}
	}

	// No Client.Timeout: it caps total transfer time and would kill legitimate
	// long downloads. Cancellation comes from the context and the stall watchdog.
	return &http.Client{Transport: t}
}

// Limiter caps the number of in-flight requests, globally and per host.
type Limiter struct {
	global chan struct{}
}

func NewLimiter(max int) *Limiter {
	if max <= 0 {
		return &Limiter{}
	}
	return &Limiter{global: make(chan struct{}, max)}
}

func (l *Limiter) acquire() {
	if l == nil || l.global == nil {
		return
	}
	l.global <- struct{}{}
}

func (l *Limiter) release() {
	if l == nil || l.global == nil {
		return
	}
	<-l.global
}
