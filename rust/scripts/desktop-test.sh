#!/bin/sh
# desktop-test.sh kde|gnome|x11 <command...> : runs a command on a desktop without a screen, inside a container that sees
# nothing of the desktop of whoever runs this: no display, no sound, no session bus. It has the graphics card.
#
#   desktop-test.sh kde target/debug/examples/capture portal window gpu 10
#
# Dialogs for sharing are answered by desktop-click.py. The first run needs the image:
#   podman build -t wire-rs-desktops -f scripts/desktops.Containerfile .
set -eu
if [ -z "${WIRE_DESKTOP_LAB:-}" ]; then
    cd "$(dirname "$0")/.."
    codec=$PWD/target/openh264
    exec podman run --rm --init --network none --device /dev/dri --security-opt label=disable --shm-size 1g \
        -e WIRE_DESKTOP_LAB=1 -e WIRE_DEBUG="${WIRE_DEBUG:-}" -e WIRE_SOFTWARE_VIDEO -e CARD="${CARD:-120}" -e LINES="${LINES:-15}" -e WP="${WP:-}" -e NO_CLICK="${NO_CLICK:-}" -e SCALE="${SCALE:-}" \
        -e WIRE_OPENH264=/codec -v "$codec:/codec:ro" -v "$PWD:$PWD:ro" -w "$PWD" wire-rs-desktops sh scripts/desktop-test.sh "$@"
fi

[ "$#" -ge 2 ] || { echo "see the top of this file"; exit 2; }
if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]; then
    mkdir -p /run/dbus && dbus-daemon --system --fork
    exec dbus-run-session -- sh "$0" "$@"
fi
desktop=$1
shift
log=/tmp/log
mkdir -p $log /tmp/run /tmp/.X11-unix
chmod 700 /tmp/run
chmod 1777 /tmp/.X11-unix
export XDG_RUNTIME_DIR=/tmp/run QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1 QT_ACCESSIBILITY=1 XDG_SESSION_TYPE=wayland

start() { # <name> <command...>
    name=$1
    shift
    "$@" >"$log/$name" 2>&1 &
}
wait_for() { # <file>
    for _ in $(seq 100); do [ -e "$1" ] && return 0; sleep 0.1; done
    echo "no $1"
    tail -n 20 $log/*
    exit 1
}

case $desktop in
x11)
    # Its only monitor has this size, whatever the screen has.
    start xvfb Xvfb :7 -screen 0 1280x1024x24 -nolisten tcp
    wait_for /tmp/.X11-unix/X7
    export DISPLAY=:7 XDG_SESSION_TYPE=x11
    start openbox openbox
    sleep 1
    exec "$@"
    ;;
kde)
    export XDG_CURRENT_DESKTOP=KDE
    start pipewire pipewire
    start wireplumber env WIREPLUMBER_DEBUG="${WP:-2}" wireplumber
    start desktop kwin_wayland --virtual --width 1920 --height 1080 --scale "${SCALE:-1}" --socket wayland-7 --no-lockscreen
    portal=xdg-desktop-portal-kde
    ;;
gnome)
    export XDG_CURRENT_DESKTOP=GNOME
    start pipewire pipewire
    start wireplumber env WIREPLUMBER_DEBUG="${WP:-2}" wireplumber
    # GNOME does not start without a login manager; this one only pretends.
    start login python3 -m dbusmock --system --template logind
    sleep 1
    start desktop gnome-shell --headless --wayland --no-x11 --virtual-monitor "1920x1080@60${SCALE:+@$SCALE}" --wayland-display wayland-7
    portal=xdg-desktop-portal-gnome
    ;;
*)
    echo "kde, gnome or x11"
    exit 2
    ;;
esac
wait_for $XDG_RUNTIME_DIR/wayland-7
export WAYLAND_DISPLAY=wayland-7
dbus-update-activation-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_RUNTIME_DIR XDG_SESSION_TYPE QT_LINUX_ACCESSIBILITY_ALWAYS_ON
sleep 2
start atspi /usr/lib/at-spi-bus-launcher --launch-immediately
gsettings set org.gnome.desktop.interface toolkit-accessibility true 2>/dev/null || true
sleep 0.5
start portal-desktop /usr/lib/$portal
sleep 1
start portal /usr/lib/xdg-desktop-portal
start card target/debug/examples/testcard "WIRE TEST card" "$CARD"
sleep 2
[ -n "${NO_CLICK:-}" ] || start click python3 scripts/desktop-click.py
code=0
"$@" || code=$?
if [ $code != 0 ] || [ -n "${WIRE_DEBUG:-}" ]; then tail -n "${LINES:-15}" $log/*; fi
exit $code
