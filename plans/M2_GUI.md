# M2 Plan: IDM-Style GPUI Desktop App

Handoff-ready checklist for Milestone 2. Every slice ends with targeted tests
passing and a commit pushed to `main` via `gh`.

Consult `AGENTS.md` for all invariants and coding rules before editing.

## Progress Checklist

- [x] **Slice 1 — Core hooks for M2:** Expose chunk map (`chunk_count`, `completed_chunks`) in `DownloadProgress`, add `AppSettings` + SQLite `settings` table, and OS default paths (`default_data_dir`, `default_download_dir`).
- [x] **Slice 2 — Live Queue & Dense Table (`ndownloader-gui`):** Wire real `Manager` + background Tokio runtime + 100ms polling, sidebar with live counts & category filters, search filter, toolbar actions (`Pause`/`Resume`/`Cancel`/`Retry`/`Remove`), EWMA speed smoothing, and virtualized download rows (`format.rs`, `app.rs`, `main.rs`) + headless GPUI tests.
- [ ] **Slice 3 — Add-URL Modal, Speed Cap & Segment Inspector:** Add-URL dialog (single/batch URLs, custom filename, folder, category, start vs paused), global speed-limit dialog, remove-with-files dialog (`dialogs.rs`), and collapsible bottom inspector (`inspector.rs`) showing the IDM-style chunk map, per-worker share bars, URLs, output path, and error details + headless GPUI tests.
- [ ] **Slice 4 — Settings Modal, Tray & Single-Instance Lifecycle:** Settings dialog persisted to SQLite, cross-platform System Tray (`tray-icon` with `ksni` on Linux / Win32 on Windows, graceful fallback if unavailable), close-to-tray + clean shutdown drain, and single-instance lock via `File::try_lock` (`tray.rs`).

## Module Map (`crates/ndownloader-gui/src/`)

| File | Responsibility |
| --- | --- |
| `main.rs` | Entrypoint, single-instance lock, Tokio runtime + `Manager` init, tray bridge, clean shutdown drain |
| `format.rs` | `NaN`-safe `clamp_fraction`, byte/rate/ETA/duration formatting, EWMA `RateTracker` with counter-reset handling |
| `app.rs` | `AppShell` view: sidebar, toolbar, search, virtualized download list, row selection, keyboard shortcuts, 100ms polling |
| `inspector.rs` | Collapsible bottom panel: IDM-style chunk/segment map, busiest-worker share bars, target/path/error info |
| `dialogs.rs` | Add-URL dialog, global speed-cap dialog, remove confirmation dialog, and Settings dialog |
| `tray.rs` | Cross-platform System Tray menu (`Show`, `Pause All`, `Resume All`, `Quit`) and close-to-tray coordinator |

## UI Invariants (from `AGENTS.md`)

- Guard every fraction against `NaN` and `<= 0` totals (single-stream `total == None`, 0-byte files, idle workers `0/0`).
- Never convey state by colour alone: states are spelled out, selected rows have an explicit marker, errors carry text.
- Worker bars in the inspector are **shares** scaled to the busiest worker and explicitly labelled as such — never progress percentages.
- All `Manager` controls (`add`, `pause`, `resume`, `retry`, `cancel`, `remove`, `snapshot`) are synchronous and non-blocking on the GPUI thread; Tokio runs on a background multi-thread runtime.

## Targeted Verification Commands

```sh
cargo test -p ndownloader-core
cargo test -p ndownloader-gui
cargo fmt --all --check
```
