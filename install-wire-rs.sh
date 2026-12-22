#!/usr/bin/env sh
# Installs (or updates) wire-rs, the Rust version of Wire, next to the Python one: `wire` stays as it is.
#   sh install-wire-rs.sh                  the newest release
#   sh install-wire-rs.sh <file or URL>    this program; its checksum is expected next to it, with .sha256 at the end
# One program in ~/.local/bin (or WIRE_RS_BIN). No Python, no root, no packages.
set -eu

SOURCE=${1:-'https://github.com/dork40/wire/releases/latest/download/wire-rs-linux-x86_64'}
BIN=${WIRE_RS_BIN:-"$HOME/.local/bin"}

fail() { printf '%s\n' "$1" >&2; exit 1; }

[ "$(uname -s)" = Linux ] || fail 'This installer is for Linux.'
[ "$(uname -m)" = x86_64 ] || fail "There is no wire-rs for $(uname -m) yet."
if ldd --version 2>&1 | grep -qi musl; then fail 'wire-rs needs glibc; this system uses musl.'; fi

mkdir -p "$BIN"
# In the same folder, so that the last step replaces the program at once, also while it runs.
NEW=$(mktemp -d "$BIN/.wire-rs.XXXXXX")
trap 'rm -rf "$NEW"' EXIT
trap 'exit 1' HUP INT TERM

get() {
  case $1 in
    https://*)
      if command -v curl >/dev/null 2>&1; then curl --proto '=https' --proto-redir '=https' -fsSL -o "$2" "$1"
      elif command -v wget >/dev/null 2>&1; then wget -q --https-only -O "$2" "$1"
      else fail 'Install curl or wget, then run this again.'; fi ;;
    *://*) fail 'Only https addresses.' ;;
    *) cp -- "$1" "$2" ;;
  esac
}

get "$SOURCE" "$NEW/wire-rs" || fail "Could not get $SOURCE"
get "$SOURCE.sha256" "$NEW/sum" || fail "Could not get $SOURCE.sha256"
WANTED=$(cut -d ' ' -f 1 "$NEW/sum")
FOUND=$(sha256sum "$NEW/wire-rs" | cut -d ' ' -f 1)
[ -n "$WANTED" ] && [ "$WANTED" = "$FOUND" ] || fail 'The checksum does not match; nothing was installed.'
chmod 755 "$NEW/wire-rs"
VERSION=$("$NEW/wire-rs" --version) || fail 'The program does not start on this system; nothing was installed.'
mv -f "$NEW/wire-rs" "$BIN/wire-rs"

printf '%s\n' "Installed $VERSION in $BIN. Run: wire-rs"
case ":$PATH:" in *":$BIN:"*) ;; *) printf '%s\n' "$BIN is not in your PATH; add it, or run $BIN/wire-rs" ;; esac
command -v notify-send >/dev/null 2>&1 || printf '%s\n' 'For notifications, install libnotify (libnotify-bin on Debian and Ubuntu).'
