# ndownloader Browser Extension

Shared MV3 extension for Chromium-family browsers (Chrome, Brave, Edge, Chromium) and Firefox.

## 1. Build binaries & register Native Messaging host

```sh
cargo build --workspace
```

Open `ndownloader` -> **Settings** -> **Install Host** (or run `ndownloader-host --install-manifests`).

## 2. Load the extension

- **Chrome / Brave / Edge / Chromium:**
  1. Open `chrome://extensions`, enable **Developer mode**, and click **Load unpacked** on `extensions/browser/`.
  2. Copy the assigned Extension ID into `ndownloader` -> **Settings** -> **Browser Integration** and click **Install Host**.
- **Firefox:**
  1. Copy `manifest.firefox.json` over `manifest.json` (in a temporary copy of this folder so git stays clean).
  2. Open `about:debugging#/runtime/this-firefox` -> **Load Temporary Add-on…** -> pick `manifest.json`.
  3. Firefox uses the fixed ID `ndownloader@nxck2005.github.io`, so no Extension ID is needed in Settings.
