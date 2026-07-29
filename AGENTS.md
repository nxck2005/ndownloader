# AGENTS.md

Instructions for coding agents working in this repository. This is the canonical
file; `CLAUDE.md` imports it so Claude Code reads the same content.

Roadmap, design rationale, known gaps, and open questions live in `PLAN.md` —
read it before starting new work, but it is not needed for routine changes.

## Project

ndownloader is a download manager in the spirit of IDM: one goroutine per download, fanning out to N workers that pull byte ranges in parallel. Milestone 1 (engine + line-based CLI progress) and Milestone 2 (queue, pause, Bubble Tea TUI) are both complete.

**The engine is pure standard library and must stay that way.** Dependencies are permitted only in `internal/ui`, and only for the TUI: `bubbletea` and `lipgloss`, nothing else. Both are in the module cache, so `GOPROXY=off go build ./...` must keep working — treat that as a gate, not a nicety.

## Commands

```sh
go build ./...
go test -race ./...          # -race is mandatory: shared file handle + atomics
go test -race -run TestResumeAfterFailure ./internal/download
go vet ./... && gofmt -l .
go run ./cmd/ndownloader -n 8 -chunk 4M <url>
go run ./cmd/ndownloader -per-host 2 <url>   # exercise the limiter's host cap
```

## Architecture

`internal/download` is the engine and knows nothing about any UI. `internal/ui` polls it. That direction is load-bearing — do not let the engine import the UI or push events to it.

Flow: `Probe` (`probe.go`) issues a one-byte ranged GET to learn size, filename, validator, and the final post-redirect URL → `Download.Run` (`download.go`) opens and preallocates the file → `parallel` fills a chunk queue → workers (`worker.go`) fetch ranges and `WriteAt` into the shared handle.

Progress is **sampled, not pushed**: workers bump `atomic.Int64` counters (`progress.go`) and the renderer polls `Snapshot()` on a ticker. A channel send per chunk write would flood the render loop and add contention to the hot path.

The chunk queue is a pre-filled, closed channel. Workers self-balance by pulling from it, which is why there is no static N-way range split and no work-stealing logic.

`Manager` (`manager.go`) sits above that: it owns the queue, the one shared
`Limiter`, the one `*http.Client`, and the cap on how many downloads run at
once. `Start` launches the scheduler and returns; `Wait` blocks until the queue
settles. Splitting them is what lets the CLI drain and exit while a TUI keeps the
same `Manager` alive across an idle queue. It is polled through `Snapshot()` like
everything else here.

`internal/ui` holds both front-ends. `progress.go` is the stdlib line renderer
for pipes; `model.go`/`view.go`/`keys.go`/`bars.go`/`styles.go` are the Bubble
Tea one. They share `rate`, `humanBytes`, `nameOf`, and the rest — one package
rather than two precisely so those cannot drift into two copies that get fixed
once.

`Run` also starts the stall watchdog, which is what makes it cover the single-stream path as well as the parallel one. The `Limiter` is owned by the *caller*, not by `Download` — that is the only arrangement in which its caps bind across more than one download.

## Invariants that are easy to break

These each correspond to a regression test; if you touch the relevant code, run it.

- **Every request must send `Accept-Encoding: identity`,** and the Transport sets `DisableCompression`. Byte ranges apply to the *encoded* entity, so Go's transparent gzip would desynchronise chunk offsets from written bytes and produce a valid-looking, wrong file. (`TestNoTransparentGzip`)
- **Forcing HTTP/1.1 requires narrowing the TLS ALPN list too,** not just `Transport.Protocols`. Otherwise the server selects h2 and the HTTP/1 path reads h2 frames as a malformed response — this broke against real servers. (`TestForceHTTP1AgainstHTTP2Server`)
- **The resume sidecar must be written before `Truncate` preallocates.** Truncate gives the file its final size instantly, so an interrupt with no sidecar leaves something indistinguishable from a completed download, and the next run skips it as a name collision. (`TestInterruptBeforeAnyChunkCompletes`)
- **Workers use `Target.URL`, the resolved post-redirect URL.** Redirects commonly land on expiring signed URLs (GitHub releases do); per-worker redirect chains could hand workers bytes from different files.
- **`If-Range` on every chunk.** A `200` where `206` was expected means the file changed and is a fatal, non-retryable error — never splice two versions.
- **The output file must not be opened `O_APPEND`;** `WriteAt` errors on append-mode files.
- **Never `http.Client.Timeout`.** It caps total transfer time and kills long downloads. Cancellation is `context.Context` plus the stall watchdog in `watchStall`.
- **`watchStall` is started in `Run`, not in `runWorkers`.** It has to cover the single-stream path too: that path has no `Client.Timeout` to save it, and `ResponseHeaderTimeout` guards headers, not a body that goes quiet mid-transfer. A stall is relabelled `ErrStalled` so it does not read as a user interrupt. (`TestStallTimeoutSingleStream`, `TestUserCancelIsNotReportedAsStall`)
- **Every request goes through the shared `Limiter` — probe, single-stream, and each chunk.** It is only meaningful when one instance is shared across downloads; a per-`Download` limiter caps at that download's own worker count and never binds, which is what the old `applyDefaults` did. Acquisition is always **host token first, then global**: the other order lets one busy host hold the whole global budget while its workers queue on the host cap, starving every other host. (`TestLimiterPerHostCap`, `TestLimiterGlobalCapAcrossHosts`)
- **`Manager.Add` overwrites `Options.Limiter` and `Options.Client`,** it does
  not fill them in only when unset. Honouring a caller-supplied limiter would
  reintroduce the per-download limiter that caps at that download's own worker
  count and never binds. `MaxActive` bounds *downloads* and the limiter bounds
  *requests*; they are separate dimensions and both are needed.
  (`TestManagerSharesOneLimiterAcrossDownloads`, `TestManagerMaxActive`)
- **`Manager.Retry` must clear the item's sticky `canceled` flag.** `startLocked`
  classifies a finished attempt with `it.canceled || errors.Is(err, context.Canceled)`
  *before* it looks at the error, so a retried-after-cancel download that
  transfers every byte correctly is still recorded as `Canceled`. Full file,
  wrong label — exactly the class of bug this repo keeps producing.
  (`TestManagerRetryClearsTheCanceledFlag`)
- **Retrying a `Done` download forks the filename.** A completed download has no
  sidecar, so `UniquePath` returns `name (1).ext` rather than continuing into the
  finished file. That is the safe direction — it cannot destroy good data — but
  callers must say so rather than let it surprise anyone.
  (`TestManagerRetryOfDoneForksTheFilename`)
- **A paused download occupies no scheduler slot.** Counting one as active lets a
  paused queue deadlock: nothing running, nothing able to start.
  (`TestManagerPauseFreesASlot`)
- **Pause unwinds the workers, it does not park them.** A parked worker still
  holds its `Limiter` tokens, so a paused download would throttle every download
  still running — the same starvation the acquire ordering exists to prevent.
  Pause flushes the sidecar, closes the file, and returns `ErrPaused`; `Run` is
  re-runnable and continues from the sidecar. (`TestPausedDownloadReleasesLimiterTokens`,
  `TestPauseThenResumeIsByteExact`)
- **`Run` resets per-attempt state at entry.** A resumed attempt re-adds the
  chunks the sidecar records as complete, so without zeroing the counters those
  bytes are counted by both attempts and `Done` overshoots `Total`.
  (`TestResumeDoesNotDoubleCountProgress`)
- **Pause is refused for a non-resumable target.** Single-stream downloads write
  no sidecar, so "resuming" one restarts from zero into a forked `name (1).ext`.
  `Pause` returns `ErrNotResumable`; cancel is the only honest option there, and
  `ui.Final` must branch on `Target.Resumable` before offering a resume hint.
  (`TestPauseRejectedForNonResumable`)
- **`clampFraction` is the only place NaN is handled, and it tests for the valid
  range rather than against the invalid one.** NaN compares false against every
  bound, so the natural-looking `if f < 0` lets it through; `int(NaN)` is a large
  negative number, and `strings.Repeat` panics on it — inside `View`, inside the
  alt screen, leaving the terminal in raw mode. Resist adding a second guard
  elsewhere "to be safe": an earlier version had three, which meant no single
  inversion could make the test fail. (`TestShareBarWithNoBusiestWorker`)
- **`pollCmd` is a free function, not a method.** A method with a value receiver
  still closes over the model's maps — they are reference types — so the command
  goroutine would alias `m.rates` while `Update` mutates it. It is also why
  `Snapshot()` is called inside the command rather than in `Update`, which keeps
  the render loop off the `Manager` mutex.
- **`Manager.Wait` is only ever called after the queue context is cancelled.** It
  blocks until nothing is queued, running, or paused, so an all-paused queue
  would never satisfy it. Once the scheduler is stopped it returns regardless and
  then reaps the item goroutines, which is the guarantee wanted on the way out.
- **The TUI prints `ui.Summary`, never `ui.Final`.** `Final` emits cursor-ups to
  erase the block the *line renderer* left on screen; after the alt screen is
  gone those walk back over the user's own shell scrollback and overwrite it.
- **Nothing in the TUI may be conveyed by colour alone.** Under `NO_COLOR`,
  `TERM=dumb`, or a redirected stdout the profile degrades and every style
  silently disappears, so states are spelled out, the selection carries a marker,
  and errors carry a prefix. Styles come from a renderer held on the model, not
  from package-level lipgloss globals, or the tests would depend on whether the
  suite ran attached to a terminal. Use `lipgloss.Width`, never `len`, for
  alignment. (`TestViewIsReadableWithoutColour`, `TestViewFitsTheTerminalExactly`)
- **Never `log.Fatal` off the main path** — errors propagate through the error channel so resume state still flushes.
- **`Content-Disposition` filenames are attacker-controlled.** `sanitize` in `filename.go` strips the directory portion *before* removing separators; doing it the other way turns `../../x` into `...x`.

## Testing approach

`net/http/httptest` with a configurable `fakeServer` (`download_test.go`) covering range support or its absence, opportunistic gzip, ETag rotation mid-download, injected 500s, HTTP/2, and a body that goes quiet mid-transfer (`hangAfter`). The server never delays *or* hangs on request 1, so tests reach the download phase without stalling the probe. `hangBody` blocks on the request context rather than sleeping, so a cancelled download actually reaps the handler instead of leaking it past the test.

Concurrency caps are asserted, not assumed: `fakeServer.maxInflight` is a per-server high-water mark, and an optional shared `*inflight` lets two servers on different ports be watched as one global budget.

Fixes to bugs of this kind pass a green suite trivially, so check that a new test *fails* against the bug — invert the fix, watch it fail, put it back.

For real-world checks, compare against `curl -o` with `sha256sum`; interrupt with `timeout -s INT <n>` and rerun to exercise resume.

The TUI cannot be checked that way — it needs a real pty, and two things bite.
A pty starts at 0×0, which renders as "terminal too small" and looks like a
hang; set the size with `TIOCSWINSZ` first. And bubbletea asks the terminal for
its cursor position (`ESC[6n`) on startup and **delivers no keys until something
answers**, so a driver that never replies looks exactly like broken key
handling. `script` alone does neither; a short `pty.fork` driver in Python does
both. Model tests cover the key map itself — the pty is for the wiring.
