#!/bin/sh
# memowees installer — https://pensieve.tools
#   curl -fsSL https://pensieve.tools/install.sh | sh
# Downloads the latest Memowees.dmg, copies the app to ~/Applications, and runs `memowees install` from the app.
# Install adds the background daemon, the MCP server for the agents on this Mac and the skills.
# MEMOWEES_REF=v0.22.0 picks a release. MEMOWEES_APP=/path/Memowees.app picks where the app goes.
# MEMOWEES_NO_START=1 does not open the app. The PENSIEVE_* names of these settings still work.
set -eu

REPO_URL="https://github.com/TedHaley/memowees"
REF="${MEMOWEES_REF:-${PENSIEVE_REF:-}}"
bold() { printf '\033[1m%s\033[0m\n' "$*"; }

if [ "$(uname)" != Darwin ] || [ "$(uname -m)" != arm64 ]; then
  echo "memowees runs on Macs with Apple silicon only."
  exit 1
fi

tmp="$(mktemp -d)"
trap 'hdiutil detach -quiet "$tmp/mnt" 2>/dev/null || true; rm -rf "$tmp"' EXIT
bold "Downloading memowees…"
# Releases made before the rename have Pensieve.dmg only.
NAME=""
for name in Memowees Pensieve; do
  if [ -n "$REF" ]; then url="$REPO_URL/releases/download/$REF/$name.dmg"
  else url="$REPO_URL/releases/latest/download/$name.dmg"; fi
  if curl -fL --progress-bar -o "$tmp/app.dmg" "$url" 2>/dev/null; then NAME=$name; break; fi
done
if [ -z "$NAME" ]; then
  echo "The download failed. See $REPO_URL/releases."
  exit 1
fi
mkdir "$tmp/mnt"
hdiutil attach -quiet -nobrowse -readonly -mountpoint "$tmp/mnt" "$tmp/app.dmg"

if [ "$NAME" = Memowees ]; then HELPER=memowees; else HELPER=pensieve; fi
APP="${MEMOWEES_APP:-${PENSIEVE_APP:-$HOME/Applications/$NAME.app}}"
# Replacing the files of a running app can stop it. Quit it first, and open it again at the end.
for id in ai.memowees.app tools.pensieve.app; do
  osascript -e "tell application id \"$id\" to quit" >/dev/null 2>&1 || true
done
mkdir -p "$(dirname "$APP")"
rm -rf "$APP"
ditto "$tmp/mnt/$NAME.app" "$APP"
# Two menu bar apps would show two items: Memowees.app replaces the Pensieve.app that this script installed earlier.
if [ "$NAME" = Memowees ] && [ -d "$HOME/Applications/Pensieve.app" ] && [ "$APP" != "$HOME/Applications/Pensieve.app" ]; then
  rm -rf "$HOME/Applications/Pensieve.app"
  echo "Removed the old Pensieve.app."
fi

# The 0.21 app ran a Python backend from ~/.local/bin. It is not used now.
if pkill -f "[.]local/bin/pensieve serve" 2>/dev/null; then
  echo "Stopped the 0.21 backend."
fi

bold "Installing memowees…"
"$APP/Contents/Helpers/$HELPER" install

if [ "$HELPER" = memowees ]; then DATA="~/.memowees"; else DATA="~/.pensieve"; fi
echo
bold "memowees is installed."
echo "  App:        $APP  (menu bar: status, query stats and settings)"
echo "  Program:    $DATA/bin/$HELPER  ($HELPER status shows the progress of the first index)"
echo "  Uninstall:  $DATA/bin/$HELPER uninstall"
echo

if [ -t 1 ] && [ -z "${MEMOWEES_NO_START:-${PENSIEVE_NO_START:-}}" ]; then
  open "$APP"
fi
