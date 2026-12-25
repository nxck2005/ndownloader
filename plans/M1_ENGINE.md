# M1 Plan: `ndownloader-core` Engine

Handoff-ready checklist for Milestone 1. Every slice ends with targeted tests
passing and a commit pushed to `main` via `gh`.

Consult `AGENTS.md` for all invariants and coding rules before editing.

## Progress Checklist

- [x] **Slice 1 — Foundations:** `filename.rs`, `plan.rs`, `client.rs` (HTTP client + `Limiter` + `SpeedLimiter`), `probe.rs`, and unit + TLS HTTP/2 ALPN tests.
- [ ] **Slice 2 — Storage & Progress:** `file.rs` (cross-platform `write_all_at`, `.ndpart`, atomic rename), `store.rs` (SQLite schema + restart recovery), `progress.rs` (lock-free atomic counters + elapsed stop/reset), and unit tests.
- [ ] **Slice 3 — Transfer Engine:** `transfer.rs` (re-runnable `Download`, parallel dynamic chunk queue, single-stream fallback, `If-Range`, backoff retries with progress rollback, stall watchdog covering both paths, unwind-on-pause) and integration tests.
- [ ] **Slice 4 — Queue Manager:** `manager.rs` (`Add`, `Start`, `Pause`, `Resume`, `Retry`, `Cancel`, `Remove`, `SetGlobalSpeedLimit`, `SetDownloadSpeedLimit`, `Wait`, `Snapshot`, SQLite restart recovery) and full M1 regression suite.

## Module Map (`crates/ndownloader-core/src/`)

| File | Responsibility |
| --- | --- |
| `lib.rs` | Public types (`DownloadId`, `PackageId`, `Category`, `DownloadState`, `RequestSpec`, `DownloadTarget`, `DownloadProgress`, `DownloadSnapshot`, `CoreError`) and re-exports |
| `filename.rs` | `Content-Disposition` (`filename*` + `filename`) and URL filename extraction, traversal-safe `sanitize`, collision-safe `unique_path` |
| `plan.rs` | Inclusive `Chunk { index, start, end }`, `adaptive_chunk_size(size, threads)` (256 KiB–4 MiB), `plan_chunks` |
| `client.rs` | `ClientOptions` + `build_client` (`reqwest` + `rustls`, no decompression, `http1_only` ALPN narrowing), `Limiter` (host-first-then-global async semaphore), `SpeedLimiter` (dynamic token bucket) |
| `probe.rs` | 1-byte ranged `GET` probe forwarding `RequestSpec` headers/cookies/referer/UA, `416` empty-file retry, post-redirect URL, `Content-Range`, `ETag`/`Last-Modified` |
| `file.rs` | Cross-platform positioned writes (`unix::FileExt::write_at`, `windows::FileExt::seek_write`), non-append `.ndpart` open, `set_len` preallocation, `sync_all`, atomic rename |
| `store.rs` | SQLite (`rusqlite`, WAL mode) persisting `downloads`, `completed_chunks`, and crash recovery on open |
| `progress.rs` | Atomic `Progress` counters (`total`, `done`, `workers`, `started_ms`, `finished_ms`), `reset`, `stop`, `snapshot` |
| `transfer.rs` | Single-file transfer engine: parallel chunk queue, single-stream fallback, `If-Range` check, retries with rollback, stall watchdog, pause unwind |
| `manager.rs` | Queue scheduler (`max_active`), shared `Client` + `Limiter` + global `SpeedLimiter`, SQLite persistence, lifecycle controls, polled `Snapshot` |

## SQLite Schema (`store.rs`)

- `downloads`:
  - `id INTEGER PRIMARY KEY`
  - `package_id INTEGER`
  - `category TEXT NOT NULL`
  - `request_json TEXT NOT NULL`
  - `dir TEXT NOT NULL`
  - `threads INTEGER NOT NULL`
  - `chunk_size_override INTEGER` (NULL = adaptive)
  - `resolved_url TEXT`
  - `filename TEXT`
  - `final_path TEXT`
  - `part_path TEXT`
  - `size INTEGER`
  - `resumable INTEGER NOT NULL DEFAULT 0`
  - `validator TEXT`
  - `chunk_size INTEGER`
  - `state TEXT NOT NULL` (`queued|probing|running|paused|done|failed|canceled`)
  - `error_message TEXT`
  - `speed_limit_bps INTEGER` (NULL or 0 = unlimited)
  - `created_at_ms INTEGER NOT NULL`
  - `updated_at_ms INTEGER NOT NULL`
- `completed_chunks`:
  - `download_id INTEGER NOT NULL REFERENCES downloads(id) ON DELETE CASCADE`
  - `chunk_index INTEGER NOT NULL`
  - `PRIMARY KEY (download_id, chunk_index)`

On `Store::open`, any row left in `running` or `probing` from an unclean exit
recovers to `paused` (if `resumable = 1` and `part_path` exists) or `failed`
(otherwise).

## Invariants & Required Tests

Every item below must have a focused passing test in `ndownloader-core`:

1. `Accept-Encoding: identity` on every request; opportunistic server gzip must not corrupt bytes.
2. `ForceHTTP1 = true` succeeds against a local TLS HTTP/2 server (ALPN narrowed to `http/1.1`), and `ForceHTTP1 = false` also succeeds over HTTP/2.
3. `Content-Disposition` traversal (`../../../.bashrc`, backslashes, RFC 2231 `filename*`, control chars) never escapes destination dir.
4. `RequestSpec` forwards `Referer`, `User-Agent`, `Cookie`, and custom headers on both probe and chunk requests.
5. `If-Range` triggers fatal non-retryable `ContentChanged` when ETag rotates mid-download (`200` where `206` expected).
6. SQLite state is recorded *before* preallocating `<filename>.ndpart`; early interrupt resumes into the same `.ndpart` without forking, and `.ndpart` renames atomically to `<filename>` only after verifying size and syncing.
7. `Limiter` enforces both per-host and global caps across downloads, acquires host-before-global, and never leaks a host permit if cancelled while waiting on global.
8. `SpeedLimiter` enforces global and per-download byte-rate caps and can be updated at runtime.
9. Stall watchdog fires `Stalled` on both parallel and single-stream hangs, while user cancel reports `Canceled` (never `Stalled`).
10. `Pause` unwinds workers, flushes chunk progress, closes `.ndpart`, frees both queue and limiter slots, resumes byte-exact without double-counting `Progress`, and returns `NotResumable` on single-stream transfers.
11. `Manager`: enforces `max_active`, shares one `Limiter`, `Retry` clears failure/cancel and forks filename when retrying `Done`, `Remove` deletes DB rows and optionally removes `.ndpart`/file, and restarting `Manager` on the same SQLite DB resumes paused/interrupted downloads cleanly.

## Targeted Verification Commands

```sh
cargo test -p ndownloader-core
cargo clippy -p ndownloader-core --all-targets -- -D warnings
cargo fmt --all --check
```
