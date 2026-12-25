# ndownloader

A modern, cross-platform (Linux + Windows) desktop download manager written in
Rust and [GPUI](https://gpui-kit.com) (`gpui-kit`), combining IDM's fast,
uncluttered UX with JDownloader-style LinkGrabber and browser integration.

> **Status:** **M3 complete** (parallel engine, SQLite state, IDM-style GPUI
> desktop app, and LinkGrabber with batch probing and clipboard watch). Next
> up: **M4** (Browser Integration). See [PLAN.md](PLAN.md) for the Open Beta
> roadmap and [AGENTS.md](AGENTS.md) for architecture rules and engine
> invariants.
>
> Looking for the previous Go CLI/TUI release? It is archived on the
> [`legacy-go`](../../tree/legacy-go) branch and [`v0.2-go`](../../releases/tag/v0.2-go)
> tag.

## Workspace Layout

```text
crates/
├── ndownloader-core/   # UI-agnostic async download engine, SQLite state, LinkGrabber
├── ndownloader-ipc/    # Shared IPC protocol & native-messaging framing
├── ndownloader-gui/    # GPUI desktop application (gpui-kit)
└── ndownloader-host/   # Browser Native Messaging bridge binary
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
