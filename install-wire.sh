#!/usr/bin/env sh
set -eu

SOURCE=${1:-'https://github.com/dork40/wire/archive/refs/heads/main.zip'}

if ! command -v python3 >/dev/null 2>&1 || ! command -v pipx >/dev/null 2>&1; then
  if command -v apt-get >/dev/null 2>&1; then
    sudo apt-get update
    sudo apt-get install -y python3 python3-venv pipx libportaudio2
  elif command -v dnf >/dev/null 2>&1; then
    sudo dnf install -y python3 python3-pipx portaudio
  elif command -v pacman >/dev/null 2>&1; then
    sudo pacman -S --needed python python-pipx portaudio
  else
    printf '%s\n' 'Install Python 3.11+, pipx, and PortAudio with your distribution package manager, then run this command again.' >&2
    exit 1
  fi
fi

pipx ensurepath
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
printf '%s\n' 'Wire installed. Open a new terminal and run: wire'
