<div align="center">

<img src="docs/images/logo.svg" width="96" height="96" alt="">

# ndownloader

Download manager for Linux, Windows and macOS, written in Rust.

[![CI](https://github.com/nxck2005/ndownloader/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/nxck2005/ndownloader/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/nxck2005/ndownloader?include_prereleases&label=release&color=eb9a23)](https://github.com/nxck2005/ndownloader/releases)
[![License](https://img.shields.io/github/license/nxck2005/ndownloader?color=blue)](LICENSE)
![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20Windows%20%7C%20macOS-555)
[![Rust](https://img.shields.io/badge/Rust-2024%20edition-555?logo=rust)](https://www.rust-lang.org)

[Install](#install) |
[Browser extension](#browser-extension) |
[Building](#building) |
[Contributing](#contributing)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/downloads-dark.png">
  <img src="docs/images/downloads-light.png" alt="Download list with the details of one download open" width="860">
</picture>

</div>

ndownloader is in beta. If something breaks, please
[open an issue](https://github.com/nxck2005/ndownloader/issues).

The old command-line version, written in Go, is on the
[`legacy-go`](https://github.com/nxck2005/ndownloader/tree/legacy-go) branch.

## Features

- Uses several connections per file (8 by default, up to 32), or one if the server
  doesn't support range requests
- Pause and resume, including after a restart or crash if the server allows it
- Unfinished files are named `.ndpart` and renamed once the full size is on disk
- Download queue, with a speed limit for everything or for one download
- Roomy list or compact table, and a details panel with a map of finished pieces and
  the speed of each connection
- LinkGrabber: paste links or watch the clipboard, then check sizes, dead links and
  duplicates before downloading
- Browser extension for Chrome, Brave, Edge, Chromium and Firefox that passes
  cookies, `Referer` and `User-Agent` along with the download
- Light and dark themes, tray icon

<div align="center">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/linkgrabber-dark.png">
  <img src="docs/images/linkgrabber-light.png" alt="LinkGrabber with eight checked links" width="860">
</picture>
</div>

## Install

Binaries are on the [releases page](https://github.com/nxck2005/ndownloader/releases):

| System | File |
| --- | --- |
| Linux (x86_64) | `ndownloader-linux-x86_64.tar.gz` |
| Windows (x86_64) | `ndownloader-windows-x86_64-setup.exe` |
| macOS (Apple Silicon) | `ndownloader-macos-aarch64.tar.gz` |

On Windows, run the installer. It doesn't need an administrator. There is also a `.zip` if
you don't want to install it.

The installed Windows app updates itself. It looks for a new version on GitHub every six
hours, downloads it, and installs it when you quit or click **Restart to update**. You can
turn this off in **Settings**.

On Linux and macOS, unpack the archive and run `ndownloader-gui`. Keep `ndownloader-host`
in the same folder, since the browser extension uses it.

The binaries aren't signed, so Windows and macOS may show a warning. Checksums are in
`SHA256SUMS.txt`.

## Browser extension

The extension comes with the app. In ndownloader, open **Settings** and click **Set up**
next to your browser.

- Firefox: click **Add** when Firefox asks.
- Chrome, Brave, Edge and Chromium: add the extension by hand with the three steps the app
  shows. These browsers only install extensions from their own stores.

The tick appears once the extension has connected.

## Building

Needs a recent stable [Rust toolchain](https://rustup.rs). On Debian or Ubuntu, install
these first:

```sh
sudo apt-get install cmake ninja-build pkg-config libxcb1-dev libxkbcommon-dev \
  libxkbcommon-x11-dev libwayland-dev libfontconfig1-dev libfreetype6-dev \
  libvulkan-dev
```

Then:

```sh
git clone https://github.com/nxck2005/ndownloader.git
cd ndownloader
cargo build --release -p ndownloader-gui -p ndownloader-host
./target/release/ndownloader-gui
```

To build or test the whole workspace (including `ndownloader-torrent`), first build the
pinned static `libtorrent-rasterbar` prefix once (requires Python 3, Perl, CMake, Ninja,
and a C++17 compiler):

```sh
python3 scripts/build-libtorrent.py
```

## Layout

```text
crates/
├── ndownloader-core/    # HTTP download engine, SQLite state, LinkGrabber
├── ndownloader-gui/     # desktop app (GPUI)
├── ndownloader-host/    # native messaging bridge for the browser extension
├── ndownloader-ipc/     # protocol shared by the app and the host
└── ndownloader-torrent/ # static libtorrent-rasterbar 2.1.3 cxx bridge
extensions/
└── browser/             # MV3 extension for Chromium and Firefox
```

The queue and settings are stored in:

- Linux: `~/.local/share/ndownloader`
- Windows: `%APPDATA%\ndownloader`
- macOS: `~/Library/Application Support/ndownloader`

## Known issues

- LinkGrabber doesn't keep its links when the app closes.
- Changing the number of downloads, the number of connections or the HTTP version
  needs a restart.

## Roadmap

After the beta: archive extraction, media downloads through `yt-dlp`, a scheduler,
checksum verification, and hoster and debrid plugins. See [PLAN.md](PLAN.md).

## Contributing

Open an issue before starting on a large change. Code rules and engine invariants are in
[AGENTS.md](AGENTS.md). Build the static `libtorrent` prefix once with
`python3 scripts/build-libtorrent.py` (or `python scripts/build-libtorrent.py` on Windows)
before running the workspace checks that CI runs on every pull request:

```sh
python3 scripts/build-libtorrent.py
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## License

[Apache 2.0](LICENSE). The app uses the Geist font, which is under the
[SIL Open Font License](crates/ndownloader-gui/assets/fonts/OFL.txt).
