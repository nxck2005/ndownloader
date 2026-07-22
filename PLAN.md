# PLAN.md

Roadmap, design rationale, and known gaps. `AGENTS.md` holds the invariants that
must not be broken; this file holds what is not built yet and why things are the
way they are.

Status as of 2026-07-22: **Milestone 1 complete** — parallel ranged engine plus a
line-based CLI. Verified against real servers, byte-identical to `curl`.

## Very next steps

Ordered. Steps 1, 2, and 5 all get materially harder once a UI sits on top of the
engine, so resist jumping to step 6 first. Details for each are under
[Known gaps](#known-gaps) and [Open questions](#open-questions); this is the
sequencing.

**1. Fix the limiter.** `download.go:45` builds `NewLimiter(o.Threads)` per
`Download`, so the cap equals that download's own worker count and never blocks —
and there is no per-host cap despite what the comment on `client.go:68` claims.
Hoist one shared `Limiter` into whatever owns multiple downloads, add a second
token pool keyed on `URL.Host`, and correct that comment. Must land before
multi-download, or the TUI's first real feature opens eighty sockets and earns a
rate-limit.

**2. Move `watchStall` from `runWorkers` into `Run`.** It is started at
`download.go:217`, inside the parallel path only, so a single-stream download
that goes quiet hangs forever — `ResponseHeaderTimeout` covers headers, not a
stalled body, and there is deliberately no `Client.Timeout`. Roughly a five-line
change and the more user-visible of the two bugs.

Steps 1 and 2 together are about an hour.

**3. Benchmark HTTP/1.1 against h2.** The `-http2` flag already exists, so this is
just timing the same large CDN file both ways a few times. Settle it before a UI
exposes it as a toggle.

**4. Add a `Manager` type.** Owns a queue of `Download`s, the shared limiter from
step 1, and a global concurrency cap. Engine-side, still stdlib, still testable
without a UI. Nothing currently owns more than one download.

**5. Make pause a first-class state, distinct from cancel.** Everything today is a
context cancel surfacing as `context.Canceled`. Pause must stop workers, flush
state, hold the file open, and not look like a failure. Design it into `Manager`
from the start — retrofitting means touching every error path.

**6. Bubble Tea TUI.** By this point it is genuinely just a view: ticker →
`Snapshot()` → render, plus key handling that calls `Manager` methods.

Small independent wins, whenever: expand `README.md` (still the original two
lines), and add checksum verification — a `-sha256 <hex>` flag is cheap given
every byte is already streamed through one place, and nothing currently reads
`Content-MD5` or digest headers.

## Goal

A TUI download manager in the spirit of IDM. One goroutine per download, fanning
out to N workers that fetch byte ranges in parallel. Standard library only for
the engine; dependencies are allowed in `internal/ui` and nowhere else.

## Decisions and rejected alternatives

**Dynamic chunk queue, not a static N-way split.** Equal byte ranges do not take
equal time, so a static split finishes at the pace of the slowest connection. IDM
solves this with work-stealing: a finished worker splits the slowest worker's
remaining range. A pre-filled, closed channel of fixed-size chunks gets the same
self-balancing for far less machinery, and makes resume a set of completed chunk
indices rather than a set of partial ranges. Cost: more requests than a static
split. Revisit only if a server penalises request count.

**Bubble Tea for the TUI, stdlib for the engine.** The engine has no reason to
need anything outside the standard library, and doesn't. The TUI is the one place
"stdlib only" genuinely hurts: Go has no terminal support at all — no raw mode, no
key parsing, no size query (that needs a `TIOCGWINSZ` ioctl or shelling out to
`stty size`), and raw mode on Windows needs console API calls. Considered and
rejected: `golang.org/x/term` plus hand-written ANSI (still leaves layout, input,
and resize to build), and pure stdlib (would have capped the UI at display-only).

**HTTP/1.1 forced by default.** Over HTTP/2 every worker multiplexes onto one TCP
connection, sharing a single congestion window and flow-control budget, which
erases much of the point of parallel ranges. `-http2` opts back in. **This has
never been benchmarked** — it is a reasoned default, not a measured one. See open
questions.

**Progress is polled, not pushed.** Workers bump atomics; the renderer samples on
a ticker. A channel send per chunk write would flood the render loop and add
contention on the hot path. This is also what keeps the engine ignorant of the
UI, so Bubble Tea can replace the line renderer without the engine changing.

## Milestone 2 — TUI

Bubble Tea + Lipgloss in `internal/ui`, consuming `Snapshot()` from a `tea.Cmd`
ticker. Scope: a multi-download queue, per-worker progress bars, and
pause/resume/cancel wired to per-download contexts.

Prerequisites in the engine, which is currently single-download:

- **A real `Manager`/queue type.** `Download` handles one file; nothing owns a set
  of them, schedules them, or bounds how many run at once.
- **Fix the limiter first** (see gaps). Multi-download is exactly the situation it
  exists for, and it does not currently work.
- **Pause needs to be distinct from cancel.** Today cancellation is a context
  cancel that surfaces as `context.Canceled`. Pause should stop workers, flush
  state, and hold the file open — it must not look like a failure to the UI.

## Known gaps

Ordered by how much they'd hurt. None are hypothetical; all were found by reading
the code back after Milestone 1.

1. **The limiter is effectively a no-op, and its doc comment is wrong.**
   `client.go` claims it caps in-flight requests "globally and per host". It does
   neither. `Options.applyDefaults` builds `NewLimiter(o.Threads)` *per Download*,
   so the cap equals that download's own worker count and never binds. There is no
   cross-download budget and no per-host cap at all. Ten concurrent downloads at
   eight threads would open eighty sockets and plausibly earn a CDN ban. Fix
   before multi-download: hoist one shared `Limiter` into the manager and add a
   per-host token pool keyed by `URL.Host`.
2. **The stall watchdog only guards the parallel path.** `watchStall` is started in
   `runWorkers`, so a single-stream download that goes quiet hangs forever — there
   is no `Client.Timeout` to save it (deliberately). Move it into `Run` so it
   covers both paths.
3. **Resume granularity is one chunk.** An interrupt discards partial progress on
   every in-flight chunk. With the 4 MiB default and 8 workers that is up to 32 MiB
   of refetch. Smaller `-chunk` trades request count for finer resume. A partial
   chunk offset could be persisted, but only if the bytes are known to be on disk.
4. **Single-stream downloads cannot resume.** Correct — without ranges there is
   nothing to resume with — but the UI does not say so, and a user interrupting a
   large chunked download will assume otherwise.
5. **No content verification beyond length.** Completion checks bytes written
   against `Content-Length`. Nothing looks at `Content-MD5`/digest headers, and
   there is no way to pass an expected checksum.
6. **`README.md` is still the original two lines.**

## Open questions

- **Does forcing HTTP/1.1 actually help?** Benchmark both against a CDN that
  supports h2. If h2 wins or ties, flip the default — the current one is reasoned,
  not measured.
- **What is the right default thread count?** 8 mirrors IDM. Parallelism only pays
  against per-connection throttling or high latency×bandwidth; against a fast
  unthrottled server it is pure overhead, and some CDNs actively penalise it.
- **Should chunk size adapt to file size?** A 4 MiB chunk on a 20 MiB file gives
  five chunks for eight workers.

## Verification recipes

Beyond `go test -race ./...`, the checks that caught real bugs were all
real-network ones. Local `httptest` servers are plaintext HTTP/1 and cannot
reproduce TLS/ALPN behaviour.

```sh
# byte-exactness against a reference implementation
go run ./cmd/ndownloader -d /tmp/x https://proof.ovh.net/files/10Mb.dat
curl -sS -o /tmp/x/ref.dat https://proof.ovh.net/files/10Mb.dat
sha256sum /tmp/x/10Mb.dat /tmp/x/ref.dat

# redirect to an expiring signed URL, and Content-Disposition naming
go run ./cmd/ndownloader -v https://github.com/cli/cli/releases/download/v2.63.2/gh_2.63.2_checksums.txt

# single-stream fallback (dynamic, no usable length)
go run ./cmd/ndownloader -v https://www.google.com/

# interrupt and resume: must reuse the same file, not "name (1).ext"
timeout -s INT 12 go run ./cmd/ndownloader -d /tmp/y -chunk 1M <url>
cat /tmp/y/*.ndl          # inspect completed chunk indices
go run ./cmd/ndownloader -d /tmp/y -chunk 1M <url>
```

## History worth not repeating

Three bugs survived a green unit-test suite and were caught only by the checks
above. Each now has a regression test; the details are in `AGENTS.md` under
invariants.

- Forcing HTTP/1.1 via `Transport.Protocols` without also narrowing the TLS ALPN
  list. Servers still negotiated h2, and the HTTP/1 parser choked on h2 frames.
  **Every HTTPS download failed**, and no local test could see it.
- Writing the resume sidecar lazily, after the first chunk completed. `Truncate`
  preallocates to full size instantly, so an early interrupt left a full-size
  sparse file with no sidecar — indistinguishable from a finished download. The
  next run skipped it as a name collision and silently restarted into
  `name (1).ext`.
- Stripping path separators before taking the basename in `sanitize`, which turned
  `../../../.bashrc` into `.......bashrc` instead of `.bashrc`.

The pattern: correctness bugs here hide behind plausible-looking output. Prefer
checks that compare bytes against a reference, not checks that assert the download
"succeeded".
