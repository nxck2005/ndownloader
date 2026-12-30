# Phase 2 Plan: Built-in BitTorrent Tab (`ndownloader` v0.7.0)

> **Status:** Updated after architecture review against qBittorrent 5.3.2 and `libtorrent-rasterbar` 2.1.3 source (based on `main` after `v0.6.1`).
> **Engine decision:** **Locked to `libtorrent-rasterbar` 2.1.3+**, built statically from a pinned source version on Windows, Linux, and macOS via a thin C++ `cxx` bridge in `crates/ndownloader-torrent`.

---

## 1. Goal & Locked Scope

Turn `ndownloader` into a single desktop app that replaces both an HTTP download manager (IDM / JDownloader) and a BitTorrent client (qBittorrent), without regressing the existing HTTP engine, SSD friendliness, or clean GPUI feel.

### Locked Product & UX Decisions
1. **Two-tab mode switcher at the top of the sidebar (`Downloads` | `Torrents`):**
   - **Downloads** keeps the exact current sidebar (`All downloads`, `Active`, `Finished`, `LinkGrabber`, categories), list, and right-hand inspector.
   - **Torrents** swaps the sidebar to torrent filters (`All`, `Downloading`, `Seeding`, `Completed`, `Paused`, `Checking`, `Missing files`, `Errored`), shows the torrent list, and opens a qBittorrent-style right-hand inspector.
   - **Settings** remains shared at the bottom of the sidebar, gaining a dedicated **Torrents** section.
   - Speed limits stay **separate** between HTTP and Torrents (rename the existing HTTP "global" speed-limit label so it clearly applies to HTTP downloads, while Torrents has its own Down + Up speed limits).
2. **Default seeding behavior (locked):**
   - **Stop seeding at share ratio `1.0` by default** (since the app closes to the tray, seeding forever by default would upload unnoticed for weeks).
   - Configurable globally in Settings and per-torrent: custom share ratio, max seeding time, seed forever, or stop immediately at 100%.
3. **Core qBittorrent v1 workflow:**
   - Add torrents via `magnet:` link or `.torrent` file (file picker, paste `magnet:?` with `Ctrl+V`/`Cmd+V`).
   - Pre-start Add Torrent dialog: save folder (`~` expansion, absolute path check), start paused toggle, warning/prompt when files already exist at the destination (do not block, so users can seed files they already have), and file-selection checkboxes once metadata is loaded.
   - Torrent states: `Fetching metadata`, `Checking`, `Queued`, `Downloading`, `Stalled`, `Seeding`, `Paused`, `Completed` (stopped at seeding limit), `Missing files`, `Errored`.
   - Torrent list: roomy and compact rows (matching `ListLayout`), live search, steady 5s download/upload speed and 30s ETA (reusing `format.rs` smoothing), share ratio, and status icons + text.
   - Row & bulk actions: Pause, Resume, Pause All / Resume All (toolbar scoped to active tab; tray menu covers both HTTP and Torrents — never restarting torrents stopped by their seeding limit), Remove (confirmation dialog with **"Also delete downloaded files"** unchecked by default), Force Recheck, Copy Magnet Link, Open Folder.
   - Right-hand details inspector with 4 sub-tabs:
     - **General:** progress, piece map grid, down/up speeds, ETA, share ratio, active/seeding time (from `libtorrent`), save path, v1/v2 infohashes, comment/created-by, error text.
     - **Files:** file tree/list with per-file progress, skip/download checkboxes, and priority levels (`Skip`, `Normal`, `High`, `Max`).
     - **Trackers:** tracker URL, status, seeds/peers, next announce / error message, plus add/remove tracker.
     - **Peers:** IP:port, client name, flags, progress, down/up rates.

### Explicitly Out of Scope for Phase 2 v1 (Phase 2.1+)
- VPN network-interface binding / kill-switch.
- Sequential download / download first & last pieces first.
- OS `magnet:` URI handler, `.torrent` file association, and browser extension magnet interception (requires installer registry changes and a new `ndownloader-ipc` message).
- RSS auto-downloader, search plugins, built-in Web UI, super-seeding, torrent creator.

---

## 2. Engine, Build & Security Strategy (`libtorrent-rasterbar` 2.1.3+)

### Why `libtorrent-rasterbar` 2.1.3+ (Pinned, Static Everywhere)
- **Same battle-tested engine as qBittorrent** (BSD-3-Clause, compatible with Apache-2.0): full BitTorrent v2 & hybrid support, MSE/PE peer encryption, per-file priorities, force recheck, live tracker editing, rich per-tracker/per-peer stats, and reliable fast-resume.
- **Built statically from one pinned upstream release (`2.1.3+`) on all 3 OSes:**
  - Do **not** dynamically link `apt` (`libtorrent-rasterbar-dev`) or `brew` (`libtorrent-rasterbar`), because release `.tar.gz` binaries would fail to start on user machines without that system library (even for HTTP-only users), and each OS would ship a different version.
  - Build pinned `libtorrent` + OpenSSL + header-only Boost via CMake/Ninja as static libraries across Linux, macOS, and Windows (`x64-windows-static-md`), producing self-contained binaries with no extra runtime DLLs/`.so`/`.dylib` dependencies.
  - **CI caching:** Do **not** use `vcpkg`'s `x-gha` backend (removed in mid-2025). Cache the pinned CMake build/install prefix directly with `actions/cache` keyed on `(OS, compiler, libtorrent version, OpenSSL version, Boost version)` (or a NuGet/files binary cache).
- **Disk I/O mode in 2.1.3:**
  - `libtorrent 2.1.3` defaults to **`pread`** disk I/O (including on Windows), not `mmap`. Its header still marks `pread` experimental, so **P2-M0 benchmarks `pread` first on Windows** (SSD write ratio, RAM stability, sparse allocation, speed) before locking it in.
- **C++ bridge scope (`crates/ndownloader-torrent`):**
  - Thin `cxx` bridge (~800–1,200 LOC of C++) wrapping only `libtorrent` session/handle/alert primitives; all business logic (SQLite persistence, stop reasons, ratio auto-stop, safe file deletion, free-space checks, state classification) stays in Rust.
  - Drop speculative multi-engine traits; keep only a minimal internal fake/mock seam for fast, offline headless GPUI tests. All persistence, delete, resume, and shutdown tests run against real `libtorrent`.
- **Security maintenance (static linking cost):**
  - Because `libtorrent` and OpenSSL are linked statically, we own shipping their security patches. Pin exact versions + SHA-256 tarballs in one build manifest, and include a release-checklist step to check `libtorrent` and OpenSSL advisories before every release (and cut a prompt patch release on critical CVEs).

---

## 3. Architecture, Persistence & `libtorrent` Invariants

```text
crates/
├── ndownloader-core     # HTTP engine, LinkGrabber, shared SpaceReservations, ndownloader.sqlite (HTTP + AppSettings)
├── ndownloader-ipc      # Unchanged in v1: stays tiny for ndownloader-host
├── ndownloader-host     # Unchanged: never depends on ndownloader-torrent
├── ndownloader-torrent  # NEW: UI-agnostic TorrentManager, torrents.sqlite, libtorrent 2.1.3+ cxx bridge
└── ndownloader-gui      # GPUI desktop app: Downloads | Torrents switcher, torrent views/dialogs/inspector
```

### Key Design Rules

1. **Shared free space, separate speed limits:**
   - Share `SpaceReservations` from `ndownloader-core` with `TorrentManager` so concurrent HTTP downloads and torrents cannot together over-commit free space on the same volume (counting only wanted files for torrents, minus bytes already allocated on disk).
   - Keep HTTP speed limit and Torrent Down/Up speed limits separate.
   - Apply local/LAN peer throttling via **`set_peer_class_filter()`** (mapping local addresses into the global peer class — `ignore_limits_on_local_network` and `rate_limit_utp` are deprecated/compiled out by default in 2.1.3).

2. **Session initialization & alerts:**
   - **Lazy session startup:** If there are 0 saved torrents on launch, do not start `lt::session` until the user adds a torrent or opens a magnet preview (magnet preview starts the session too). HTTP-only users pay zero RAM, sockets, or startup cost.
   - **Configure `settings_pack` BEFORE creating `lt::session`:** Pass UPnP, NAT-PMP, DHT, PEX, LSD, listen port, encryption mode, and `alert_queue_size` (raised to `50_000`, well above the 2,000 default so save/remove/delete-failed alerts are never dropped) into `lt::session(params)` before startup so disabled services never fire packets briefly.
   - **Dedicated background alert & command loop:** Never block the GPUI thread. `.torrent` file parsing, magnet preview polling, and per-selected-torrent peers/trackers/files snapshots are refreshed off the UI thread and served from cached snapshots.

3. **Persistence & state ownership (`<data_dir>/torrents/torrents.sqlite`):**
   - Separate database inside `<data_dir>/torrents/` (owner-only permissions on Unix) with explicit `PRAGMA user_version` from day 1. If `torrents.sqlite` fails to open, show an in-app error banner and keep HTTP downloads working normally.
   - **Numeric `TorrentId(i64)` primary key** (not infohash, because hybrid torrents have both v1 SHA-1 and v2 SHA-256 hashes); store optional `infohash_v1` and `infohash_v2` columns for duplicate detection across both hashes.
   - **One row per torrent (single source of truth):**
     - Our columns: `id`, `infohash_v1`, `infohash_v2`, `save_dir`, `paused`, `stop_reason` (`none` / `user` / `seeding_limit`), `max_ratio`, `max_seed_minutes`, `created_files_mask`, `deleting`, `added_at_ms`.
     - `libtorrent` blobs in the same row: `resume_data BLOB` + `torrent_data BLOB` (atomic SQLite updates — no half-written `.fastresume` files).
     - **Do not store a separate `active_ms` column** — read active, finished, and seeding durations directly from `libtorrent` status/resume data.
     - On load, **our columns win** and overwrite `libtorrent`'s resume `save_path` and paused flags.
   - **When to save resume data:** On every important state change (add, pause, resume, finish, ratio stop, file selection/priority change, move, speed cap change), on a periodic timer (every 60 minutes, matching qBittorrent), and on clean shutdown.

4. **Missing files & `stop_when_ready`:**
   - Load saved torrents with `torrent_flags::stop_when_ready` so a torrent on an unplugged drive pauses inside `libtorrent` immediately instead of re-downloading from 0%.
   - Because `stop_when_ready` pauses healthy torrents too, once `libtorrent` finishes checking/loading a torrent:
     - If files are missing on a torrent that previously had progress, transition it to **`Missing files`** and **refuse to overwrite its saved `resume_data` blob** (so the periodic save timer or shutdown can never clobber real progress with `libtorrent`'s post-check 0%).
     - Otherwise, if our `paused` flag is `false`, automatically resume the healthy torrent.

5. **Magnet metadata preview (Add Torrent dialog):**
   - Check `infohash_v1` / `infohash_v2` against existing torrents first; refuse duplicates before starting a preview so canceling a preview can never remove a real torrent.
   - Add a temporary preview torrent with **`torrent_flags::upload_mode`** pointed at an isolated temporary directory (never session-wide `disabled_storage`, which discards all data for real downloads!).
   - Once `metadata_received_alert` arrives, extract the `.torrent` metadata + file list, remove the temporary torrent and clean up its temp folder, then add the real torrent fresh with the user's chosen folder and file selections.

6. **Safe delete, pre-existing files & crash-safe deletion:**
   - When adding a torrent whose files already exist on disk, warn/ask the user before adding (do not block, so seeding existing files works cleanly).
   - Record which file indices did **not** exist on disk before adding (`created_files_mask`).
   - Do **not** use `libtorrent`'s `delete_files` flag (which deletes pre-existing files too). Instead, on Remove with **"Also delete downloaded files"**:
     1. Persist `deleting = 1` in `torrents.sqlite` first.
     2. Remove the torrent from `libtorrent` with `delete_partfile` (so `libtorrent` closes all handles and removes its `.parts` file).
     3. Wait for `torrent_removed_alert` / `torrent_deleted_alert` **and handle `torrent_delete_failed_alert`** (surfacing errors in the in-app banner with the file name).
     4. Delete only files marked in `created_files_mask` (plus empty subdirectories created by the torrent inside `save_dir`, never the save folder or sibling files), then delete the SQLite row.
     5. On startup, finish deleting any rows still marked `deleting = 1` from a crash or quit mid-delete.
   - **Untrusted `.torrent` path safety:** Reject or sanitize `..`, absolute paths, drive prefixes, control characters, and Windows reserved names (`CON`, `NUL`, trailing dots/spaces) in multi-file `.torrent` entries before writing anything to disk.

7. **Pause All / Resume All & seeding auto-stop:**
   - Persist `stop_reason` (`user` vs `seeding_limit`) so `Pause all` only pauses active torrents and `Resume all` only resumes `user`-paused torrents — never restarting torrents that stopped at their seeding limit (even across restarts), while still letting the user resume any single torrent manually.
   - Enforce seeding ratio (`1.0` default) and seeding time limits in `TorrentManager` (since `libtorrent`'s ratio setting does not stop torrents by itself).

8. **Clean shutdown, Windows logoff & reopen-while-closing:**
   - On app quit: pause active torrents, request `save_resume_data` for all torrents needing saves (skipping `Missing files` rows!), wait for saves with a **30-second inactivity timeout** (resetting whenever another torrent saves) plus up to **2 seconds** for tracker `stopped` announces, flush SQLite, then drop `store`, `runtime`, and `_instance_lock` before launching the auto-updater.
   - On Windows: register `ShutdownBlockReasonCreate` / handle `WM_QUERYENDSESSION` while saving on OS shutdown/logoff.
   - Reopening while shutting down: if `SingleInstanceLock::try_acquire` sees the lock held and `ShowWindow` IPC fails (because the closing instance already dropped its IPC socket), retry acquiring the lock briefly (e.g., up to a few seconds) instead of silently exiting.

9. **Regression safety:**
   - All existing workspace tests (116 on Linux/macOS, 110 on Windows as of `v0.6.1`, plus new settings/cancel tests) must keep passing untouched.

---

## 4. Phased Milestones

### Pre-Phase 2 (on `main`, separate commits before P2-M0)
- Fix `Store::load_settings` / `Store::save_settings` so each field decodes independently, unknown future keys are preserved, and unreadable stored JSON is never overwritten with defaults.
- Fix the flaky Linux cancel-retry race test (`cancel_then_retry_and_cancel_remove_readd_finish_without_cleanup_race`) by preventing completion before `cancel()` fires (using deterministic `hang_after` instead of timing sleeps).

### P2-M0 — Pinned Static `libtorrent` 2.1.3+ Spike, CI & Windows Disk/RAM Proof
- Build pinned static `libtorrent-rasterbar` (2.1.3+) + OpenSSL + header-only Boost via CMake/Ninja across Linux, macOS, and Windows with `actions/cache` (no `apt`/`brew` dynamic libs, no `vcpkg` `x-gha`).
- Scaffold `crates/ndownloader-torrent` with minimal `cxx` bridge (`session`, `set_peer_class_filter`, `alert_queue_size`, `upload_mode` preview, `stop_when_ready`, `save_resume_data`, `remove_torrent` + delete alerts).
- **Risk-first Windows validation (moved up from M4):**
  - Loopback peer transfer test (two local peers on `127.0.0.1`, no internet) on Linux, macOS, and Windows CI.
  - Benchmark `2.1.3` default **`pread`** disk I/O on Windows (real multi-GB transfer): measure SSD write multiplier, NTFS sparse behavior, RAM footprint, and fast-resume across restart.

### P2-M1 — Core `ndownloader-torrent` Manager & Reliability Suite
- Implement `TorrentManager` (lazy session start including magnet preview, background alert/command loop, cached snapshots + off-UI `.torrent`/peers/trackers loading, shared `SpaceReservations`).
- Implement `torrents.sqlite` (`PRAGMA user_version`, numeric `TorrentId`, v1+v2 infohashes, `stop_reason`, `created_files_mask`, `deleting` mark, periodic + state-change saves, corrupted-DB fallback that keeps HTTP working).
- Implement `Missing files` detection (without overwriting saved progress), `stop_when_ready` healthy-torrent auto-restart, seeding ratio (`1.0` default) & seeding-time auto-stop, safe delete + failed-delete alert handling, `.torrent` path traversal sanitization, and clean shutdown (30s inactivity + 2s tracker stop + Windows shutdown delay + reopen-while-closing retry).
- **Verify (real `libtorrent` tests):**
  - Single-file & multi-file loopback transfers (byte-exact), selective skip, file priorities.
  - Pause -> restart -> resume without losing verified pieces.
  - Unplugged/missing file -> `Missing files` state without overwriting saved progress.
  - Seeding ratio `1.0` auto-stop + `Pause all` / `Resume all` across restart (never restarts ratio-stopped rows).
  - Pre-existing file warning/preservation + crash-safe `deleting` mark recovery + locked-file delete error.
  - Malicious `.torrent` path traversal rejection.
  - Quit edge cases: **quit right after adding**, **quit during a magnet preview**, and **quit during a delete**.
  - Multi-threaded concurrent add/pause/resume/remove/snapshot stress test with external timeout.

### P2-M2 — Sidebar Two-Tab Shell, Torrents List & Add Dialog (`ndownloader-gui`)
- Add `Downloads | Torrents` two-tab switcher at the top of the sidebar in `app.rs` (preserving all existing Downloads tab IDs and tests).
- Add `torrents_view.rs`: status filters (`All`, `Downloading`, `Seeding`, `Completed`, `Paused`, `Checking`, `Missing files`, `Errored`) with counts, roomy + compact rows, steady 5s Down/Up speeds & 30s ETA, search, toolbar actions, and paste `magnet:?` shortcut.
- Add Torrent modal (`dialogs.rs`): magnet or `.torrent` picker (parsed off-UI), save folder (`~` expansion), pre-existing files confirmation, start paused toggle, and live file checkboxes (`upload_mode` temp preview for magnets, duplicate rejection before preview).
- Add Remove Torrent modal ("Also delete downloaded files" unchecked by default) and Torrent Speed Limit modal (Down + Up caps; rename existing HTTP cap clearly).
- **Verify:** Headless `gpui-kit` tests using the thin UI test fake + all existing Downloads GUI tests untouched.

### P2-M3 — qBittorrent Details Inspector, Torrent Settings & Tray/Shutdown Wiring
- Add `torrent_inspector.rs`: collapsible right-hand panel with 4 tabs (**General** + piece grid, **Files** with checkboxes & priorities, **Trackers** with add/remove, **Peers**).
- Add **Torrents** card to `settings_view.rs` (default folder, listen port, UPnP/NAT-PMP, DHT/PEX/LSD, encryption mode, Down/Up caps, max active downloads/seeds, default ratio `1.0` & max seeding time).
- Wire `TorrentManager` into `main.rs` (lazy start, graceful shutdown before `store`/`_instance_lock` drop and before `updater.install()`) and `tray.rs` (`Pause All` / `Resume All` across both tabs).
- **Verify:** Headless GPUI tests for all 4 inspector tabs, file toggles/priorities, settings persistence (including `v0.6.1` settings upgrade test), and real-`libtorrent` shutdown integration test.

### P2-M4 — Packaging & `v0.7.0-beta.1` Release
- Update `.github/workflows/release.yml` and `packaging/windows/ndownloader.iss` (verify `ndownloader-host` remains pure Rust and tiny, and release binaries have zero external `libtorrent`/OpenSSL shared-lib dependencies).
- Document the pinned-dependency security-update checklist for `libtorrent` and OpenSSL.
- Cut **`v0.7.0-beta.1`** first (our auto-updater skips pre-releases, so `v0.6.1` installs stay untouched while testing real-world multi-GB Windows downloads, SSD writes, RAM, seeding ratio stop, and self-update before promoting to `v0.7.0`).
