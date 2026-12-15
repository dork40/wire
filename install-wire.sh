#!/usr/bin/env sh
# Installs (or updates) wire with everything voice and screen sharing need.
#   curl -fsSL https://raw.githubusercontent.com/dork40/wire/main/install-wire.sh | sh
# Safe to run again: it only adds what's missing and reinstalls wire itself.
set -eu

SOURCE=${1:-'https://github.com/dork40/wire/archive/refs/heads/main.zip'}

# sudo only when not already root
if [ "$(id -u)" -eq 0 ]; then SUDO=''; else SUDO='sudo'; fi
# package managers read answers from the keyboard, not from this piped script
# (no keyboard at all, e.g. a container: answer yes)
if (: </dev/tty) 2>/dev/null; then TTY=/dev/tty; YES=''; else TTY=/dev/null; YES='--noconfirm'; fi

# Wayland screen capture uses wf-recorder; system audio uses parec/pactl
WAYLAND_PKG=''
[ -n "${WAYLAND_DISPLAY:-}" ] && WAYLAND_PKG='wf-recorder'

if command -v apt-get >/dev/null 2>&1; then
  $SUDO apt-get update
  $SUDO apt-get install -y python3 python3-venv python3-dev build-essential pipx libportaudio2 pulseaudio-utils $WAYLAND_PKG <$TTY
elif command -v dnf >/dev/null 2>&1; then
  $SUDO dnf install -y python3 python3-devel gcc pipx portaudio pulseaudio-utils $WAYLAND_PKG <$TTY
elif command -v pacman >/dev/null 2>&1; then
  $SUDO pacman -S --needed $YES python python-pipx portaudio libpulse gcc $WAYLAND_PKG <$TTY
elif ! command -v pipx >/dev/null 2>&1; then
  printf '%s\n' 'Install Python 3.11+, pipx and PortAudio with your package manager, then run this again.' >&2
  exit 1
fi

pipx ensurepath >/dev/null 2>&1 || true
pipx install --force "$SOURCE"
printf '%s\n' "Installed $("$HOME/.local/bin/wire" --version 2>/dev/null || echo wire). Open a new terminal and run: wire"
