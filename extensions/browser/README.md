# ndownloader browser extension

MV3 extension for Firefox and for Chrome, Brave, Edge and Chromium. The app embeds the
signed Firefox extension and the Chromium files, and hands them to the browser when you
click **Set up** in Settings.

`manifest.json` is for the Chromium browsers. Its `key` keeps the extension ID the same
everywhere, and `CHROMIUM_EXTENSION_ID` in `crates/ndownloader-ipc/src/install.rs` has to
match it. `manifest.firefox.json` is for Firefox.

## Signing for Firefox

Firefox drops an unsigned extension when it closes. To ship a signed one:

1. Raise `version` in both manifests. Mozilla accepts each version once.
2. Make the file to upload:

   ```sh
   extensions/package-firefox.sh
   ```

3. Upload `target/ndownloader-firefox-unsigned.zip` at
   <https://addons.mozilla.org/developers/addon/submit/distribution>, choosing
   **On your own**.
4. Save the signed file as `extensions/ndownloader-firefox.xpi`, rebuild the app and
   commit the file.

Do this again whenever a file in this folder changes.
