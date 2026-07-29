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
		threads   = flag.Int("n", download.DefaultThreads, "number of parallel download workers per file")
		maxActive = flag.Int("max-active", download.DefaultMaxActive, "downloads running at once")
		maxConns  = flag.Int("max-conns", 0, "total in-flight requests across all downloads (0 = -n × -max-active)")
		perHost   = flag.Int("per-host", 0, "in-flight requests per host (0 = same as -n)")
		chunk     = flag.String("chunk", "4M", "chunk size (e.g. 512K, 4M, 1G)")
		dir       = flag.String("d", ".", "destination directory")
		retries   = flag.Int("retries", 3, "retries per chunk before giving up")
		stall     = flag.Duration("stall", 60*time.Second, "abort if no bytes arrive for this long")
		allowH2   = flag.Bool("http2", false, "allow HTTP/2 (workers then share one TCP connection)")
		showFlags = flag.Bool("v", false, "print the resolved targets when finished")
	)
	flag.Usage = func() {
		fmt.Fprintf(os.Stderr, "usage: ndownloader [flags] <url>...\n\n")
		flag.PrintDefaults()
	}
	flag.Parse()

	if flag.NArg() == 0 {
		flag.Usage()
		return errors.New("at least one URL is required")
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

	// The whole queue shares one Limiter, which the Manager owns. Defaulting
	// -max-conns to the full worker budget means it does not bind on its own;
	// -per-host stays at one download's worth so several downloads pointed at the
	// same server do not multiply the load on it.
	if *maxConns <= 0 {
		*maxConns = *threads * *maxActive
	}
	if *perHost <= 0 {
		*perHost = *threads
	}

	m := download.NewManager(download.ManagerOptions{
		MaxActive: *maxActive,
		MaxConns:  *maxConns,
		PerHost:   *perHost,
		Client:    client,
	})
	for _, url := range flag.Args() {
		// Client and Limiter are left unset on purpose: Add supplies the shared
		// pair, and that sharing is the only arrangement in which the caps bind.
		m.Add(download.Options{
			URL:          url,
			Dir:          *dir,
			Threads:      *threads,
			ChunkSize:    chunkSize,
			MaxRetries:   *retries,
			StallTimeout: *stall,
		})
	}

	// The renderer runs on its own context so it survives the interrupt that
	// stops the queue, and can paint the final state.
	renderCtx, stopRender := context.WithCancel(context.Background())
	go ui.Render(renderCtx, os.Stderr, m, 100*time.Millisecond)

	m.Start(ctx)
	runErr := m.Wait()
	stopRender()

	ui.Final(os.Stderr, m)

	if *showFlags {
		for _, row := range m.Snapshot() {
			fmt.Fprintf(os.Stderr, "url=%s resumable=%t size=%d path=%s state=%s\n",
				row.Target.URL, row.Target.Resumable, row.Target.Size, row.Path, row.State)
		}
	}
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
