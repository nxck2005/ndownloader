#!/bin/sh
# Makes the file that gets uploaded to Mozilla for signing.
set -eu
cd "$(dirname "$0")/browser"
out="$PWD/../../target/ndownloader-firefox-unsigned.zip"
stage=$(mktemp -d)
trap 'rm -r "$stage"' EXIT
cp background.js popup.html popup.js "$stage/"
cp manifest.firefox.json "$stage/manifest.json"
mkdir -p "$(dirname "$out")"
rm -f "$out"
(cd "$stage" && zip -q -X "$out" manifest.json background.js popup.html popup.js)
echo "$(cd "$(dirname "$out")" && pwd)/$(basename "$out")"
