#!/bin/sh
# wine-test.sh <program.exe> [arguments] : runs a Windows build under Wine on the laptop, silent and without any window: no display,
# sound only from audio_lab.sh (virtual devices, /dev/snd is empty), no webcam (/dev/video* hidden), Wine folder of its own.
lab=$(dirname "$(realpath "$0")")/../crates/wire-voice/tests/audio_lab.sh
export WINEPREFIX=$HOME/.cache/wire-rs-wine WINEDEBUG=${WINEDEBUG:--all} WINEDLLOVERRIDES="${WITHOUT:+$WITHOUT=d;}winemenubuilder.exe=d;mscoree=d;mshtml=d;explorer.exe="
unset DISPLAY WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE WIRE_AUDIO_LAB
exec nice timeout "${LIMIT:-240}" sh "$lab" sh -c 'pactl set-default-source far.monitor; for d in /dev/video*; do [ -e "$d" ] && mount --bind /dev/null "$d"; done; wine "$@"; code=$?; wineserver -k; exit $code' sh "$@"
