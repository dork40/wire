#!/bin/sh
# Installs the result of build-linux.sh in fresh containers, without a network, and uses it there without a server.
# Images: the arguments, or the ones below.
set -eu
cd "$(dirname "$0")/../.."
[ $# -gt 0 ] || set -- debian:11 debian:12 debian:13 ubuntu:20.04 ubuntu:22.04 ubuntu:24.04 almalinux:8 fedora:latest archlinux:latest
for image; do
    case $image in */*) ;; *) image=docker.io/library/$image ;; esac
    podman pull -q "$image" >/dev/null
    podman run --rm --network none --security-opt label=disable -v "$PWD:/wire:ro" "$image" sh -euc '
        fail() { echo "FAILED: $1"; exit 1; }
        ! command -v python3 >/dev/null || echo "(this image has Python)"
        mkdir -p ~/.local/bin; echo "the Python one" >~/.local/bin/wire
        dist=/wire/rust/target/dist/wire-rs-linux-x86_64
        sh /wire/install-wire-rs.sh $dist >/tmp/first
        sh /wire/install-wire-rs.sh $dist >/tmp/second # an update
        [ "$(cat ~/.local/bin/wire)" = "the Python one" ] || fail "it touched wire"
        [ "$(ls -A ~/.local/bin | tr "\n" " ")" = "wire wire-rs " ] || fail "left something behind"
        cp $dist /tmp/bad; echo x >>/tmp/bad; cp $dist.sha256 /tmp/bad.sha256
        ! sh /wire/install-wire-rs.sh /tmp/bad 2>/dev/null || fail "accepted a damaged program"
        ! sh /wire/install-wire-rs.sh http://127.0.0.1/x 2>/dev/null || fail "accepted http"
        [ "$(sha256sum <$dist)" = "$(sha256sum <~/.local/bin/wire-rs)" ] || fail "another program"
        export WIRE_NO_UPDATE_CHECK=1
        printf "%s\n" "/private 127.0.0.1:1" "/signup inbox1" "a long password" "a long password" "/login inbox1" \
            "a long password" /identity /diagnose "/search x" /quit | ~/.local/bin/wire-rs >/tmp/out 2>&1
        for text in "made user inbox1" "signed in as inbox1" "WIRE DIAGNOSTICS" "no saved messages match"; do
            grep -q "$text" /tmp/out || { cat /tmp/out; fail "no $text"; }
        done
        . /etc/os-release; echo "ok: $PRETTY_NAME, $(ldd --version | head -1)"; grep "^media:" /tmp/out'
done
