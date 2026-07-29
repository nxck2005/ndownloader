# ndownloader

A download manager in the spirit of IDM: one goroutine per download, fanning out
to N workers that pull byte ranges in parallel, with resume across interruptions.

The engine is pure standard library. Dependencies are permitted only in
`internal/ui`, and only for the TUI, which uses Bubble Tea and Lipgloss and
nothing else.

**Status:** engine, queue, and TUI all work, verified against real servers and
byte-for-byte against `curl`. See [PLAN.md](PLAN.md) for the roadmap and the
design rationale.

## Build

Requires Go 1.26 or newer.

```sh
go build -o ndownloader ./cmd/ndownloader
```

## Usage

```sh
ndownloader [flags] <url>...
```

```sh
# 8 workers, 4 MiB chunks, into the current directory
ndownloader https://example.com/large.iso

# a queue: two files at a time, 16 workers each, no more than 4 sockets per host
ndownloader -n 16 -max-active 2 -per-host 4 -d ~/Downloads \
    https://example.com/a.iso https://example.com/b.iso
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `-n` | 8 | Parallel download workers, per file. |
| `-chunk` | `4M` | Chunk size; accepts `K`/`M`/`G` suffixes. Smaller means finer resume at the cost of more requests. |
| `-d` | `.` | Destination directory. |
| `-max-active` | 4 | Downloads running at once. Bounds *files*; the two below bound *requests*. |
| `-max-conns` | `-n` × `-max-active` | Total in-flight requests across the whole queue. |
| `-per-host` | same as `-n` | In-flight requests per host, so several downloads aimed at one server do not multiply the load on it. |
| `-retries` | 3 | Retries per chunk before giving up. |
| `-stall` | `1m` | Abort if no bytes arrive for this long. |
| `-http2` | off | Allow HTTP/2. See the note below. |
| `-tui` | `auto` | Full-screen interface: `auto`, `on`, `off`. `auto` needs a terminal on both stdin and stdout. |
| `-v` | off | Print the resolved targets when finished. |

## Interface

On a terminal you get a full-screen queue view; piped or redirected, you get the
same rewriting progress lines as before. `-tui=off` forces the lines, `-tui=on`
forces the full-screen view.

| Key | Action |
| --- | --- |
| `↑`/`k`, `↓`/`j`, `g`, `G`, `pgup`, `pgdn` | Move the selection. |
| `enter`, `tab` | Toggle the detail pane for the selected download. |
| `space`, `p` | Pause a running download, or resume a paused one. |
| `c`, `x` | Cancel. |
| `r` | Retry a failed, canceled, or finished download. |
| `P` | Pause everything. |
| `S` | Start everything that is paused. |
| `q`, `ctrl-c` | Quit. Running downloads stop but stay resumable. |

The detail pane shows a bar per worker. Those are **shares, not progress**:
workers pull from a shared chunk queue and own no range of their own, so they
have no completion of their own either. The bars are scaled to the busiest
worker.

Pausing needs ranges. A server that ignores them gives a single stream with no
sidecar and nothing to resume from, so pause is refused on those and cancel is
the only option.

Retrying a *finished* download writes a second copy — with no sidecar,
`UniquePath` cannot recognise the completed file as one to continue, so it forks
into `name (1).ext` rather than overwriting good data.

## How it works

A one-byte ranged `GET` probes the URL for its size, filename, validator, and
final post-redirect location. If the server honours ranges, the file is
preallocated and a queue of fixed-size chunks is filled; workers pull from that
queue and `WriteAt` into one shared file handle, so a fast connection simply takes
more chunks instead of waiting on a slow one. Servers that ignore ranges fall back
to a single stream, which is a normal path rather than an error.

**Resume.** Completed chunk indices are written to a `<file>.ndl` sidecar
alongside the output. Interrupt with Ctrl-C and rerun the same command: it
continues into the same file rather than starting a second copy. Resume
granularity is one chunk, so partial progress on in-flight chunks is refetched.
Single-stream downloads cannot resume — without ranges there is nothing to resume
with.

**Pause** is the same mechanism, deliberately: it stops the workers, flushes the
sidecar, closes the file, and reports itself as a pause rather than a failure.
It does not park the workers with the file held open — a parked worker keeps its
share of the connection budget, and one paused download would then throttle every
download still running.

**Filenames** come from `Content-Disposition`, falling back to the URL path. They
are attacker-controlled, so they are sanitised, and an existing file is never
overwritten: the download becomes `name (1).ext` unless a sidecar marks it as one
of ours to continue.

**HTTP/1.1 is forced by default.** Over HTTP/2 every worker multiplexes onto one
TCP connection, sharing a single congestion window and flow-control budget, which
erases much of the point of parallel ranges. `-http2` opts back in. This is a
reasoned default, not yet a measured one.

A stalled transfer is reported as a stall, not as an interrupt, and stays
resumable either way.

## Development

```sh
go build ./...
go test -race ./...          # -race is mandatory: shared file handle + atomics
go vet ./... && gofmt -l .
```

Contributor and agent guidance, including the invariants that are easy to break,
is in [AGENTS.md](AGENTS.md).

## License

Apache License 2.0 — see [LICENSE](LICENSE).
