package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/nxck2005/ndownloader/internal/download"
	"github.com/nxck2005/ndownloader/internal/ui"
)

func main() {
	if err := run(); err != nil {
		fmt.Fprintf(os.Stderr, "ndownloader: %v\n", err)
		os.Exit(1)
	}
}

func run() error {
	var (
		threads   = flag.Int("n", download.DefaultThreads, "number of parallel download workers")
		maxConns  = flag.Int("max-conns", 0, "total in-flight requests across all downloads (0 = same as -n)")
		perHost   = flag.Int("per-host", 0, "in-flight requests per host (0 = same as -n)")
		chunk     = flag.String("chunk", "4M", "chunk size (e.g. 512K, 4M, 1G)")
		dir       = flag.String("d", ".", "destination directory")
		retries   = flag.Int("retries", 3, "retries per chunk before giving up")
		stall     = flag.Duration("stall", 60*time.Second, "abort if no bytes arrive for this long")
		allowH2   = flag.Bool("http2", false, "allow HTTP/2 (workers then share one TCP connection)")
		showFlags = flag.Bool("v", false, "print the resolved target before downloading")
	)
	flag.Usage = func() {
		fmt.Fprintf(os.Stderr, "usage: ndownloader [flags] <url>\n\n")
		flag.PrintDefaults()
	}
	flag.Parse()

	if flag.NArg() != 1 {
		flag.Usage()
		return errors.New("exactly one URL is required")
	}

	chunkSize, err := parseSize(*chunk)
	if err != nil {
		return fmt.Errorf("bad -chunk value: %w", err)
	}

	// SIGINT/SIGTERM cancel the context, which lets the engine flush its resume
	// state so Ctrl-C leaves a download that can be continued.
	ctx, stopSignals := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stopSignals()

	client := download.NewClient(download.ClientOptions{
		ForceHTTP1:            !*allowH2,
		MaxIdleConnsPerHost:   *threads * 2,
		ResponseHeaderTimeout: 30 * time.Second,
	})

	// One Limiter, shared by every Download. With a single download the defaults
	// match the worker count and so never bind; the caps exist for the point
	// where a queue runs several downloads at once.
	if *maxConns <= 0 {
		*maxConns = *threads
	}
	if *perHost <= 0 {
		*perHost = *threads
	}
	limiter := download.NewLimiter(*maxConns, *perHost)

	d := download.New(download.Options{
		URL:          flag.Arg(0),
		Dir:          *dir,
		Threads:      *threads,
		ChunkSize:    chunkSize,
		MaxRetries:   *retries,
		StallTimeout: *stall,
		Client:       client,
		Limiter:      limiter,
	})

	renderCtx, stopRender := context.WithCancel(context.Background())
	go ui.Render(renderCtx, os.Stderr, d, 100*time.Millisecond)

	runErr := d.Run(ctx)
	stopRender()

	if *showFlags {
		target, path := d.Info()
		fmt.Fprintf(os.Stderr, "url=%s resumable=%t size=%d path=%s\n",
			target.URL, target.Resumable, target.Size, path)
	}

	ui.Final(os.Stderr, d, runErr)
	return runErr
}

// parseSize accepts a plain byte count or a K/M/G suffix.
func parseSize(s string) (int64, error) {
	s = strings.TrimSpace(strings.ToUpper(s))
	if s == "" {
		return 0, errors.New("empty")
	}

	mult := int64(1)
	switch s[len(s)-1] {
	case 'K':
		mult, s = 1<<10, s[:len(s)-1]
	case 'M':
		mult, s = 1<<20, s[:len(s)-1]
	case 'G':
		mult, s = 1<<30, s[:len(s)-1]
	}

	n, err := strconv.ParseInt(s, 10, 64)
	if err != nil {
		return 0, err
	}
	if n <= 0 {
		return 0, errors.New("must be positive")
	}
	return n * mult, nil
}
