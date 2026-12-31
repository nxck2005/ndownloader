# Phase 2 Plan: Built-in BitTorrent Tab (`ndownloader` v0.7.0)

> **Status:** Ready for P2-M0 after architecture reviews against qBittorrent 5.3.2, `libtorrent-rasterbar` 2.1.3 source, and Win32 shutdown rules (based on `main` after `v0.6.1`).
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
   - **Ratio math (consistent across UI and stop rule):** Use `libtorrent`'s persistent lifetime counters `all_time_upload` and `all_time_download` (never session-only `total_upload` / `total_download`, which reset on every pause), computing `all_time_upload / max(all_time_download, total_done)` (guarded against `0`). Pre-existing files (`all_time_download == 0`) will not stop immediately at 100%, and the UI displays the exact same ratio value that the stop rule enforces.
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
    - Verify release binaries start and run on clean Windows and Linux machines/VMs (without dev tools or pre-installed VC++ redistributables) in **P2-M4** once VC++ runtime DLLs are bundled in the zip and installer.
  - **CI caching:** Do **not** use `vcpkg`'s `x-gha` backend (removed in mid-2025). Cache the pinned CMake build/install prefix directly with `actions/cache` keyed on `(OS, compiler, libtorrent version, OpenSSL version, Boost version)`.
- **Disk I/O mode in 2.1.3 & M0 pass/fail thresholds:**
  - Always use **`storage_mode_sparse`** (never full preallocation).
  - `libtorrent 2.1.3` defaults to **`pread`** disk I/O (including on Windows), not `mmap`. Its header still marks `pread` experimental, so **P2-M0 benchmarks `pread` first on Windows** against explicit pass/fail gates:
    - **SSD write multiplier:** `<= 1.25×` payload bytes written on a real multi-GB transfer, measured with **OS physical/logical disk write byte counters** (e.g. Windows PerfMon `\LogicalDisk(...)\Disk Write Bytes/sec` / ETW — never process `IO_COUNTERS` or `libtorrent` stats, which miss kernel NTFS zero-filling), plus NTFS sparse allocation verified on partial files (allocated bytes track downloaded bytes, not full torrent size).
    - **Memory stability:** bounded **private memory** (Private Working Set / Commit on Windows, `AnonRSS` on Linux — not total RSS, since mapped file pages count toward RSS under `mmap`) during a 4+ GB transfer (no runaway growth; target `< 300 MB` steady state).
    - **Fast-resume:** restart resumes a partially downloaded multi-GB torrent in `< 2 s` with `0` verified bytes re-downloaded.
  - **Named fallback disk modes:** If `pread` fails any threshold or hits disk/corruption issues on Windows, fall back to `mmap_disk_io_constructor` or `posix_disk_io_constructor` (which also builds and runs on Windows) and re-verify against the exact same pass/fail gates before starting P2-M1.
  - **Completion vs disk flush (`cache_flushed_alert`):** Under `pread_disk_io`, `status.is_finished` and `torrent_finished_alert` fire before the final pieces finish flushing out of the write-back cache. `libtorrent` automatically posts `cache_flushed_alert` (under `alert_category::storage`, already enabled) once the flush and file release finish. Expose `cache_flushed_alert` in the `cxx` bridge and only mark a torrent `Completed` or allow opening its files after `cache_flushed_alert` arrives.
  - **Windows private-memory check:** P2-M0 confirmed Windows `PrivateUsage` stays flat at `24–26 MiB` from 25% to 100% of a `5 GiB` transfer (baseline `7.23 MiB`, peak `27.92 MiB`, dropping to `10.64 MiB` after sessions close), so memory does not grow with torrent size. An earlier 5 GiB run that transferred almost twice as fast (`25.16 s` vs `45.23 s`) peaked at `105.70 MiB`; its exact cause is not proven, though it remained far under the `300 MiB` limit. Keep the 25/50/75/100% memory curve in `m0_benchmark`.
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
   - **Configure `settings_pack` BEFORE creating `lt::session`:** Pass UPnP, NAT-PMP, DHT, LSD, listen port, encryption mode, `stop_tracker_timeout = 2` (matching our 2-second tracker stop budget instead of libtorrent's 5-second default), and `alert_queue_size` (raised to `50_000`, well above the 2,000 default so save/delete alerts are never dropped) into `lt::session(params)` before startup so disabled services never fire packets briefly.
   - **PEX is per-torrent (not in `settings_pack`):** Control PEX via `torrent_flags::disable_pex` when adding torrents and when updating existing non-private torrents after a settings change.
   - **Private torrents (BEP-27 invariant):** Private torrents (`private=1`) must **never** use DHT, PEX, or LSD. Keep `libtorrent`'s BEP-27 enforcement intact, never clear `disable_pex` on private torrents, and verify this with an explicit real-`libtorrent` test in P2-M1.
   - **Dedicated background alert & command loop:** Never block the GPUI thread. `.torrent` file parsing, magnet preview polling, and per-selected-torrent peers/trackers/files snapshots are refreshed off the UI thread and served from cached snapshots.

3. **Persistence & state ownership (`<data_dir>/torrents/torrents.sqlite`):**
   - Separate database inside `<data_dir>/torrents/` (owner-only permissions on Unix) using `PRAGMA journal_mode = WAL;`, `PRAGMA foreign_keys = ON;`, SQLite's default **`PRAGMA synchronous = FULL`** (never `NORMAL`, so a power cut cannot roll back SQLite behind files on disk), and explicit `PRAGMA user_version` from day 1. If `torrents.sqlite` fails to open, show a sticky in-app error banner and keep HTTP downloads working normally.
   - **Torrent settings storage:** Store torrent settings in `torrents.sqlite` (`settings` table, key `'torrent_settings'`), loaded **per-field** with the same raw-value backup-on-corrupt + sticky reset warning pattern as `Store::load_settings` (never as one nested field inside `AppSettings`).
   - **Numeric `TorrentId(i64)` primary key** (not infohash, because hybrid torrents have both v1 SHA-1 and v2 SHA-256 hashes); store optional `infohash_v1` and `infohash_v2` columns for duplicate detection across both hashes.
   - **Three tables per torrent (single source of truth without BLOB write amplification):**
     - `torrents` row: `id`, `infohash_v1`, `infohash_v2`, `display_name`, `magnet_uri`, `save_dir`, `stop_reason` (`'none'` | `'user'` | `'seeding_limit'`), `ignore_seeding_limits` (`0`/`1`), `max_ratio`, `max_seed_minutes`, `sanitized_paths_json`, `created_files_mask`, `deleting` (`0`/`1`), `added_at_ms`.
     - Separate **`torrent_resume_data`** table (`torrent_id INTEGER PRIMARY KEY REFERENCES torrents(id) ON DELETE CASCADE, resume_data BLOB NOT NULL`): holds `libtorrent`'s fast-resume blob separately so small updates on `torrents` (like changing `stop_reason`, `save_dir`, or limits) never rewrite a 100+ MB v2/hybrid `resume_data` blob (atomic SQLite updates — no half-written `.fastresume` files).
     - Separate **`torrent_metadata`** table (`torrent_id INTEGER PRIMARY KEY REFERENCES torrents(id) ON DELETE CASCADE, torrent_data BLOB NOT NULL`): holds the immutable `.torrent` bytes, written once when the torrent is added (or when metadata arrives) in **one SQLite transaction** together with the `torrents` row, and deleted together via `ON DELETE CASCADE`. Keeping large multi-MB `.torrent` metadata out of `torrents` prevents every periodic `resume_data` update from rewriting multi-MB SQLite overflow pages.
     - **Omit `save_info_dict`** when calling `libtorrent::save_resume_data()` so v1 `resume_data` stays small instead of re-embedding the whole `.torrent` info dict on every save. *(Note: for BitTorrent v2 and hybrid torrents, `resume_data` still includes Merkle hash trees — roughly ~2 MiB per GiB of content — so periodic saves are throttled by payload size below.)*
     - **Corrupt or oversized `resume_data`:** If `resume_data` cannot be parsed or is too large to store (SQLite's default BLOB limit is 1 GB), **never drop the torrent from the list** — keep the row in `torrents.sqlite` and offer **Force Recheck** to rebuild piece state from disk.
     - **No separate `paused` boolean column:** `stop_reason != 'none'` is the sole source of truth for whether a torrent is stopped, preventing two columns from ever disagreeing.
     - **No separate `active_ms` column:** read active, finished, and seeding durations directly from `libtorrent` status/resume data.
     - On load, **our columns win** and overwrite `libtorrent`'s resume `save_path` and paused flags.
     - On load, any unfinished `"Add now"` row (**no `torrent_metadata` row**, `magnet_uri IS NOT NULL`, `deleting = 0`, `stop_reason == 'none'`) restarts its isolated-temp-folder `upload_mode` metadata fetch.
   - **When to save resume data (without waking idle torrents or thrashing v2 Merkle trees):**
     - **Never call blocking `need_save_resume_data()` without flags** on a timer: it blocks on the network thread and returns `true` for every unpaused torrent because `if_counters_changed` ticks active time continuously.
     - On every important state change (add, pause, resume, finish, ratio stop, file selection/priority change, change folder/move, speed cap change).
     - On a **5-minute periodic timer** (skipping `Missing files` rows):
       - For **v1-only torrents**, call async `save_resume_data(if_download_progress | if_config_changed | if_state_changed | if_metadata_changed)` (omitting `if_counters_changed` and `save_info_dict`); treat `resume_data_not_modified` failures as normal no-ops so idle seeding torrents write zero bytes.
       - For **v2 and hybrid torrents**, wait until newly downloaded bytes since the last save are at least **`20 × last_saved_resume_data_size`** (or **60 minutes**, whichever comes first) before saving, keeping periodic resume write amplification to **about 10% (log + database), more on slow downloads because of the 60 min limit**.
     - Save counters (ratio, seed/active time via `if_counters_changed`) every **60 minutes**, and always save unconditionally on **pause, stop, and quit**.

4. **Missing files (`fastresume_rejected_alert` + `stop_when_ready`), Force Recheck & Move:**
   - Load saved torrents with `torrent_flags::stop_when_ready` so a torrent on an unplugged drive pauses inside `libtorrent` immediately instead of re-downloading from 0%.
   - Detect missing files from **`fastresume_rejected_alert`** (missing file / path error) and post-load file existence checks for torrents with saved progress:
     - Transition to **`Missing files`** and **refuse to overwrite its saved `resume_data` blob** (so neither the 5-minute timer nor shutdown can clobber real progress with `libtorrent`'s post-check 0%).
     - Healthy torrents (`stop_reason == 'none'`) are automatically resumed (with `auto_managed` set) once `stop_when_ready` completes.
   - **Force Recheck rules (paused and missing-files safety):**
     - **Refuse Force Recheck** if the torrent has saved progress and either `save_dir` does not exist or **none** of its expected files exist on disk (show a clear error telling the user to reconnect the drive or change the save folder first — otherwise `libtorrent` counts 0%, clears `Missing files`, and overwrites saved progress).
     - **Paused torrent recheck:** Because `libtorrent` will not run a recheck on a manually paused (`!auto_managed`) torrent, call **`force_recheck()` first**, then set **`stop_when_ready` + `auto_managed`** so the check runs and stops cleanly when ready (leaving the torrent stopped under its existing `stop_reason` without clearing `stop_when_ready` early).
   - **Recovery actions on a `Missing files` row:**
     - **Resume:** verifies whether the expected files/volume have returned at `save_dir`; if still missing, stays `Missing files` and shows an error banner without wiping progress; if back, re-adds/resumes using the preserved `resume_data`.
     - **Force Recheck:** subject to the missing-files refusal check above; re-hashes files present in `save_dir`, updates progress from disk, and re-enables normal resume saves once checking completes.
     - **Change save folder / Move:**
       - On a `Missing files` row: lets the user pick a new folder (e.g., after moving files or a drive-letter change), updates `save_dir` in SQLite, **marks any files already present in the new folder as pre-existing** (clearing their bits in `created_files_mask` so deleting the torrent later keeps them), and rechecks/resumes there.
       - On a healthy torrent: calls `libtorrent::move_storage(new_dir, move_flags_t::fail_if_exist)` (**never** the default `always_replace_files`), updates `save_dir` in SQLite only once `storage_moved_alert` succeeds, and surfaces any `storage_moved_failed_alert` error in the UI without overwriting destination files.

5. **Magnet metadata preview & adding before metadata arrives:**
   - Check `infohash_v1` / `infohash_v2` against existing non-deleting (`deleting = 0`) torrents first; refuse duplicates before starting a preview so canceling a preview can never remove a real torrent.
   - Add a temporary preview torrent with **`torrent_flags::upload_mode`**, **`auto_managed` cleared**, and **`paused` cleared**, pointed at an isolated temporary directory (never session-wide `disabled_storage`, which discards all data for real downloads; clearing `auto_managed` prevents `libtorrent` from exiting `upload_mode` after 10 minutes).
   - **Check duplicates again when `metadata_received_alert` arrives:** Two magnets (one with a v1 hash, one with a v2 hash) can turn out to be the same hybrid torrent once the info dict arrives. Re-check both `infohash_v1` and `infohash_v2` against all non-deleting rows before accepting the torrent (in both preview and `"Add now"` flows).
   - Once `metadata_received_alert` arrives in the Add dialog, extract the `.torrent` metadata + sanitized file list, **preserve the original magnet URI's trackers** (`&tr=`, since `write_torrent_file_buf()` from `torrent_info` alone does not include magnet trackers), remove the temporary torrent and clean up its temp folder, then add the real torrent fresh with the user's chosen folder, file selections, and trackers.
   - **Adding a magnet before metadata arrives ("Add now"):** Allowed in the Add dialog. The row is saved in `torrents.sqlite` with `magnet_uri`, `display_name`, and `save_dir`, and fetches metadata using the same temporary `upload_mode` (`!auto_managed`, `!paused`) handle in an isolated temp folder so `libtorrent` never touches `save_dir` with unsanitized names (and restarts fetching after an app restart if still unfinished). Once `metadata_received_alert` arrives, remove the temporary handle, re-check duplicates across both hashes, run the single sanitized path list, pre-existing file check (pausing as `user` with a warning banner if any files already exist), shared `SpaceReservations` check, and `created_files_mask` capture, then add the real torrent fresh with `renamed_files` and the original magnet's trackers into `save_dir`.

6. **Single sanitized path list, duplicate resolution & crash-safe delete:**
   - **One path list for everything (with case-insensitive & file/folder clash resolution):** Sanitize `.torrent` relative file paths once in Rust (rejecting/cleaning `..`, absolute paths, drive prefixes, control characters, Windows reserved names `CON`/`NUL`/trailing dots/spaces, and oversized path components). Because passing `renamed_files` replaces `libtorrent`'s own `resolve_duplicate_filenames`, deterministically resolve **case-insensitive duplicate filenames** (`name.ext` -> `name (1).ext`) **and file-vs-folder path clashes** (e.g. file `foo` vs `foo/bar.txt`) in Rust before using that **exact same path list** for:
     1. Pre-add file existence checks (warning/asking the user before adding, without blocking seeding of existing files).
     2. Passing every renamed path to `libtorrent` via `add_torrent_params::renamed_files` (so Rust and `libtorrent` never disagree on on-disk filenames).
     3. Recording `created_files_mask` (which files did **not** exist before adding) and storing `sanitized_paths_json` in `torrents.sqlite`.
     4. Deleting files on remove.
   - **Re-adding while an old row has `deleting = 1`:** Duplicate checks ignore `deleting = 1` rows. Whenever a torrent is added (or transitions from `"Add now"` metadata), strip any overlapping paths from all existing `deleting = 1` rows in `torrents.sqlite` (and delete any `deleting = 1` row that has no remaining unshared files) so a pending or startup-retried delete can never touch newly added files.
   - Do **not** use `libtorrent`'s `delete_files` flag (which deletes pre-existing files too). Instead, on Remove with **"Also delete downloaded files"**:
     1. Persist `deleting = 1` in `torrents.sqlite` first.
     2. Remove the torrent from `libtorrent` with `delete_partfile` (so `libtorrent` closes all handles and removes its `.parts` file).
     3. Wait **only** for `torrent_deleted_alert` or `torrent_delete_failed_alert` — **never** start deleting on `torrent_removed_alert` (files may still be open). If `torrent_delete_failed_alert` has an empty error code (meaning no storage existed yet), treat storage cleanup as complete and continue; if it has a real error, keep `deleting = 1` in SQLite, surface the error in the banner, and retry on next startup.
     4. Before deleting each file marked in `created_files_mask` (both live and during startup `deleting = 1` recovery), **skip any path currently claimed by another non-deleting torrent (`deleting = 0`) or by any HTTP download in `Store`**. Delete only unshared created files (plus empty subdirectories created by the torrent inside `save_dir`, never `save_dir` itself or sibling files).
     5. **Startup `deleting = 1` recovery** must also check for and remove any leftover hidden partfile in `save_dir` (since `libtorrent` no longer owns the torrent after a crash/restart), using `libtorrent`'s `info_hash.get_best()` naming (`"." + hex(best) + ".parts"`, where `best` is the v2 hash truncated to 20 bytes for v2 and hybrid torrents, and v1 only otherwise).
     6. If any file cannot be deleted (e.g., locked on Windows): keep `deleting = 1` in `torrents.sqlite`, surface the locked filename in the error banner (keeping a Retry Delete action / errored delete state), and automatically retry deleting remaining `deleting = 1` rows on the next startup.
     7. Once our unshared created files are gone, delete the SQLite row. If any files were kept because they pre-existed or are shared with another download/torrent, tell the user clearly in the status banner (e.g. `"Removed torrent; kept N pre-existing or shared file(s)"`).

7. **User Pause, Pause All / Resume All & seeding auto-stop:**
   - **User pause must clear `auto_managed`** alongside `pause()` (otherwise `libtorrent` restarts the torrent automatically); resuming sets `auto_managed` back on and calls `resume()`.
   - Persist `stop_reason` (`'none'` | `'user'` | `'seeding_limit'`) so `Pause all` only pauses active torrents (setting `'user'`) and `Resume all` only resumes `'user'`-stopped torrents — never restarting torrents stopped at their seeding limit (even across restarts).
   - Enforce seeding ratio (`1.0` default, using `all_time_upload / max(all_time_download, total_done)`) and seeding time limits in `TorrentManager` (since `libtorrent`'s ratio setting does not stop torrents by itself), unless `ignore_seeding_limits == 1`.

8. **Clean shutdown, Windows logoff & reopen-while-closing:**
   - **Save while the window is still live (Windows tray-safe shutdown):** On Windows, `ShutdownBlockReasonCreate` requires a **live top-level window** and **must be called inside `WM_QUERYENDSESSION`** — otherwise an app hidden in the tray is killed after 5 seconds. With it registered, Windows grants roughly **30 seconds in total**. Because `main.rs` currently cleans up only *after* `gpui_kit::application().run()` returns, perform shutdown saves **before the live window closes**, saving resume data **first** and then sending tracker `stopped` announces, and explicitly **test shutdown while hidden in the tray** in **P2-M0**.
   - **Shutdown sequence:** Call **`session.pause()`** (NOT per-torrent `pause()`, so active torrents are not recorded as user-paused!), request `save_resume_data` for **torrents with `if_download_progress` changes first**, then the remaining modified torrents while time is left (always skipping `Missing files` rows!), save resume data **first** and then allow up to **2 seconds** for tracker `stopped` announces, flush SQLite, then drop `store`, `runtime`, IPC, and `_instance_lock` before launching the auto-updater or re-spawning the app:
     - **Normal user quit:** wait for resume saves with a **30-second inactivity timeout** (resetting whenever another torrent finishes saving), then up to **2 seconds** for tracker `stopped` announces.
     - **Windows OS shutdown (`WM_QUERYENDSESSION`):** enforce **one fixed total deadline (~20 seconds)** covering resume saves first and any remaining time (up to 2 s) for trackers, so the app always finishes cleanly inside Windows's ~30-second limit.
   - **Reopening while shutting down (keep IPC open during shutdown):** Instead of dropping IPC early and making a second instance spin on `SingleInstanceLock` (which races Inno Setup's `/FORCECLOSEAPPLICATIONS` and can time out on slow disks), keep the local IPC listener open in shutting-down mode while saving:
     - `IpcRequest::ShowWindow` records `reopen_on_exit = true` and returns `Accepted` so the second launch exits cleanly right away.
     - Other requests (`CaptureDownload`, `GrabLinks`) return `IpcResponse::Error { message: "ndownloader is shutting down" }`.
     - Once saving finishes: if an update is installing (`should_install`), call `updater.reopen_after_install()` (passes `/update=restart` to Inno Setup); otherwise, if `reopen_on_exit` is true, spawn a fresh `std::env::current_exe()` at the very end of `main()` after releasing SQLite, Tokio, IPC, and `_instance_lock`.

9. **Regression safety & `AGENTS.md` updates:**
   - All existing workspace tests must keep passing untouched.
   - Before beta release, update `AGENTS.md` to mark the `.ndpart` sparse-file and HTTP connection-limiter invariants as **HTTP engine only**, add `crates/ndownloader-torrent` to the crate boundaries, and record the torrent invariants (BEP-27 private torrents, single sanitized path list with case-insensitive/clash resolution, `created_files_mask` + cross-owner safe delete, `move_flags_t::fail_if_exist`).

---

## 4. Phased Milestones

### Pre-Phase 2 (completed on `main` ahead of `v0.6.1`)
- `store.rs` + `app.rs`: Per-field settings loading, unknown-key preservation, lossless SQL backup-and-reset recovery for unreadable JSON / BLOB / invalid UTF-8 values with a sticky dismissible GUI warning banner (kept separate from transient toasts), and single source of defaults on `AppSettings`.
- `plan.rs` + `transfer.rs`: `1 MiB` max adaptive chunk size + `1 MiB` per-worker/single-stream RAM write buffer + `15 s` / `128 MiB` byte-counted `ChunkFlusher` (with live unsaved pieces shown immediately in `progress_snapshot()` and SQLite kept at `PRAGMA synchronous = FULL`).
- `manager_tests.rs` + `transfer_tests.rs`: Deterministic `hang_after` fix for the flaky Linux cancel-retry race test, 3 MiB connection-cut test, multi-buffer single-stream test, and widened CI margins on `stall_watchdog_ignores_limiter_wait_time`.
- `update.rs`: Fixed `is_newer()` so pre-release installs (e.g. `0.7.0-beta.1`) automatically upgrade to `0.7.0` and newer full releases while stable installs still skip pre-releases.

### P2-M0 — Pinned Static `libtorrent` 2.1.3+ Spike, CI, Windows Disk/RAM & Shutdown Proof
- Build pinned static `libtorrent-rasterbar` (2.1.3+) + OpenSSL + header-only Boost via CMake/Ninja across Linux, macOS, and Windows with `actions/cache` (no `apt`/`brew` dynamic libs, no `vcpkg` `x-gha`).
- Check runtime dynamic linkage (`ldd` / `otool -L` / `dumpbin /dependents`) across all three OSes and confirm `ndownloader-host` stays pure Rust and tiny (clean-machine startup verification moves to P2-M4 once the Windows VC++ runtime DLLs are bundled).
- Scaffold `crates/ndownloader-torrent` with minimal `cxx` bridge (`session`, `storage_mode_sparse`, `set_peer_class_filter`, `alert_queue_size`, `upload_mode` + `!auto_managed` + `!paused` preview, `disable_pex`, `stop_when_ready`, `fastresume_rejected_alert`, `save_resume_data` without `save_info_dict`, `move_storage(fail_if_exist)`, `remove_torrent` + `torrent_deleted_alert`/`torrent_delete_failed_alert`, `session.pause()`).
- **Risk-first Windows validation (moved up from M4):**
  - Loopback peer transfer test (`127.0.0.1`, no internet) on Linux, macOS, and Windows CI.
  - Prove the Windows shutdown hook (`ShutdownBlockReasonCreate` inside `WM_QUERYENDSESSION`, saving resume data first then trackers **before the live window closes**, tested **while hidden in the tray**) alongside GPUI.
  - Benchmark `2.1.3` default **`pread`** disk I/O with `storage_mode_sparse` on Windows (real multi-GB transfer) against explicit pass/fail thresholds: `<= 1.25×` disk writes measured via **OS physical/logical disk counters** + NTFS sparse verified, `< 300 MB` steady **private memory**, `< 2 s` fast-resume with `0` bytes re-downloaded — falling back to `mmap_disk_io_constructor` or `posix_disk_io_constructor` if `pread` fails.
  - Measure one **large hybrid (v1+v2) torrent** in P2-M0: record `resume_data` blob size, save latency, and load/resume latency so Merkle-tree overhead is measured upfront.

### P2-M1 — Core `ndownloader-torrent` Manager & Reliability Suite
- Refactor `SpaceReservations` in `ndownloader-core::file` to tagged keys (`Http` | `Torrent`) + multi-file path tracking.
- Implement `TorrentManager` (lazy session start including magnet preview, background alert/command loop, cached snapshots + off-UI `.torrent`/peers/trackers loading, shared `SpaceReservations`, per-torrent `disable_pex`, `storage_mode_sparse`).
- Implement `torrents.sqlite` (`PRAGMA journal_mode = WAL`, `PRAGMA foreign_keys = ON`, default `PRAGMA synchronous = FULL`, `PRAGMA user_version`, per-field `torrent_settings` with raw-value backup-on-corrupt, numeric `TorrentId`, v1+v2 infohashes, `display_name`, `magnet_uri`, `stop_reason` alone, `ignore_seeding_limits`, `sanitized_paths_json`, `created_files_mask`, `deleting` mark, separate `torrent_metadata` and `torrent_resume_data` tables with `ON DELETE CASCADE`, async 5-minute `save_resume_data(if_download_progress | if_config_changed | if_state_changed | if_metadata_changed)` timer + `20×` size / 60-minute throttle for v2/hybrid + 60-minute counter saves, corrupt/oversized `resume_data` kept with Force Recheck fallback, corrupted-DB fallback that keeps HTTP working).
- Implement:
  - Single sanitized path list (`renamed_files`) with case-insensitive duplicate and file/folder clash resolution.
  - `Missing files` detection (`fastresume_rejected_alert`, never overwriting saved progress), Resume / Force Recheck (refusing when `save_dir` or all expected files are missing; on paused rows calling `force_recheck()` first then setting `stop_when_ready` + `auto_managed`), and Change save folder / Move (`fail_if_exist` for healthy rows; marking existing files pre-existing on `Missing files` folder change).
  - Lifetime ratio (`all_time_upload / max(all_time_download, total_done)`) seeding auto-stop (`1.0` default) + keep-seeding override (`ignore_seeding_limits`).
  - `"Add now"` magnet persistence (detected by missing `torrent_metadata` row) + restart recovery + post-metadata hybrid duplicate check & file/space checks.
  - Safe delete (`torrent_deleted_alert` / `torrent_delete_failed_alert` only, cross-torrent & HTTP path skip check, re-add stripping from `deleting = 1` rows, startup `.<get_best()>.parts` cleanup, locked-file retention + retry, kept-file user notice).
  - Clean shutdown (`session.pause()`, save `if_download_progress` torrents first then remaining modified torrents while time is left, then trackers; 30 s inactivity timer + 2 s trackers on normal quit, fixed ~20 s total budget on Windows OS shutdown, saving while the live window is open).
- **Verify (real `libtorrent` tests):**
  - Single-file & multi-file loopback transfers (byte-exact), selective skip, file priorities.
  - Private torrent (BEP-27) never uses DHT, PEX, or LSD (even when global PEX is enabled).
  - Pause (`!auto_managed`) -> restart -> resume without losing verified pieces or auto-restarting; Force Recheck on a paused torrent runs and returns to paused.
  - Unplugged/missing file -> `Missing files` without overwriting saved progress -> Force Recheck refused while missing, Resume (missing vs restored), and Change save folder (marks existing destination files pre-existing so delete keeps them).
  - `move_storage(fail_if_exist)` refuses to overwrite an existing file at destination and reports error.
  - Lifetime ratio (`all_time_upload` / `all_time_download` survives pause/restart), seeding pre-existing files does not stop at 0 downloaded, ratio `1.0` auto-stop, manual resume keeps seeding (`ignore_seeding_limits`), and `Pause all` / `Resume all` across restart.
  - Single sanitized path list (`renamed_files`), path traversal rejection, case-insensitive duplicates and file/folder clash resolution.
  - Pre-existing file preservation + kept-file notice, cross-torrent & HTTP shared-path preservation on delete/startup retry, re-adding while `deleting = 1`, startup `.parts` cleanup, and locked-file delete error + retry.
  - `"Add now"` magnet: survives restart before metadata arrives, catches hybrid v1/v2 duplicate after metadata arrives, and pauses with warning if destination files already exist.
  - Quit edge cases: **quit right after adding**, **quit during a magnet preview**, **quit during a delete**, and **quit with active torrents preserves `stop_reason == 'none'`**.
  - Multi-threaded concurrent add/pause/resume/remove/snapshot stress test with external timeout.

### P2-M2 — Sidebar Two-Tab Shell, Torrents List & Add Dialog (`ndownloader-gui`)
- Add `Downloads | Torrents` two-tab switcher at the top of the sidebar in `app.rs` (preserving all existing Downloads tab IDs and tests).
- Keep all blocking `TorrentManager` calls off the GPUI UI thread (dispatch commands asynchronously and render from cached snapshots).
- Add `torrents_view.rs`: status filters (`All`, `Downloading`, `Seeding`, `Completed`, `Paused`, `Checking`, `Missing files`, `Errored`) with counts, roomy + compact rows, steady 5s Down/Up speeds & 30s ETA, search, toolbar actions (including Change save folder / Move), and paste `magnet:?` shortcut.
- Add Torrent modal (`dialogs.rs`): magnet or `.torrent` picker (parsed off-UI), save folder (`~` expansion), pre-existing files confirmation, start paused toggle, **"Add now"** before metadata arrives, and live file checkboxes (`upload_mode` + `!auto_managed` + `!paused` temp preview for magnets, duplicate rejection before and after metadata).
- Add Remove Torrent modal ("Also delete downloaded files" unchecked by default, surfacing kept pre-existing/shared files or locked-file errors in the banner) and Torrent Speed Limit modal (Down + Up caps; rename existing HTTP cap clearly).
- **Verify:** Headless `gpui-kit` tests using the thin UI test fake + all existing Downloads GUI tests untouched.

### P2-M3 — qBittorrent Details Inspector, Torrent Settings & Tray/Shutdown Wiring
- Reduce idle torrent polling overhead (e.g., `post_torrent_updates()` / `state_update_alert` or slower polling for idle/paused torrents so 200+ paused torrents stay near 0% CPU).
- Add `torrent_inspector.rs`: collapsible right-hand panel with 4 tabs (**General** + piece grid, **Files** with checkboxes & priorities, **Trackers** with add/remove, **Peers**).
- Add **Torrents** card to `settings_view.rs` backed by `torrents.sqlite` per-field settings (default folder, listen port, UPnP/NAT-PMP, DHT/PEX/LSD, encryption mode, Down/Up caps, max active downloads/seeds, default ratio `1.0` & max seeding time).
- Wire `TorrentManager` into `main.rs` (lazy start, save before live window closes + Windows shutdown hook with a reversible OS-shutdown pause/save path so a cancelled Windows shutdown can recover cleanly alongside HTTP downloads, sharing one ~20 s total deadline across HTTP and torrent saves; keep IPC open in shutting-down mode so `ShowWindow` triggers clean reopen or `/update=restart` without racing `/FORCECLOSEAPPLICATIONS`) and `tray.rs` (`Pause All` / `Resume All` across both tabs).
- **Verify:** Headless GPUI tests for all 4 inspector tabs, file toggles/priorities, settings persistence (including `v0.6.1` settings upgrade test), IPC reopen-while-closing test, and real-`libtorrent` shutdown integration test.

### P2-M4 — Packaging, Docs & `v0.7.0-beta.1` Release
- Update `AGENTS.md` (mark `.ndpart` and HTTP connection-limiter invariants as HTTP-only, add `crates/ndownloader-torrent` crate boundary and torrent invariants).
- Update `.github/workflows/release.yml` and `packaging/windows/ndownloader.iss` (bundle `THIRD_PARTY_LICENSES.txt` for `libtorrent`, OpenSSL, and Boost; bundle VC++ runtime DLLs if using dynamic CRT; verify `ndownloader-host` remains pure Rust and tiny, and verify clean-machine startup).
- Document the pinned-dependency security-update checklist for `libtorrent` and OpenSSL.
- Cut **`v0.7.0-beta.1`** first (stable `v0.6.1` installs skip pre-releases while `0.7.0-beta.1` installs will upgrade cleanly to `0.7.0` thanks to the `is_newer()` fix) and verify real-world multi-GB Windows downloads, physical disk writes, private memory, seeding ratio stop, a real Windows sign-out while hidden in the tray, clean-machine startup without VC++ Redistributable, and self-update before promoting to `v0.7.0`.
