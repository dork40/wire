#!/bin/sh
# audio_lab.sh <command...> : runs a command with a sound server of its own that has no real devices: /dev/snd is empty
# in here, so nothing can be heard or recorded. Two virtual pairs: what is played to "far" can be recorded from
# "far.monitor", and the same with "room". Everything ends with the command.
if [ -z "$WIRE_AUDIO_LAB" ]; then
    exec env WIRE_AUDIO_LAB=1 unshare -rm --pid --fork --kill-child --mount-proc dbus-run-session -- sh "$0" "$@"
fi
set -e
mount -t tmpfs tmpfs /dev/snd
[ -z "$(ls /dev/snd)" ] || exit 9
home=$(mktemp -d)
export XDG_RUNTIME_DIR="$home" XDG_CONFIG_HOME="$home/config" XDG_STATE_HOME="$home/state" PIPEWIRE_RUNTIME_DIR="$home"
unset PIPEWIRE_REMOTE
export PULSE_SERVER="unix:$home/pulse/native"
chmod 700 "$home"
pipewire >"$home/pipewire.log" 2>&1 &
sleep 0.5
wireplumber >"$home/wireplumber.log" 2>&1 &
pipewire-pulse >"$home/pulse.log" 2>&1 &
for _ in $(seq 50); do pactl info >/dev/null 2>&1 && break; sleep 0.1; done
# Right after the start the server sometimes answers "Not supported".
for name in far room; do
    for _ in $(seq 50); do pactl load-module module-null-sink sink_name=$name >/dev/null 2>&1 && break; sleep 0.1; done
done
pactl list short sinks | grep -q room
pactl set-default-sink far
pactl set-default-source room.monitor
sleep 0.3
code=0
"$@" || code=$?
rm -rf "$home"
exit $code
