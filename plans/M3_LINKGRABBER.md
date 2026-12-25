# M3 Plan: LinkGrabber

Handoff-ready checklist for Milestone 3. Each slice ends with targeted tests
passing and a commit pushed to `main` via `gh`.

## Progress Checklist

- [x] **Slice 1 — Core LinkGrabber (`ndownloader-core`):** `grabber.rs` (URL extractor, concurrent batch probing via shared `Client` + `Limiter`, queue/disk duplicate checks, package grouping, rename/dir/selection edits, `start_selected`), `AppSettings.clipboard_monitor` (opt-in, default `false`), and integration tests.
- [x] **Slice 2 — LinkGrabber UI & Clipboard Monitor (`ndownloader-gui`):** `grabber_view.rs` (collapsible packages, bulk edit modal, extension/category filters, offline/duplicate cleanup, `Start Selected`, live sidebar badge), opt-in clipboard polling via GPUI `read_from_clipboard` without stealing focus, and headless GPUI tests.

## Core Design (`crates/ndownloader-core/src/grabber.rs`)

- `extract_urls(text)` extracts deduplicated `http://`/`https://` URLs from raw text, stripping trailing punctuation cleanly.
- `LinkGrabber` shares `Manager`'s `Client` and `Limiter`, capping concurrent probes (default 4) so probing never floods servers.
- URLs already present in `LinkGrabber` are skipped silently (safe for repeated clipboard polling).
- Each item tracks `GrabStatus` (`Probing`, `Online`, `Offline { message }`) and `DuplicateStatus` (`None`, `InQueue`, `OnDisk`).
- Items auto-group into `GrabPackage`s by host + parent path; users can rename packages, change output folders, toggle items, filter by category/search, and click `Start Selected` to enqueue them into `Manager`.
