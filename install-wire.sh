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

# Wayland screen capture: xdg-desktop-portal + GStreamer's PipeWire source
# (VA-API scaling when available), wf-recorder for single windows and as a
# fallback; system audio uses parec/pactl
WAYLAND_PKG=''; WAYLAND_APT=''; WAYLAND_DNF=''
if [ -n "${WAYLAND_DISPLAY:-}" ]; then
  WAYLAND_PKG='wf-recorder gstreamer gst-plugin-pipewire gst-plugin-va gst-plugins-base'
  WAYLAND_APT='wf-recorder gstreamer1.0-pipewire gstreamer1.0-plugins-bad gstreamer1.0-tools'
  WAYLAND_DNF='wf-recorder pipewire-gstreamer gstreamer1-plugins-bad-free gstreamer1'
fi

if command -v apt-get >/dev/null 2>&1; then
  $SUDO apt-get update
  $SUDO apt-get install -y python3 python3-venv python3-dev build-essential pipx libportaudio2 pulseaudio-utils $WAYLAND_APT <$TTY
elif command -v dnf >/dev/null 2>&1; then
  $SUDO dnf install -y python3 python3-devel gcc pipx portaudio pulseaudio-utils $WAYLAND_DNF <$TTY
elif command -v pacman >/dev/null 2>&1; then
  $SUDO pacman -S --needed $YES python python-pipx portaudio libpulse gcc $WAYLAND_PKG <$TTY
elif ! command -v pipx >/dev/null 2>&1; then
  printf '%s\n' 'Install Python 3.11+, pipx and PortAudio with your package manager, then run this again.' >&2
  exit 1
fi

pipx ensurepath >/dev/null 2>&1 || true
pipx install --force "$SOURCE"

# PyAV's binary wheels ship without VA-API, so AMD/Intel GPUs fell back to
# CPU x264 for screen sharing. `wire --fix-media` rebuilds PyAV against the
# system FFmpeg when it has h264_vaapi (and is a no-op otherwise). A later
# `pipx install --force` replaces the venv, so run `wire --fix-media` again
# after reinstalling by hand; Wire also reminds you when you start a share.
"$HOME/.local/bin/wire" --fix-media \
  || printf '%s\n' 'VA-API build failed (needs ffmpeg headers and a C compiler); screen sharing will use x264.' >&2
printf '%s\n' "Installed $("$HOME/.local/bin/wire" --version 2>/dev/null || echo wire). Open a new terminal and run: wire"
