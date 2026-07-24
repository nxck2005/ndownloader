# ndownloader

A download manager in the spirit of IDM: one goroutine per download, fanning out
to N workers that pull byte ranges in parallel, with resume across interruptions.

The engine is pure standard library — no dependencies at all today. Dependencies
are permitted only in `internal/ui`, and only for the planned TUI.

**Status:** the engine and a line-based CLI work and are verified against real
servers, byte-for-byte against `curl`. The Bubble Tea TUI is not built yet; see
[PLAN.md](PLAN.md) for the roadmap and the design rationale.

## Build

Requires Go 1.26 or newer.

```sh
go build -o ndownloader ./cmd/ndownloader
```

## Usage

```sh
ndownloader [flags] <url>
```

```sh
# 8 workers, 4 MiB chunks, into the current directory
ndownloader https://example.com/large.iso

# 16 workers into ~/Downloads, but no more than 4 sockets open to any one host
ndownloader -n 16 -d ~/Downloads -per-host 4 https://example.com/large.iso
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `-n` | 8 | Parallel download workers. |
| `-chunk` | `4M` | Chunk size; accepts `K`/`M`/`G` suffixes. Smaller means finer resume at the cost of more requests. |
| `-d` | `.` | Destination directory. |
| `-max-conns` | same as `-n` | Total in-flight requests. Matters once more than one download shares the process. |
| `-per-host` | same as `-n` | In-flight requests per host. Lower it for CDNs that penalise parallelism. |
| `-retries` | 3 | Retries per chunk before giving up. |
| `-stall` | `1m` | Abort if no bytes arrive for this long. |
| `-http2` | off | Allow HTTP/2. See the note below. |
| `-v` | off | Print the resolved target before downloading. |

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
