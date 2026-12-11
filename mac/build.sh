#!/bin/sh
# Builds "Memopool.app" (the menu bar item) with the Swift command-line tools. Xcode is not necessary.
# Run `cargo build --release` first: the app then holds the memopool program, and its menu can install it.
#   mac/build.sh   -> mac/build/Memopool.app
set -eu
cd "$(dirname "$0")"

# SwiftPM's build database fails with "disk I/O error" in folders that iCloud syncs, such as Desktop.
SCRATCH="${MEMOPOOL_BUILD_DIR:-$HOME/Library/Caches/memopool-mac-build}"
swift build -c release --scratch-path "$SCRATCH"
BIN="$(swift build -c release --scratch-path "$SCRATCH" --show-bin-path)/Memopool"

APP="build/Memopool.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Helpers" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/Memopool"
cp Resources/Info.plist "$APP/Contents/Info.plist"
[ ! -f build/AppIcon.icns ] || cp build/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
# Helpers, not MacOS: the file system ignores case, so "memopool" and "Memopool" are one name in one folder.
[ ! -x ../target/release/memopool ] || cp ../target/release/memopool "$APP/Contents/Helpers/memopool"
codesign --force --sign - "$APP"
echo "Built $APP"
