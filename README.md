# ndownloader

A modern, cross-platform (Linux + Windows) desktop download manager written in
Rust and [GPUI](https://gpui-kit.com) (`gpui-kit`), combining IDM's fast,
uncluttered UX with JDownloader-style LinkGrabber and browser integration.

> **Status:** **Open Beta (M0–M4) complete** — parallel Rust engine, SQLite
> persistence, IDM-style GPUI desktop app, LinkGrabber with clipboard watch,
> local IPC + Native Messaging host, and shared Chromium/Firefox MV3 extension.
> See [PLAN.md](PLAN.md) for the roadmap and [AGENTS.md](AGENTS.md) for
> architecture rules and engine invariants.
>
> Looking for the previous Go CLI/TUI release? It is archived on the
> [`legacy-go`](../../tree/legacy-go) branch and [`v0.2-go`](../../releases/tag/v0.2-go)
> tag.

## Workspace Layout

```text
crates/
├── ndownloader-core/   # UI-agnostic async download engine, SQLite state, LinkGrabber
├── ndownloader-ipc/    # Shared IPC protocol, local transport & manifest installer
├── ndownloader-gui/    # GPUI desktop application (gpui-kit)
└── ndownloader-host/   # Browser Native Messaging bridge binary
extensions/
└── browser/            # Shared MV3 browser extension (Chromium & Firefox)
```

## Development

Requires a recent stable Rust toolchain (edition 2024).

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --all --check
cargo run -p ndownloader-gui
```

## License

Apache License 2.0 — see [LICENSE](LICENSE).
