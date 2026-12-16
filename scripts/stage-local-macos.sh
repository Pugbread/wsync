#!/bin/bash
# Rebuild this Mac's installed bundle using its plist and icon. Nothing running
# is stopped or replaced here. See AGENTS.md for the live cutover.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -s)" == Darwin ]]
installed=/Applications/WSync.app/Contents
[[ -f "$installed/Info.plist" && -f "$installed/Resources/WSync.icns" ]]
desktop=desktop/src-tauri
host=$(rustc -vV | sed -n 's/^host: //p')
[[ -n "$host" ]]
unset CARGO_TARGET_DIR
export WSYNC_NO_DAEMON_BANNER=1
# Bootstrap the builder from source even on a fresh checkout.
cargo build --locked --release --bin wsync
WSYNC_BUILD_BIN="$PWD/target/release/wsync" node plugin/scripts/build.mjs --skip-wally
cargo build --locked --release --features plugin
# The unqualified commands index is compact. Verify the full registry.
node scripts/check-docs-drift.mjs
target/release/wsync commands --full | cmp - docs/client-commands.generated.json
digest=$(node -p 'require("./plugin/WSync.build.json").sha256')
echo "$digest  plugin/WSync.rbxm" | shasum -a 256 -c -
commit=$(git rev-parse --short=12 HEAD)
[[ "$(node -p 'require("./plugin/WSync.build.json").buildCommit')" == "$commit" ]]
LC_ALL=C grep -aFq "$commit" target/release/wsync
mkdir -p "$desktop/binaries" target/local
cp target/release/wsync "$desktop/binaries/wsync-$host"
cargo build --locked --release --manifest-path "$desktop/Cargo.toml" \
  --features tauri/custom-protocol --bin wsync-desktop

stage=$(mktemp -d "$PWD/target/local/stage.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
# Install to an isolated directory so the CLI must use its embedded copy.
engine="$PWD/target/release/wsync"
(cd "$stage" && "$engine" plugin install "$stage/embedded.rbxm")
cmp plugin/WSync.rbxm "$stage/embedded.rbxm"
bundle="$stage/WSync.app"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
cp "$installed/Info.plist" "$bundle/Contents/"
version=$(node -p 'require("./desktop/src-tauri/tauri.conf.json").version')
for key in CFBundleVersion CFBundleShortVersionString; do
  plutil -replace "$key" -string "$version" "$bundle/Contents/Info.plist"
done
cp "$installed/Resources/WSync.icns" plugin/WSync.{rbxm,build.json} "$bundle/Contents/Resources/"
cp "$desktop/target/release/wsync-desktop" target/release/wsync "$bundle/Contents/MacOS/"
codesign --force --sign - "$bundle"
codesign --verify --deep --strict "$bundle"
cmp target/release/wsync "$bundle/Contents/MacOS/wsync"
cmp plugin/WSync.rbxm "$bundle/Contents/Resources/WSync.rbxm"
if [[ -e target/local/WSync.app ]]; then mv target/local/WSync.app "$stage/previous.app"; fi
mv "$bundle" target/local/WSync.app
echo "Verified $PWD/target/local/WSync.app"
