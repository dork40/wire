# Desktops without a screen, to test capturing on them. Used by desktop-test.sh.
FROM docker.io/library/archlinux:latest
RUN pacman -Syu --noconfirm --needed gnome-shell xdg-desktop-portal-gnome xdg-desktop-portal-kde xdg-desktop-portal \
        kwin xorg-server-xvfb xorg-xrandr xorg-xwayland mesa libva-mesa-driver ffmpeg pipewire wireplumber gjs \
        ttf-dejavu dbus python-gobject weston xterm openbox at-spi2-core python-atspi python-dbusmock evolution-data-server xorg-xauth libxcomposite mesa-utils && pacman -Scc --noconfirm
# The right to run ahead of others, which a container may not give; the program does not start with it.
RUN dbus-uuidgen --ensure; setcap -r /usr/bin/kwin_wayland || true
