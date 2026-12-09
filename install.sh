#!/bin/sh
# Pensieve installer — https://pensieve.tools
#   curl -fsSL https://pensieve.tools/install.sh | sh
# Downloads the latest Pensieve.dmg, copies the app to ~/Applications, and runs `pensieve install` from the app.
# Install adds the background daemon, the MCP server for the agents on this Mac and the skills.
# PENSIEVE_REF=v0.22.0 picks a release. PENSIEVE_APP=/path/Pensieve.app picks where the app goes.
# PENSIEVE_NO_START=1 does not open the app.
set -eu

REPO_URL="https://github.com/TedHaley/pensieve"
bold() { printf '\033[1m%s\033[0m\n' "$*"; }

if [ "$(uname)" != Darwin ] || [ "$(uname -m)" != arm64 ]; then
  echo "Pensieve runs on Macs with Apple silicon only."
  exit 1
fi

if [ -n "${PENSIEVE_REF:-}" ]; then url="$REPO_URL/releases/download/$PENSIEVE_REF/Pensieve.dmg"
else url="$REPO_URL/releases/latest/download/Pensieve.dmg"; fi
tmp="$(mktemp -d)"
trap 'hdiutil detach -quiet "$tmp/mnt" 2>/dev/null || true; rm -rf "$tmp"' EXIT
bold "Downloading Pensieve…"
curl -fL --progress-bar -o "$tmp/Pensieve.dmg" "$url"
mkdir "$tmp/mnt"
hdiutil attach -quiet -nobrowse -readonly -mountpoint "$tmp/mnt" "$tmp/Pensieve.dmg"

APP="${PENSIEVE_APP:-$HOME/Applications/Pensieve.app}"
# Replacing the files of a running app can stop it. Quit it first, and open it again at the end.
osascript -e 'tell application id "tools.pensieve.app" to quit' >/dev/null 2>&1 || true
mkdir -p "$(dirname "$APP")"
rm -rf "$APP"
ditto "$tmp/mnt/Pensieve.app" "$APP"

# Pensieve 0.21 ran a Python backend from ~/.local/bin. It is not used now.
if pkill -f "[.]local/bin/pensieve serve" 2>/dev/null; then
  echo "Stopped the Pensieve 0.21 backend."
fi

bold "Installing Pensieve…"
"$APP/Contents/Helpers/pensieve" install

echo
bold "Pensieve is installed."
echo "  App:        $APP  (menu bar: status, query stats and settings)"
echo "  Program:    ~/.pensieve/bin/pensieve  (pensieve status shows the progress of the first index)"
echo "  Uninstall:  ~/.pensieve/bin/pensieve uninstall"
echo

if [ -t 1 ] && [ -z "${PENSIEVE_NO_START:-}" ]; then
  open "$APP"
fi
