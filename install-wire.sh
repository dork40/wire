#!/usr/bin/env sh
# Installs or updates wire. One program in ~/.local/bin (or WIRE_BIN); no root, no packages.
#   curl -fsSL https://raw.githubusercontent.com/dork40/wire/main/install-wire.sh | sh
#   sh install-wire.sh <folder or https address>    takes wire-linux-x86_64, SHA256SUMS and SHA256SUMS.sig from there
# Wire 1.x (the Python version) is replaced. Its account, contacts, history and settings stay and are copied first.
set -eu

REPO=dork40/wire
KEY=${WIRE_RELEASE_KEY:-BRO0YhoJwdmaB3ezYutx7VVbaSI205xR2x0pjS+H53M=}
FILE=wire-linux-x86_64

fail() { printf '%s\n' "$1" >&2; exit 1; }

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

# In a function, so that a download of this script that breaks off does nothing.
main() {
  BIN=${WIRE_BIN:-"$HOME/.local/bin"}
  [ "$(uname -s)" = Linux ] || fail 'This installer is for Linux. For Windows see https://github.com/dork40/wire#install'
  [ "$(uname -m)" = x86_64 ] || fail "There is no wire for $(uname -m) yet."
  if ldd --version 2>&1 | grep -qi musl; then fail 'wire needs glibc; this system uses musl.'; fi

  mkdir -p "$BIN"
  # In the same folder, so that the last step replaces the program at once, also while it runs.
  NEW=$(mktemp -d "$BIN/.wire.XXXXXX")
  trap 'rm -rf "$NEW"' EXIT
  trap 'exit 1' HUP INT TERM

  FROM=${1:-}
  if [ -z "$FROM" ]; then
    get "https://raw.githubusercontent.com/$REPO/main/release-manifest-2.json" "$NEW/manifest" || fail 'Could not reach GitHub.'
    RELEASE=$(sed -n 's/.*"version": *"\([0-9][0-9.]*\)".*/\1/p' "$NEW/manifest")
    [ -n "$RELEASE" ] || fail 'The release information cannot be read.'
    case $RELEASE in 1.*) fail "Wire 2 is out, but not signed with wire's release key yet, and this installer only takes signed files.
Nothing was changed. How to install it until then: https://github.com/dork40/wire#install" ;; esac
    FROM=https://github.com/$REPO/releases/download/v$RELEASE
  fi
  for part in SHA256SUMS SHA256SUMS.sig $FILE; do
    get "$FROM/$part" "$NEW/$part" || fail "Could not get $FROM/$part. Right after a release it can take some minutes."
  done

  # The list of checksums is signed with wire's release key.
  if command -v openssl >/dev/null 2>&1 && openssl pkeyutl -help 2>&1 | grep -q rawin; then
    printf '%s\n' '-----BEGIN PUBLIC KEY-----' "MCowBQYDK2VwAyEA$KEY" '-----END PUBLIC KEY-----' >"$NEW/key"
    { printf 'wire-files-v1\000'; cat "$NEW/SHA256SUMS"; } >"$NEW/signed"
    openssl base64 -d -A <"$NEW/SHA256SUMS.sig" >"$NEW/signature" 2>/dev/null || true
    openssl pkeyutl -verify -pubin -inkey "$NEW/key" -rawin -in "$NEW/signed" -sigfile "$NEW/signature" >/dev/null 2>&1 \
      || fail 'The signature is wrong; nothing was installed.'
  else
    printf '%s\n' 'Note: without OpenSSL 3 only the checksum can be checked, not its signature.'
  fi
  WANTED=$(awk -v file=$FILE '$2 == file {print $1}' "$NEW/SHA256SUMS")
  FOUND=$(sha256sum "$NEW/$FILE" | cut -d ' ' -f 1)
  [ -n "$WANTED" ] && [ "$WANTED" = "$FOUND" ] || fail 'The checksum does not match; nothing was installed.'
  chmod 755 "$NEW/$FILE"
  VERSION=$("$NEW/$FILE" --version) || fail 'The program does not start on this system; nothing was installed.'

  # Wire 1.x lives in an environment of pipx.
  OLD=
  for venvs in "${PIPX_HOME:-"$HOME/.local/share/pipx"}/venvs" "$HOME/.local/pipx/venvs"; do
    if [ -d "$venvs/wire-messenger" ]; then OLD=$venvs/wire-messenger; break; fi
  done
  if [ -n "$OLD" ]; then
    DATA=${XDG_DATA_HOME:-"$HOME/.local/share"}/wire
    if [ -d "$DATA" ]; then
      COPY=$DATA-before-2.0
      n=1; while [ -e "$COPY" ]; do n=$((n + 1)); COPY=$DATA-before-2.0-$n; done
      # Only for its owner from the first moment on: there are keys in it.
      (umask 077; mkdir "$COPY"; cp -pR "$DATA/." "$COPY/"; chmod 700 "$COPY") || { rm -rf "$COPY"; fail 'Your data could not be copied; nothing was changed.'; }
      printf '%s\n' "Your account, contacts, history and settings were copied to $COPY"
    fi
  fi
  if [ -e "$BIN/wire" ] && [ -d "$BIN/wire" ]; then fail "$BIN/wire is a folder; nothing was installed."; fi
  mv -f "$NEW/$FILE" "$BIN/wire"
  if [ -n "$OLD" ]; then
    rm -rf "$OLD"
    # The other command of 1.x, if it leads nowhere now.
    if [ -L "$BIN/wire-server" ] && [ ! -e "$BIN/wire-server" ]; then rm -f "$BIN/wire-server"; fi
    printf '%s\n' 'Wire 1.x was removed. If it is still open, close it.'
  fi

  printf '%s\n' "Installed $VERSION in $BIN"
  case ":$PATH:" in
    *":$BIN:"*)
      FIRST=$(command -v wire || true)
      if [ -n "$FIRST" ] && [ "$FIRST" != "$BIN/wire" ]; then
        printf '%s\n' "Another wire comes first in your PATH: $FIRST. Remove it, or run $BIN/wire"
      else printf '%s\n' 'Run: wire'; fi ;;
    *) printf '%s\n' "$BIN is not in your PATH. Open a new terminal and run: wire" "If it is not found there, add this line to ~/.profile: export PATH=\"\$HOME/.local/bin:\$PATH\"" ;;
  esac
  command -v notify-send >/dev/null 2>&1 || printf '%s\n' 'For notifications, install libnotify (libnotify-bin on Debian and Ubuntu).'
}

main "$@"
