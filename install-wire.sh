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

# Screen sharing's GPU engine records with gpu-screen-recorder and shows shares
# in mpv. Optional: without them wire uses its built-in engine and viewer.
if command -v pacman >/dev/null 2>&1; then
  $SUDO pacman -S --needed $YES gpu-screen-recorder mpv <$TTY || true
elif command -v apt-get >/dev/null 2>&1; then
  $SUDO apt-get install -y mpv <$TTY || true
elif command -v dnf >/dev/null 2>&1; then
  $SUDO dnf install -y mpv <$TTY || true
fi

pipx ensurepath >/dev/null 2>&1 || true
pipx install --force "$SOURCE"

# PyAV's binary wheels ship without VA-API, so AMD/Intel GPUs fell back to
# CPU x264 for screen sharing. When the system FFmpeg has h264_vaapi and the
# GPU can encode H.264, rebuild PyAV against it (falls back silently).
if command -v ffmpeg >/dev/null 2>&1 && ffmpeg -hide_banner -encoders 2>/dev/null | grep -q h264_vaapi \
    && command -v vainfo >/dev/null 2>&1 && vainfo 2>/dev/null | grep -q 'H264.*EncSlice'; then
  AV_VERSION=$(pipx runpip wire-messenger show av 2>/dev/null | sed -n 's/^Version: //p')
  if [ -n "$AV_VERSION" ]; then
    printf '%s\n' "Building PyAV $AV_VERSION against system FFmpeg for VA-API hardware encoding..."
    pipx runpip wire-messenger install --no-binary av --force-reinstall --no-deps "av==$AV_VERSION" \
      || printf '%s\n' 'VA-API build failed (needs ffmpeg headers and a C compiler); screen sharing will use x264.' >&2
  fi
fi
printf '%s\n' "Installed $("$HOME/.local/bin/wire" --version 2>/dev/null || echo wire). Open a new terminal and run: wire"
