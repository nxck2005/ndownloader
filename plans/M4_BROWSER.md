# M4 Plan: Browser Integration

Handoff-ready checklist for Milestone 4. Each slice ends with targeted tests
passing and a commit pushed to `main` via `gh`.

## Progress Checklist

- [x] **Slice 1 — Local IPC Transport, Manifest Installer & Native Host (`ndownloader-ipc`, `ndownloader-host`):** Length-prefixed local Unix socket / Windows Named Pipe client transport, Native Messaging host manifest generator & installer for Firefox and Chromium-family browsers, and `ndownloader-host` forwarding + detached GUI launch with round-trip tests.
- [x] **Slice 2 — GUI IPC Server, Single-Instance Handoff & Capture Dialog (`ndownloader-gui`):** Background async IPC listener (`UnixListener` / Windows Named Pipe), single-instance `ShowWindow` handoff on second launch, pre-filled Add-URL modal carrying browser cookies/`Referer`/`User-Agent`, silent `GrabLinks` routing into LinkGrabber, Settings browser-integration installer button, and headless GPUI tests.
- [x] **Slice 3 — Shared MV3 Browser Extension & Beta Verification (`extensions/browser/`):** Chromium + Firefox MV3 manifests, download interception + context menus in `background.js`, status/toggle popup UI, load instructions, and full workspace verification.

## Architecture Notes

- Local IPC uses the exact same 4-byte little-endian length-prefixed JSON framing as browser Native Messaging (`ndownloader-ipc`), keeping `ndownloader-host` tiny with minimal dependencies.
- Linux socket path: `<data_dir>/ndownloader.sock` (`$XDG_DATA_HOME/ndownloader` or `$HOME/.local/share/ndownloader`). Windows endpoint: `\\.\pipe\ndownloader-ipc`. Tests can override via `NDOWNLOADER_IPC_PATH`.
- Native host name: `com.ndownloader.host`. Firefox extension ID: `ndownloader@nxck2005.github.io`.
- When `ndownloader-host` spawns `ndownloader-gui`, stdio is redirected to `Stdio::null()` so the child GUI never inherits the browser's Native Messaging stdout pipe.
- Browser `CaptureDownload` activates the GUI window and pops the Add-URL modal pre-filled with filename and auth/referer/UA metadata; `GrabLinks` adds links to LinkGrabber silently without stealing focus.
