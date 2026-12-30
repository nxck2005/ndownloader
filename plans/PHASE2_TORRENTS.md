# Phase 2 Plan: Built-in BitTorrent Tab (`ndownloader` v0.7.0)

> **Status:** Ready for P2-M0 after architecture reviews against qBittorrent 5.3.2 and `libtorrent-rasterbar` 2.1.3 source (based on `main` after `v0.6.1`).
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
   - **Ratio math for pre-existing files (`realRatio`):** Compute share ratio as `total_uploaded / max(total_downloaded, selected_size)` (guarded against `0`), matching qBittorrent's `realRatio`, so seeding files that already existed on disk (`total_downloaded == 0`) does not immediately hit `1.0` and stop.
   - **Keep-seeding override:** Manually resuming a torrent stopped by its seeding limit sets a per-torrent `ignore_seeding_limits` override (persisted in `torrents.sqlite`) so the limit does not immediately stop it again. Setting a new, higher per-torrent limit clears the override.
3. **Core qBittorrent v1 workflow:**
   - Add torrents via `magnet:` link or `.torrent` file (file picker, paste `magnet:?` with `Ctrl+V`/`Cmd+V`).
   - Pre-start Add Torrent dialog: save folder (`~` expansion, absolute path check), start paused toggle, warning/prompt when files already exist at the destination (do not block, so users can seed files they already have), file-selection checkboxes once metadata arrives, and an **"Add now"** option for magnets before metadata finishes loading.
   - Torrent states: `Fetching metadata`, `Checking`, `Queued`, `Downloading`, `Stalled`, `Seeding`, `Paused`, `Completed` (stopped at seeding limit), `Missing files`, `Errored`.
   - Torrent list: roomy and compact rows (matching `ListLayout`), live search, steady 5s download/upload speed and 30s ETA (reusing `format.rs` smoothing), share ratio, and status icons + text.
   - Row & bulk actions: Pause, Resume, Pause All / Resume All (toolbar scoped to active tab; tray menu covers both HTTP and Torrents — never restarting torrents stopped by their seeding limit), Remove (confirmation dialog with **"Also delete downloaded files"** unchecked by default), Force Recheck, **Change save folder / Move**, Copy Magnet Link, Open Folder.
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

## 2. Engine, Build, Packaging & Security Strategy (`libtorrent-rasterbar` 2.1.3+)

### Why `libtorrent-rasterbar` 2.1.3+ (Pinned, Static Everywhere)
- **Same battle-tested engine as qBittorrent** (BSD-3-Clause, compatible with Apache-2.0): full BitTorrent v2 & hybrid support, MSE/PE peer encryption, per-file priorities, force recheck, live tracker editing, rich per-tracker/per-peer stats, BEP-27 private-torrent enforcement, and reliable fast-resume.
- **Built statically from one pinned upstream release (`2.1.3+`) on all 3 OSes:**
  - Do **not** dynamically link `apt` (`libtorrent-rasterbar-dev`) or `brew` (`libtorrent-rasterbar`), because release `.tar.gz` binaries would fail to start on user machines without that system library (even for HTTP-only users), and each OS would ship a different version.
  - Build pinned `libtorrent` + OpenSSL + header-only Boost via CMake/Ninja as static libraries across Linux, macOS, and Windows.
  - **C++ runtime linkage & clean-machine verification:**
    - On Windows, `x64-windows-static-md` still dynamically links `MSVCP140.dll` / `VCRUNTIME140.dll` / `VCRUNTIME140_1.dll`. Either link the static CRT (`/MT` + `+crt-static` if compatible with GPUI and Win32 deps) **or** bundle the MSVC C++ runtime DLLs alongside `ndownloader.exe` in both the `.zip` archive and `packaging/windows/ndownloader.iss`.
    - On Linux, check `libstdc++` / glibc dependencies (`ldd`) — statically link `libstdc++` (`-static-libstdc++`) or pin/document the baseline runner ABI so release binaries start cleanly on standard distros.
    - Verify release binaries start and run on clean Windows and Linux machines/VMs (without dev tools or pre-installed VC++ redistributables) in **P2-M0**.
  - **CI caching:** Do **not** use `vcpkg`'s `x-gha` backend (removed in mid-2025). Cache the pinned CMake build/install prefix directly with `actions/cache` keyed on `(OS, compiler, libtorrent version, OpenSSL version, Boost version)`.
- **Disk I/O mode in 2.1.3 & M0 pass/fail thresholds:**
  - `libtorrent 2.1.3` defaults to **`pread`** disk I/O (including on Windows), not `mmap`. Its header still marks `pread` experimental, so **P2-M0 benchmarks `pread` first on Windows** against explicit pass/fail gates:
    - **SSD write multiplier:** `<= 1.25×` payload bytes written on a real multi-GB transfer, with NTFS sparse allocation verified on partial files (allocated bytes track downloaded bytes, not full torrent size).
    - **Memory stability:** bounded process RSS during a 4+ GB transfer (no runaway growth; target `< 300 MB` steady state).
    - **Fast-resume:** restart resumes a partially downloaded multi-GB torrent in `< 2 s` with `0` verified bytes re-downloaded.
  - **Named fallback disk mode:** If `pread` fails any threshold or hits disk/corruption issues on Windows, switch the session disk constructor to `mmap_disk_io_constructor` (or `posix_disk_io_constructor` on Unix) and re-verify against the exact same pass/fail gates before starting P2-M1.
- **C++ bridge scope (`crates/ndownloader-torrent`):**
  - Thin `cxx` bridge (~800–1,200 LOC of C++) wrapping only `libtorrent` session/handle/alert primitives; all business logic (SQLite persistence, stop reasons, ratio auto-stop, safe file deletion, free-space checks, state classification) stays in Rust.
  - Drop speculative multi-engine traits; keep only a minimal internal fake/mock seam for fast, offline headless GPUI tests. All persistence, delete, resume, BEP-27, and shutdown tests run against real `libtorrent`.
- **Security maintenance & third-party licenses:**
  - Because `libtorrent`, OpenSSL, and Boost are linked statically, we own shipping security fixes. Pin exact versions + SHA-256 tarballs in one build manifest, and require a pre-release check of `libtorrent` and OpenSSL advisories before every release (cutting a prompt patch release on critical CVEs).
  - Ship third-party license notices (`THIRD_PARTY_LICENSES.txt`) for `libtorrent-rasterbar` (BSD-3-Clause), OpenSSL (Apache-2.0), and Boost (BSL-1.0) in all release archives and `packaging/windows/ndownloader.iss`.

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

1. **Shared `SpaceReservations`, separate speed limits:**
   - Refactor `SpaceReservations` in `crates/ndownloader-core/src/file.rs` from `HashMap<DownloadId, SinglePartEntry>` to a tagged key (`ReservationKey::Http(DownloadId)` | `ReservationKey::Torrent(TorrentId)`) supporting multi-file path lists so HTTP downloads and torrents share one free-space pool without ID collisions (`DownloadId(1)` vs `TorrentId(1)`).
   - For torrents, reserve only the remaining bytes of **wanted** files (minus bytes already allocated on disk).
   - Keep HTTP speed limit and Torrent Down/Up speed limits separate.
   - Apply local/LAN peer throttling via **`set_peer_class_filter()`** (mapping local addresses into the global peer class — `ignore_limits_on_local_network` and `rate_limit_utp` are deprecated/compiled out by default in 2.1.3).

2. **Session initialization, PEX & private-torrent (BEP-27) rules:**
   - **Lazy session startup:** If there are 0 saved torrents on launch, do not start `lt::session` until the user adds a torrent or opens a magnet preview (magnet preview starts the session too). HTTP-only users pay zero RAM, sockets, or startup cost.
   - **Configure `settings_pack` BEFORE creating `lt::session`:** Pass UPnP, NAT-PMP, DHT, LSD, listen port, encryption mode, and `alert_queue_size` (raised to `50_000`, well above the 2,000 default so save/delete alerts are never dropped) into `lt::session(params)` before startup so disabled services never fire packets briefly.
   - **PEX is per-torrent (not in `settings_pack`):** Control PEX via `torrent_flags::disable_pex` when adding torrents and when updating existing non-private torrents after a settings change.
   - **Private torrents (BEP-27 invariant):** Private torrents (`private=1`) must **never** use DHT, PEX, or LSD. Keep `libtorrent`'s BEP-27 enforcement intact, never clear `disable_pex` on private torrents, and verify this with an explicit real-`libtorrent` test in P2-M1.
   - **Dedicated background alert & command loop:** Never block the GPUI thread. `.torrent` file parsing, magnet preview polling, and per-selected-torrent peers/trackers/files snapshots are refreshed off the UI thread and served from cached snapshots.

3. **Persistence & state ownership (`<data_dir>/torrents/torrents.sqlite`):**
   - Separate database inside `<data_dir>/torrents/` (owner-only permissions on Unix) with explicit `PRAGMA user_version` from day 1. If `torrents.sqlite` fails to open, show an in-app error banner and keep HTTP downloads working normally.
   - **Torrent settings storage:** Store torrent settings in `torrents.sqlite` (`settings` table, key `'torrent_settings'`), loaded **per-field** with the same backup-on-corrupt-JSON + reset-warning pattern as `Store::load_settings` (never as one nested field inside `AppSettings`).
   - **Numeric `TorrentId(i64)` primary key** (not infohash, because hybrid torrents have both v1 SHA-1 and v2 SHA-256 hashes); store optional `infohash_v1` and `infohash_v2` columns for duplicate detection across both hashes.
   - **One row per torrent (single source of truth):**
     - Our columns: `id`, `infohash_v1`, `infohash_v2`, `save_dir`, `stop_reason` (`'none'` | `'user'` | `'seeding_limit'`), `ignore_seeding_limits` (`0`/`1`), `max_ratio`, `max_seed_minutes`, `sanitized_paths_json`, `created_files_mask`, `deleting` (`0`/`1`), `added_at_ms`.
     - **No separate `paused` boolean column:** `stop_reason != 'none'` is the sole source of truth for whether a torrent is stopped, preventing two columns from ever disagreeing.
     - `libtorrent` blobs in the same row: `resume_data BLOB` + `torrent_data BLOB` (atomic SQLite updates — no half-written `.fastresume` files).
     - **No separate `active_ms` column:** read active, finished, and seeding durations directly from `libtorrent` status/resume data.
     - On load, **our columns win** and overwrite `libtorrent`'s resume `save_path` and paused flags.
   - **When to save resume data:**
     - On every important state change (add, pause, resume, finish, ratio stop, file selection/priority change, change folder/move, speed cap change).
     - On a **5-minute periodic timer** (so a crash loses at most ~5 minutes of progress, not an hour), calling `save_resume_data` **only** on torrents where `handle.need_save_resume_data()` is true (never touching idle torrents or `Missing files` rows).
     - On clean shutdown.

4. **Missing files (`fastresume_rejected_alert` + `stop_when_ready`) & recovery:**
   - Load saved torrents with `torrent_flags::stop_when_ready` so a torrent on an unplugged drive pauses inside `libtorrent` immediately instead of re-downloading from 0%.
   - Detect missing files from **`fastresume_rejected_alert`** (missing file / path error) and post-load file existence checks for torrents with saved progress:
     - Transition to **`Missing files`** and **refuse to overwrite its saved `resume_data` blob** (so neither the 5-minute timer nor shutdown can clobber real progress with `libtorrent`'s post-check 0%).
     - Healthy torrents (`stop_reason == 'none'`) are automatically resumed (with `auto_managed` set) once `stop_when_ready` completes.
   - **Recovery actions on a `Missing files` row:**
     - **Resume:** verifies whether the expected files/volume have returned at `save_dir`; if still missing, stays `Missing files` and shows an error banner without wiping progress; if back, re-adds/resumes using the preserved `resume_data`.
     - **Force Recheck:** re-hashes whatever files currently exist in `save_dir`, updates progress from disk, and re-enables normal resume saves once checking completes.
     - **Change save folder / Move:** lets the user pick a new folder (e.g., after moving files or a drive-letter change); updates `save_dir` in SQLite and rechecks/resumes at the new location. (For healthy torrents, uses `libtorrent`'s `move_storage` and updates `save_dir` once `storage_moved_alert` succeeds.)

5. **Magnet metadata preview & adding before metadata arrives:**
   - Check `infohash_v1` / `infohash_v2` against existing torrents first; refuse duplicates before starting a preview so canceling a preview can never remove a real torrent.
   - Add a temporary preview torrent with **`torrent_flags::upload_mode`**, **`auto_managed` cleared**, and **`paused` cleared**, pointed at an isolated temporary directory (never session-wide `disabled_storage`, which discards all data for real downloads; clearing `auto_managed` prevents `libtorrent` from exiting `upload_mode` after 10 minutes).
   - Once `metadata_received_alert` arrives in the Add dialog, extract the `.torrent` metadata + sanitized file list, remove the temporary torrent and clean up its temp folder, then add the real torrent fresh with the user's chosen folder and file selections.
   - **Adding a magnet before metadata arrives ("Add now"):** Allowed in the Add dialog. The row is saved in `torrents.sqlite` with the magnet URI and chosen `save_dir`, and fetches metadata using the same temporary `upload_mode` (`!auto_managed`, `!paused`) handle in an isolated temp folder so `libtorrent` never touches `save_dir` with unsanitized names. Once `metadata_received_alert` arrives, remove the temporary handle, run the single sanitized path list, pre-existing file check (pausing as `user` with a warning banner if any files already exist), shared `SpaceReservations` check, and `created_files_mask` capture, then add the real torrent fresh with `renamed_files` into `save_dir`.

6. **Single sanitized path list, pre-existing files & crash-safe delete:**
   - **One path list for everything:** Sanitize `.torrent` relative file paths once in Rust (rejecting/cleaning `..`, absolute paths, drive prefixes, control characters, Windows reserved names `CON`/`NUL`/trailing dots/spaces, and oversized path components). Use that **exact same path list** for:
     1. Pre-add file existence checks (warning/asking the user before adding, without blocking seeding of existing files).
     2. Passing every renamed path to `libtorrent` via `add_torrent_params::renamed_files` (so Rust and `libtorrent` never disagree on on-disk filenames).
     3. Recording `created_files_mask` (which files did **not** exist before adding) and storing `sanitized_paths_json` in `torrents.sqlite`.
     4. Deleting files on remove.
   - Do **not** use `libtorrent`'s `delete_files` flag (which deletes pre-existing files too). Instead, on Remove with **"Also delete downloaded files"**:
     1. Persist `deleting = 1` in `torrents.sqlite` first.
     2. Remove the torrent from `libtorrent` with `delete_partfile` (so `libtorrent` closes all handles and removes its `.parts` file).
     3. Wait **only** for `torrent_deleted_alert` or `torrent_delete_failed_alert` — **never** start deleting on `torrent_removed_alert` (files may still be open). If `torrent_delete_failed_alert` has an empty error code (meaning no storage existed yet), treat storage cleanup as complete and continue; if it has a real error, keep `deleting = 1` in SQLite, surface the error in the banner, and retry on next startup.
     4. Delete only files marked in `created_files_mask` (plus empty subdirectories created by the torrent inside `save_dir`, never `save_dir` itself or sibling files).
     5. If any file cannot be deleted (e.g., locked on Windows): keep `deleting = 1` in `torrents.sqlite`, surface the locked filename in the error banner (keeping a Retry Delete action / errored delete state), and automatically retry deleting remaining `deleting = 1` rows on the next startup.
     6. Once our created files are gone, delete the SQLite row. If any pre-existing files were kept (not in `created_files_mask`), tell the user in the status banner (e.g. `"Removed torrent; kept N pre-existing file(s)"`).

7. **User Pause, Pause All / Resume All & seeding auto-stop:**
   - **User pause must clear `auto_managed`** alongside `pause()` (otherwise `libtorrent` restarts the torrent automatically); resuming sets `auto_managed` back on and calls `resume()`.
   - Persist `stop_reason` (`'none'` | `'user'` | `'seeding_limit'`) so `Pause all` only pauses active torrents (setting `'user'`) and `Resume all` only resumes `'user'`-stopped torrents — never restarting torrents stopped at their seeding limit (even across restarts).
   - Enforce seeding ratio (`1.0` default, using `realRatio`) and seeding time limits in `TorrentManager` (since `libtorrent`'s ratio setting does not stop torrents by itself), unless `ignore_seeding_limits == 1`.

8. **Clean shutdown, Windows logoff & reopen-while-closing:**
   - On app quit: call **`session.pause()`** (NOT per-torrent `pause()`, so active torrents are not recorded as user-paused!), request `save_resume_data` for all torrents needing saves (skipping `Missing files` rows!), wait for saves with a **30-second inactivity timeout** (resetting whenever another torrent finishes saving) plus up to **2 seconds** for tracker `stopped` announces, flush SQLite, then drop `store`, `runtime`, and `_instance_lock` before launching the auto-updater.
   - **Windows shutdown hook (proven in P2-M0):** Intercept `WM_QUERYENDSESSION` / `WM_ENDSESSION` and call `ShutdownBlockReasonCreate` while saving on OS shutdown/logoff without clashing with GPUI's window loop.
   - **Reopening while shutting down:** Because clean shutdown can take 30+ seconds, if `SingleInstanceLock::try_acquire` sees the lock held and `ShowWindow` IPC fails (the closing instance already dropped its IPC socket), keep retrying lock acquisition across the full shutdown window (e.g. every 250 ms for up to 35 seconds) — optionally showing a brief notice if still waiting past ~2 seconds — instead of silently exiting.

9. **Regression safety & `AGENTS.md` updates:**
   - All existing workspace tests must keep passing untouched.
   - Before beta release, update `AGENTS.md` to mark the `.ndpart` sparse-file and HTTP connection-limiter invariants as **HTTP engine only**, add `crates/ndownloader-torrent` to the crate boundaries, and record the torrent invariants (BEP-27 private torrents, single sanitized path list, `created_files_mask` safe delete).

---

## 4. Phased Milestones

### Pre-Phase 2 (completed locally on `main` ahead of `v0.6.1`)
- `store.rs` + `app.rs`: Per-field settings loading, unknown-key preservation, backup-and-reset recovery for unreadable JSON with a one-time GUI warning banner, and single source of defaults on `AppSettings`.
- `manager_tests.rs`: Deterministic `hang_after` fix for the flaky Linux cancel-retry race test.
- `update.rs`: Fixed `is_newer()` so pre-release installs (e.g. `0.7.0-beta.1`) automatically upgrade to `0.7.0` and newer full releases while stable installs still skip pre-releases.

### P2-M0 — Pinned Static `libtorrent` 2.1.3+ Spike, CI, Windows Disk/RAM & Shutdown Proof
- Build pinned static `libtorrent-rasterbar` (2.1.3+) + OpenSSL + header-only Boost via CMake/Ninja across Linux, macOS, and Windows with `actions/cache` (no `apt`/`brew` dynamic libs, no `vcpkg` `x-gha`).
- Solve & verify C++ runtime packaging on clean machines (static CRT or bundled VC++ runtime DLLs on Windows; checked `libstdc++`/glibc on Linux).
- Scaffold `crates/ndownloader-torrent` with minimal `cxx` bridge (`session`, `set_peer_class_filter`, `alert_queue_size`, `upload_mode` + `!auto_managed` + `!paused` preview, `disable_pex`, `stop_when_ready`, `fastresume_rejected_alert`, `save_resume_data`, `remove_torrent` + `torrent_deleted_alert`/`torrent_delete_failed_alert`, `session.pause()`).
- **Risk-first Windows validation (moved up from M4):**
  - Loopback peer transfer test (`127.0.0.1`, no internet) on Linux, macOS, and Windows CI.
  - Prove the Windows shutdown hook (`ShutdownBlockReasonCreate` / `WM_QUERYENDSESSION`) alongside GPUI.
  - Benchmark `2.1.3` default **`pread`** disk I/O on Windows (real multi-GB transfer) against explicit pass/fail thresholds (`<= 1.25×` disk writes + NTFS sparse verified, `< 300 MB` steady RSS, `< 2 s` fast-resume with `0` bytes re-downloaded), falling back to `mmap_disk_io_constructor` if `pread` fails.

### P2-M1 — Core `ndownloader-torrent` Manager & Reliability Suite
- Refactor `SpaceReservations` in `ndownloader-core::file` to tagged keys (`Http` | `Torrent`) + multi-file path tracking.
- Implement `TorrentManager` (lazy session start including magnet preview, background alert/command loop, cached snapshots + off-UI `.torrent`/peers/trackers loading, shared `SpaceReservations`, per-torrent `disable_pex`).
- Implement `torrents.sqlite` (`PRAGMA user_version`, per-field `torrent_settings` with backup-on-corrupt, numeric `TorrentId`, v1+v2 infohashes, `stop_reason` alone, `ignore_seeding_limits`, `sanitized_paths_json`, `created_files_mask`, `deleting` mark, 5-minute `need_save_resume_data` timer + state-change saves, corrupted-DB fallback that keeps HTTP working).
- Implement `Missing files` detection (`fastresume_rejected_alert`, never overwriting saved progress) + Resume / Force Recheck / Change save folder, `realRatio` seeding auto-stop (`1.0` default) + keep-seeding override, "Add now" post-metadata checks, single sanitized path list (`renamed_files`), safe delete (`torrent_deleted_alert` / `torrent_delete_failed_alert` only, locked-file retention + startup retry, kept-file user notice), and clean shutdown (`session.pause()`, 30s inactivity + 2s tracker stop + Windows shutdown delay + 35s reopen-while-closing retry).
- **Verify (real `libtorrent` tests):**
  - Single-file & multi-file loopback transfers (byte-exact), selective skip, file priorities.
  - Private torrent (BEP-27) never uses DHT, PEX, or LSD (even when global PEX is enabled).
  - Pause (`!auto_managed`) -> restart -> resume without losing verified pieces or auto-restarting.
  - Unplugged/missing file -> `Missing files` without overwriting saved progress -> Resume (missing vs restored), Force Recheck, and Change save folder.
  - Seeding pre-existing files (`realRatio` does not stop at 0 downloaded), ratio `1.0` auto-stop, manual resume keeps seeding (`ignore_seeding_limits`), and `Pause all` / `Resume all` across restart.
  - Single sanitized path list (`renamed_files`), malicious `.torrent` path traversal rejection, pre-existing file preservation + kept-file notice, crash-safe `deleting` recovery, and locked-file delete error + retry.
  - "Add now" magnet arriving with existing files pauses with warning instead of overwriting.
  - Quit edge cases: **quit right after adding**, **quit during a magnet preview**, **quit during a delete**, and **quit with active torrents preserves `stop_reason == 'none'`**.
  - Multi-threaded concurrent add/pause/resume/remove/snapshot stress test with external timeout.

### P2-M2 — Sidebar Two-Tab Shell, Torrents List & Add Dialog (`ndownloader-gui`)
- Add `Downloads | Torrents` two-tab switcher at the top of the sidebar in `app.rs` (preserving all existing Downloads tab IDs and tests).
- Add `torrents_view.rs`: status filters (`All`, `Downloading`, `Seeding`, `Completed`, `Paused`, `Checking`, `Missing files`, `Errored`) with counts, roomy + compact rows, steady 5s Down/Up speeds & 30s ETA, search, toolbar actions (including Change save folder / Move), and paste `magnet:?` shortcut.
- Add Torrent modal (`dialogs.rs`): magnet or `.torrent` picker (parsed off-UI), save folder (`~` expansion), pre-existing files confirmation, start paused toggle, **"Add now"** before metadata arrives, and live file checkboxes (`upload_mode` + `!auto_managed` + `!paused` temp preview for magnets, duplicate rejection before preview).
- Add Remove Torrent modal ("Also delete downloaded files" unchecked by default, surfacing kept pre-existing files or locked-file errors in the banner) and Torrent Speed Limit modal (Down + Up caps; rename existing HTTP cap clearly).
- **Verify:** Headless `gpui-kit` tests using the thin UI test fake + all existing Downloads GUI tests untouched.

### P2-M3 — qBittorrent Details Inspector, Torrent Settings & Tray/Shutdown Wiring
- Add `torrent_inspector.rs`: collapsible right-hand panel with 4 tabs (**General** + piece grid, **Files** with checkboxes & priorities, **Trackers** with add/remove, **Peers**).
- Add **Torrents** card to `settings_view.rs` backed by `torrents.sqlite` per-field settings (default folder, listen port, UPnP/NAT-PMP, DHT/PEX/LSD, encryption mode, Down/Up caps, max active downloads/seeds, default ratio `1.0` & max seeding time).
- Wire `TorrentManager` into `main.rs` (lazy start, graceful `session.pause()` shutdown before `store`/`_instance_lock` drop and before `updater.install()`, 35s reopen-while-closing retry, Windows shutdown hook) and `tray.rs` (`Pause All` / `Resume All` across both tabs).
- **Verify:** Headless GPUI tests for all 4 inspector tabs, file toggles/priorities, settings persistence (including `v0.6.1` settings upgrade test), and real-`libtorrent` shutdown integration test.

### P2-M4 — Packaging, Docs & `v0.7.0-beta.1` Release
- Update `AGENTS.md` (mark `.ndpart` and HTTP connection-limiter invariants as HTTP-only, add `crates/ndownloader-torrent` crate boundary and torrent invariants).
- Update `.github/workflows/release.yml` and `packaging/windows/ndownloader.iss` (bundle `THIRD_PARTY_LICENSES.txt` for `libtorrent`, OpenSSL, and Boost; bundle VC++ runtime DLLs if using dynamic CRT; verify `ndownloader-host` remains pure Rust and tiny, and verify clean-machine startup).
- Document the pinned-dependency security-update checklist for `libtorrent` and OpenSSL.
- Cut **`v0.7.0-beta.1`** first (stable `v0.6.1` installs skip pre-releases while `0.7.0-beta.1` installs will upgrade cleanly to `0.7.0` thanks to the `is_newer()` fix) and verify real-world multi-GB Windows downloads, SSD writes, RAM, seeding ratio stop, and self-update before promoting to `v0.7.0`.
