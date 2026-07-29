# PLAN.md

Roadmap, design rationale, and known gaps. `AGENTS.md` holds the invariants that
must not be broken; this file holds what is not built yet and why things are the
way they are.

Status as of 2026-07-30: **Milestone 2 complete.** `Manager` owns a queue, one
shared `Limiter`, and a cap on concurrent downloads; pause is a first-class state
distinct from cancel; the CLI takes several URLs; and the Bubble Tea TUI is
built, with pause/resume/cancel/retry wired to `Manager`. Verified against real
servers — a two-URL queue interrupted with SIGINT and rerun resumes into the same
files, byte-identical to `curl`, and the TUI was driven through a real pty
covering pause, resume, cancel, retry, the detail pane, resize, and quit.

## Very next steps

**1. Benchmark HTTP/1.1 against h2.** The oldest open question and still
unmeasured. The `-http2` flag already exists, so this is just timing the same
large CDN file both ways a few times. It is now the only thing standing between a
reasoned default and a measured one.

**2. Checksum verification.** A `-sha256 <hex>` flag; see known gap 2.

**3. `Manager.Remove`,** so a cancelled download can be cleared from the queue
and its sidecar cleaned up. The TUI already prunes its per-ID bookkeeping when an
ID vanishes from a snapshot, so the UI side is ready for it.

Small independent win, whenever: checksum verification. A `-sha256 <hex>` flag is
cheap given every byte is already streamed through one place, and nothing
currently reads `Content-MD5` or digest headers.

## Pause: why it unwinds rather than parks

The earlier plan here said pause should hold the file open. It does not, and the
reason is the `Limiter`. A parked worker still holds its tokens, so a paused
download would throttle every download still running — precisely the starvation
the host-token-then-global-token ordering exists to prevent. It would also hold
an fd and N sockets across an arbitrary human-scale pause.

So pause cancels the workers, flushes the sidecar, closes the file, and returns
`ErrPaused`; `Run` is re-runnable and continues from the sidecar. That path has
to be correct regardless, since it is the one that survives a process exit —
parking would have been a second resume mechanism to keep working.

The consequence is that pause is meaningless without a sidecar, so `Pause`
returns `ErrNotResumable` for a single-stream download rather than silently
restarting it into `name (1).ext`.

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

## Milestone 2 — what got built, and one scope correction

Bubble Tea + Lipgloss in `internal/ui`, consuming `Manager.Snapshot()` from a
`tea.Cmd` ticker: a queue list, a detail pane, and pause/resume/cancel/retry
bound to `Manager` methods.

**The scope said "per-worker progress bars". There is no such thing here.** The
chunk queue is a pre-filled, closed channel that workers pull from — that is the
whole reason there is no static N-way split and no work-stealing — so a worker
owns no range and has no denominator. `Snapshot.Workers[i]` is only the bytes
worker `i` has written this attempt. Drawing a progress bar from it would mean
inventing the bottom half of the fraction.

What shipped instead is a **share** bar, scaled to the busiest worker and
captioned as such. Users read any horizontal bar as progress no matter the
label, so the file's real bar stays the prominent one in the list and shares live
only inside the detail pane.

Two smaller resolutions: when `Threads` exceeds the pane, the surplus collapses
into a `+N more workers, X combined` line so no bytes silently vanish; and resize
is handled by re-clamping the viewport from the same function the keys use, since
a shrinking queue moves the cursor exactly as an arrow key does.

## Known gaps

Ordered by how much they'd hurt. None are hypothetical; all were found by reading
the code back after Milestone 1.

1. **Resume granularity is one chunk.** An interrupt discards partial progress on
   every in-flight chunk. With the 4 MiB default and 8 workers that is up to 32 MiB
   of refetch. Smaller `-chunk` trades request count for finer resume. A partial
   chunk offset could be persisted, but only if the bytes are known to be on disk.
2. **No content verification beyond length.** Completion checks bytes written
   against `Content-Length`. Nothing looks at `Content-MD5`/digest headers, and
   there is no way to pass an expected checksum.
3. **A cancelled download leaves its sidecar behind.** That is deliberate — it
   stays resumable, and it is what makes retry-after-cancel resume rather than
   restart — but nothing ever cleans up the sidecar of a download abandoned for
   good. There is no `Manager.Remove` yet.
4. **`Wait` blocks forever on a queue where everything is paused.** Pausing
   implies an intent to resume, so that is the intended reading. Both callers
   handle it by only calling `Wait` after cancelling the queue context, which is
   what makes it a drain rather than a wait.
5. **`Snapshot.Elapsed` is per attempt,** because `Run` restamps it. So the
   average rate in a summary line counts a resumed download's sidecar bytes
   against this attempt's clock and reads high. The TUI labels it "this attempt";
   the summary line does not.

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

# per-host cap: the transfer must still be byte-exact with only 2 sockets open
go run ./cmd/ndownloader -d /tmp/x -per-host 2 -v https://proof.ovh.net/files/10Mb.dat

# interrupt and resume: must reuse the same file, not "name (1).ext"
timeout -s INT 12 go run ./cmd/ndownloader -d /tmp/y -chunk 1M <url>
cat /tmp/y/*.ndl          # inspect completed chunk indices
go run ./cmd/ndownloader -d /tmp/y -chunk 1M <url>

# a queue: -max-active bounds files, -max-conns bounds requests across all of
# them. Interrupt and rerun; every file must resume into itself.
timeout -s INT 12 go run ./cmd/ndownloader -d /tmp/y -chunk 1M -max-active 2 \
    https://proof.ovh.net/files/10Mb.dat https://proof.ovh.net/files/1Mb.dat
go run ./cmd/ndownloader -d /tmp/y -chunk 1M -max-active 2 \
    https://proof.ovh.net/files/10Mb.dat https://proof.ovh.net/files/1Mb.dat

# the piped path must stay exactly as it was, TUI or no TUI
go run ./cmd/ndownloader -d /tmp/z https://proof.ovh.net/files/1Mb.dat 2>&1 | tail -3

# the build must not need the network
GOPROXY=off go build ./...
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
