#!/bin/sh
# Builds "Pond.app" (the menu bar item) with the Swift command-line tools. Xcode is not necessary.
# Run `cargo build --release` first: the app then holds the pondwiki program, and its menu can install it.
#   mac/build.sh   -> mac/build/Pond.app
set -eu
cd "$(dirname "$0")"

# SwiftPM's build database fails with "disk I/O error" in folders that iCloud syncs, such as Desktop.
SCRATCH="${PONDWIKI_BUILD_DIR:-$HOME/Library/Caches/pondwiki-mac-build}"
swift build -c release --scratch-path "$SCRATCH"
BIN="$(swift build -c release --scratch-path "$SCRATCH" --show-bin-path)/Pond"

APP="build/Pond.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Helpers" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/Pond"
cp Resources/Info.plist "$APP/Contents/Info.plist"
[ ! -f build/AppIcon.icns ] || cp build/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
# Helpers, not MacOS: the file system ignores case, so a program and the app executable must not share a name there.
[ ! -x ../target/release/pondwiki ] || cp ../target/release/pondwiki "$APP/Contents/Helpers/pondwiki"
codesign --force --sign - "$APP"
echo "Built $APP"
