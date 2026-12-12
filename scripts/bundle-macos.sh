#!/usr/bin/env bash
# Build Tinker.app from a release build, and optionally install it.
#
#   scripts/bundle-macos.sh             # -> target/release/bundle/Tinker.app
#   scripts/bundle-macos.sh --install   # ...then /Applications/Tinker.app + `tinker` on PATH
#
# The app starts with the REST API on (Info.plist sets TINKER_API=1), so
# `tinker ctl` works against it. Quit Tinker before installing.
set -euo pipefail
cd "$(dirname "$0")/.."

BUNDLE_ID="cc.madnessinteractive.tinker"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
APP="target/release/bundle/Tinker.app"
INSTALL_DIR="/Applications"
LINK="$HOME/.cargo/bin/tinker"

echo "==> cargo build --release (v$VERSION)"
cargo build --release --locked

echo "==> assembling $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/tinker "$APP/Contents/MacOS/tinker"

ICONSET="$(mktemp -d)/Tinker.iconset"
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" assets/icons/tinker-1024.png --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  sips -z "$double" "$double" assets/icons/tinker-1024.png --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Tinker.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>               <string>Tinker</string>
  <key>CFBundleDisplayName</key>        <string>Tinker</string>
  <key>CFBundleIdentifier</key>         <string>$BUNDLE_ID</string>
  <key>CFBundleExecutable</key>         <string>tinker</string>
  <key>CFBundleIconFile</key>           <string>Tinker</string>
  <key>CFBundlePackageType</key>        <string>APPL</string>
  <key>CFBundleShortVersionString</key> <string>$VERSION</string>
  <key>CFBundleVersion</key>            <string>$VERSION</string>
  <key>LSMinimumSystemVersion</key>     <string>11.0</string>
  <key>NSPrincipalClass</key>           <string>NSApplication</string>
  <key>NSHighResolutionCapable</key>    <true/>
  <key>LSEnvironment</key>
  <dict>
    <key>TINKER_API</key>               <string>1</string>
  </dict>
  <!-- A test browser has to load plain-http and localhost pages. -->
  <key>NSAppTransportSecurity</key>
  <dict>
    <key>NSAllowsArbitraryLoadsInWebContent</key> <true/>
    <key>NSAllowsLocalNetworking</key>            <true/>
  </dict>
</dict>
</plist>
PLIST
plutil -lint "$APP/Contents/Info.plist" >/dev/null

# Ad-hoc sign the whole bundle (Apple Silicon refuses unsigned code).
codesign --force --sign - "$APP"
echo "==> built $APP"

[[ "${1:-}" == "--install" ]] || exit 0

if pgrep -x tinker >/dev/null; then
  echo "Tinker is running; quit it first, then re-run with --install." >&2
  exit 1
fi

# One-time copy of the WebKit data (cookies, logins) from unbundled runs,
# which WebKit keys by process name, to the bundle id the app uses.
if [[ -d "$HOME/Library/WebKit/tinker" && ! -e "$HOME/Library/WebKit/$BUNDLE_ID" ]]; then
  echo "==> copying WebKit data: tinker -> $BUNDLE_ID"
  cp -R "$HOME/Library/WebKit/tinker" "$HOME/Library/WebKit/$BUNDLE_ID"
fi
if [[ -f "$HOME/Library/HTTPStorages/tinker.binarycookies" && ! -e "$HOME/Library/HTTPStorages/$BUNDLE_ID.binarycookies" ]]; then
  cp "$HOME/Library/HTTPStorages/tinker.binarycookies" "$HOME/Library/HTTPStorages/$BUNDLE_ID.binarycookies"
fi

echo "==> installing $INSTALL_DIR/Tinker.app"
rm -rf "$INSTALL_DIR/Tinker.app"
ditto "$APP" "$INSTALL_DIR/Tinker.app"
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$INSTALL_DIR/Tinker.app" || true

mkdir -p "$(dirname "$LINK")"
ln -sf "$INSTALL_DIR/Tinker.app/Contents/MacOS/tinker" "$LINK"
echo "==> linked $LINK"
echo "Done. Launch: open -a Tinker   |   Drive it: tinker ctl status"
