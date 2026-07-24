package download

import (
	"context"
	"crypto/tls"
	"net/http"
	"net/url"
	"sync"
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

// Limiter caps in-flight requests: a total across every Download that shares the
// same instance, and a separate budget per host. It only means anything when one
// instance is shared — a Limiter built per Download would cap that download at
// its own worker count and never bind. A nil *Limiter, a zero global, and a zero
// perHost each mean "no cap" for that dimension, so callers that own a single
// download can leave Options.Limiter unset and rely on Threads.
type Limiter struct {
	global  chan struct{}
	perHost int

	mu    sync.Mutex
	hosts map[string]chan struct{}
}

func NewLimiter(global, perHost int) *Limiter {
	l := &Limiter{perHost: perHost}
	if global > 0 {
		l.global = make(chan struct{}, global)
	}
	if perHost > 0 {
		l.hosts = make(map[string]chan struct{})
	}
	return l
}

// acquire takes a host token first and a global one second, and every caller
// must use that order. Taking the global token first would let one busy host
// hold the whole global budget while its own workers queue on the host cap,
// starving every other host; one consistent order is also what keeps this
// deadlock-free.
//
// It returns ctx.Err() rather than blocking forever, so a cancelled download
// does not leave workers parked on a semaphore.
func (l *Limiter) acquire(ctx context.Context, host string) error {
	if l == nil {
		return nil
	}

	h := l.hostChan(host)
	if h != nil {
		select {
		case h <- struct{}{}:
		case <-ctx.Done():
			return ctx.Err()
		}
	}

	if l.global != nil {
		select {
		case l.global <- struct{}{}:
		case <-ctx.Done():
			// Undo the partial acquisition; otherwise the host budget leaks a
			// token on every cancellation.
			if h != nil {
				<-h
			}
			return ctx.Err()
		}
	}
	return nil
}

func (l *Limiter) release(host string) {
	if l == nil {
		return
	}
	if l.global != nil {
		<-l.global
	}
	if h := l.hostChan(host); h != nil {
		<-h
	}
}

// hostChan returns the token pool for a host, creating it on first use. Pools
// are never reclaimed: the map is bounded by the number of distinct hosts in a
// session, which is not worth refcounting.
func (l *Limiter) hostChan(host string) chan struct{} {
	if l.perHost <= 0 || host == "" {
		return nil
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.hosts == nil {
		l.hosts = make(map[string]chan struct{})
	}
	h, ok := l.hosts[host]
	if !ok {
		h = make(chan struct{}, l.perHost)
		l.hosts[host] = h
	}
	return h
}

// hostOf keys the per-host budget. URL.Host includes the port, which is what we
// want: two ports on one machine are two servers as far as concurrency goes.
func hostOf(rawurl string) string {
	u, err := url.Parse(rawurl)
	if err != nil {
		return ""
	}
	return u.Host
}
