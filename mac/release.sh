#!/bin/sh
# Publishes the version that main has: builds Memopool.dmg, tags main and creates the GitHub release. It makes no
# commit. Set the version in Cargo.toml and mac/Resources/Info.plist in the release PR, before the merge.
#   mac/release.sh "What changed, in a sentence or two"
# Needs: main, clean and the same as origin/main; gh logged in to an account that can publish releases here.
set -eu
cd "$(dirname "$0")/.."
REPO=TedHaley/memopool
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
NOTES="${1:-memopool $VERSION}"
[ "$(git branch --show-current)" = main ] || { echo "release from main: git checkout main && git pull"; exit 1; }
[ -z "$(git status --porcelain)" ] || { echo "commit your changes first"; exit 1; }
git fetch -q origin main
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || { echo "main is not the same as origin/main: git pull"; exit 1; }
git rev-parse "v$VERSION" >/dev/null 2>&1 && { echo "v$VERSION exists: set a new version in the release PR"; exit 1; }
APP=$(/usr/libexec/PlistBuddy -c "Print :CFBundleShortVersionString" mac/Resources/Info.plist)
[ "$APP" = "$VERSION" ] || { echo "Info.plist says $APP, Cargo.toml says $VERSION"; exit 1; }

cargo build --release
sh mac/build.sh
STAGE=mac/build/dmg
rm -rf "$STAGE" mac/build/Memopool.dmg && mkdir -p "$STAGE"
cp -R mac/build/Memopool.app "$STAGE/"
ln -s /Applications "$STAGE/Applications"
hdiutil create -quiet -volname Memopool -srcfolder "$STAGE" -fs HFS+ -format UDZO -ov mac/build/Memopool.dmg
rm -rf "$STAGE"

git tag "v$VERSION"
git push -q origin "v$VERSION"
gh release create "v$VERSION" mac/build/Memopool.dmg --repo "$REPO" --title "memopool $VERSION for Mac" \
  --notes "$NOTES

**Install:** \`curl -fsSL https://pensieve.tools/install.sh | sh\`, or open Memopool.dmg, drag Memopool to Applications, and click Install in Settings → General (Apple silicon, macOS 26)."
echo "Released v$VERSION."
