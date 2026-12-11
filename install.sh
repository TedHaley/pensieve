#!/bin/sh
# Installs pond.wiki on a Mac:
#   curl -fsSL https://pensieve.tools/install.sh | sh
# Downloads the latest Pond.dmg, copies the app to ~/Applications, and runs `pondwiki install` from the app.
# Install adds the background daemon, the MCP server for the agents on this Mac and the skills.
# PONDWIKI_REF=v0.22.0 picks a release. PONDWIKI_APP=/path/Pond.app picks where the app goes.
# PONDWIKI_NO_START=1 does not open the app. The PENSIEVE_* names of these settings still work.
set -eu

REPO_URL="https://github.com/TedHaley/pondwiki"
REF="${PONDWIKI_REF:-${PENSIEVE_REF:-}}"
bold() { printf '\033[1m%s\033[0m\n' "$*"; }

if [ "$(uname)" != Darwin ] || [ "$(uname -m)" != arm64 ]; then
  echo "pond.wiki runs on Macs with Apple silicon only."
  exit 1
fi

tmp="$(mktemp -d)"
trap 'hdiutil detach -quiet "$tmp/mnt" 2>/dev/null || true; rm -rf "$tmp"' EXIT
bold "Downloading pond.wiki…"
# Releases made before the rename have Pensieve.dmg only.
NAME=""
for name in Pond Pensieve; do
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

if [ "$NAME" = Pond ]; then HELPER=pondwiki; else HELPER=pensieve; fi
APP="${PONDWIKI_APP:-${PENSIEVE_APP:-$HOME/Applications/$NAME.app}}"
# Replacing the files of a running app can stop it. Quit it first, and open it again at the end.
for id in wiki.pond.app tools.pensieve.app; do
  osascript -e "tell application id \"$id\" to quit" >/dev/null 2>&1 || true
done
mkdir -p "$(dirname "$APP")"
rm -rf "$APP"
ditto "$tmp/mnt/$NAME.app" "$APP"
# Two menu bar apps would show two items: Pond.app replaces the Pensieve.app that this script installed earlier.
if [ "$NAME" = Pond ] && [ -d "$HOME/Applications/Pensieve.app" ] && [ "$APP" != "$HOME/Applications/Pensieve.app" ]; then
  rm -rf "$HOME/Applications/Pensieve.app"
  echo "Removed the old Pensieve.app."
fi

# The 0.21 app ran a Python backend from ~/.local/bin. It is not used now.
if pkill -f "[.]local/bin/pensieve serve" 2>/dev/null; then
  echo "Stopped the 0.21 backend."
fi

bold "Installing pond.wiki…"
"$APP/Contents/Helpers/$HELPER" install

if [ "$HELPER" = pondwiki ]; then DATA="~/.pondwiki"; else DATA="~/.pensieve"; fi
echo
bold "pond.wiki is installed."
echo "  App:        $APP  (menu bar: status, query stats and settings)"
echo "  Program:    $DATA/bin/$HELPER  ($HELPER status shows the progress of the first index)"
echo "  Uninstall:  $DATA/bin/$HELPER uninstall"
echo

if [ -t 1 ] && [ -z "${PONDWIKI_NO_START:-${PENSIEVE_NO_START:-}}" ]; then
  open "$APP"
fi
