# PLAN.md

Roadmap and locked design decisions for the Rust + GPUI rewrite of `ndownloader`.
The previous Go CLI/TUI implementation (Milestones 1–2) is preserved on the
`legacy-go` branch and `v0.2-go` tag.

## Goal

A cross-platform (Linux + Windows) desktop download manager built in Rust and
GPUI (`gpui-kit`): IDM's fast, uncluttered UX paired with JDownloader-style
LinkGrabber and browser integration.

## Locked Design Decisions

1. **Workspace:** `ndownloader-core` (engine, SQLite, LinkGrabber),
   `ndownloader-ipc` (shared protocol and local transport), `ndownloader-gui`
   (GPUI + `gpui-kit` desktop app), and `ndownloader-host` (browser native
   messaging bridge).
2. **UI layout:** Modern native desktop feel (Zed / Linear style) built on
   `gpui-kit` — left category sidebar, virtualized download table, top toolbar
   with speed-limit control, Add-URL modal, collapsible bottom/side segment and
   worker inspector, and a LinkGrabber view.
3. **Storage and resume:** SQLite in OS app-data (`~/.local/share/ndownloader`
   on Linux, `%APPDATA%\ndownloader` on Windows) for queue, packages,
   categories, settings, history, and chunk completion state. Active files
   write to sparse `<filename>.ndpart` files via positioned writes (without
   upfront preallocation) and atomically rename to `<filename>` at 100% after
   syncing and checking on-disk size.
4. **Adaptive chunking:** Dynamic chunk queue with chunk size scaled to file
   size (256 KiB–4 MiB).
5. **Lifecycle and tray:** Single-instance desktop app with System Tray
   (closing minimizes to tray).
6. **Capture UX:** Browser downloads pop the Add-URL dialog (carrying filename,
   cookies, `Referer`, `User-Agent`); clipboard URLs go silently into
   LinkGrabber with a badge count.
7. **HTTP defaults:** `tokio` + `reqwest` (`rustls`), automatic decompression
   disabled, `Accept-Encoding: identity`, HTTP/1.1 forced by default (with
   HTTP/2 opt-in) verified against a local TLS HTTP/2 server.

## Open Beta Milestones

### M0 — Transition and Workspace Scaffold *(done)*
- Archive Go codebase on `legacy-go` branch and `v0.2-go` tag.
- Set up Cargo workspace (`core`, `ipc`, `gui`, `host`) and docs.
- Build a minimal `gpui-kit` desktop shell with a headless UI test.
- **Verify:** workspace compiles and tests pass.

### M1 — `ndownloader-core` Engine *(done — see `plans/M1_ENGINE.md`)*
- Async HTTP probe (`RequestSpec` headers, cookies, `Referer`, `User-Agent`),
  safe filename sanitization, `UniquePath`, and adaptive chunk planning.
- Parallel ranged workers (`pwrite`/`seek_write`) and single-stream fallback,
  `If-Range` check, backoff retries, stall watchdog, host-first-then-global
  connection limiter, and token-bucket speed caps (global and per-download).
- SQLite persistence and sparse `<filename>.ndpart` writes + atomic rename.
- Queue `Manager` (`Add`, `Pause`, `Resume`, `Retry`, `Cancel`, `Remove`,
  `Snapshot`).
- **Verify:** ported `v0.2-go` regression suite plus tests for SQLite restart
  resume, `.ndpart` rename, speed limits, categories, `Remove`, and HTTP/1.1
  ALPN against TLS HTTP/2.

### M2 — IDM-Style GPUI Desktop App *(done — see `plans/M2_GUI.md`)*
- Category sidebar, virtualized download table, toolbar + speed-limit control,
  Add-URL modal, and collapsible segment/worker inspector.
- Pause/resume/cancel/retry/remove actions, search/filter, dark/light theme,
  settings, and System Tray minimize-on-close.
- **Verify:** headless `gpui-kit` UI tests plus live desktop check on Linux and
  Windows.

### M3 — LinkGrabber *(done — see `plans/M3_LINKGRABBER.md`)*
- Opt-in clipboard monitor without stealing focus.
- Batch URL probing (size, filename, availability, duplicate detection).
- Package grouping with bulk edit and one-click move to Downloads.
- **Verify:** core integration tests and headless GUI tests for LinkGrabber.

### M4 — Browser Integration *(done — see `plans/M4_BROWSER.md`)*
- Local IPC server in `ndownloader-gui` (Unix socket on Linux, Named Pipe on
  Windows) with single-instance handoff.
- `ndownloader-host` native messaging bridge forwarding captures to the GUI.
- Shared MV3 extension (`extensions/browser/`) for Chromium and Firefox, plus
  built-in manifest registration in Settings.
- **Verify:** host-to-GUI IPC round-trip test, manifest installer tests, and
  live browser capture check.

## Later (Post-Beta)

- Auto archive extraction (zip/7z/rar, multi-part, password list).
- Media/video grabbing (`yt-dlp`).
- Scheduler, checksum verification, and post-download actions.
- Hoster/debrid plugins and accounts.
- Benchmark HTTP/1.1 vs HTTP/2 on real CDNs.
