#!/bin/zsh
# Build "Hydra.app" so the dev build launches through LaunchServices
# like a shipped Mac app. Usage: tools/bundle.sh
#
# Not a release build: FFmpeg/dav1d are still linked from Homebrew. Ad-hoc
# signed only.
set -e
cd "$(dirname "$0")/.."
cargo build --release -p hydra-gpui
APP="target/Hydra.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/hydra "$APP/Contents/MacOS/"
if [[ -f target/release/libhydra_torrent_bridge.dylib ]]; then
  cp target/release/libhydra_torrent_bridge.dylib "$APP/Contents/MacOS/"
fi
if [[ -f packaging/macos/icon.icns ]]; then
  cp packaging/macos/icon.icns "$APP/Contents/Resources/icon.icns"
fi
# Same keys, privacy strings and URL scheme as the release app; only the
# bundle identifier and version differ.
cp packaging/macos/Info.plist "$APP/Contents/Info.plist"
plutil -replace CFBundleIdentifier -string gg.hydralauncher.hydra-dev "$APP/Contents/Info.plist"
plutil -replace CFBundleShortVersionString -string 0.1.0 "$APP/Contents/Info.plist"
plutil -replace CFBundleVersion -string 0.1.0 "$APP/Contents/Info.plist"
plutil -lint "$APP/Contents/Info.plist" >/dev/null
codesign --force --sign - "$APP" >/dev/null 2>&1 || true
# hydralauncher:// links (the theme store's Install, install-source, profile)
# open this app from now on
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$APP" || true
echo "$APP"
