#!/bin/sh
# Installs the result of build-linux.sh in fresh containers, without a network, over a made-up Wire 1.x, and uses it there
# without a server. Images: the arguments, or the ones below.
set -eu
cd "$(dirname "$0")/../.."
[ $# -gt 0 ] || set -- archlinux:latest ubuntu:22.04 ubuntu:24.04 debian:12 fedora:latest
# Signed with a key made for this.
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
release=$work/release; mkdir "$release"
cp rust/target/dist/wire-linux-x86_64 "$release"
openssl genpkey -algorithm ed25519 -out "$work/key" 2>/dev/null
version=$(sed -n 's/^version = "\(.*\)"/\1/p' rust/Cargo.toml | head -1)
{ echo "wire $version"; (cd "$release" && sha256sum wire-linux-x86_64); } >"$work/sums"; mv "$work/sums" "$release/SHA256SUMS"
{ printf 'wire-files-v1\000'; cat "$release/SHA256SUMS"; } >"$work/signed"
openssl pkeyutl -sign -inkey "$work/key" -rawin -in "$work/signed" | openssl base64 -A >"$release/SHA256SUMS.sig"
public=$(openssl pkey -in "$work/key" -pubout -outform DER | tail -c 32 | openssl base64 -A)
chmod -R a+rX "$work"
for image; do
    case $image in */*) ;; *) image=docker.io/library/$image ;; esac
    podman pull -q "$image" >/dev/null
    podman run --rm --network none --security-opt label=disable -e WIRE_RELEASE_KEY="$public" -e VERSION="$version" \
        -v "$PWD:/wire:ro" -v "$release:/release:ro" "$image" sh -euc '
        fail() { echo "FAILED: $1"; exit 1; }
        install() { sh /wire/install-wire.sh "$@"; }
        export WIRE_NO_UPDATE_CHECK=1
        data=~/.local/share/wire; bin=~/.local/bin

        # Wire 1.x as pipx leaves it, with data in it.
        venv=~/.local/share/pipx/venvs/wire-messenger
        mkdir -p $venv/bin $bin $data; echo old >$venv/bin/wire; echo old >$venv/bin/wire-server
        ln -s $venv/bin/wire $bin/wire; ln -s $venv/bin/wire-server $bin/wire-server
        echo "{\"notifications\": false}" >$data/settings.json; echo key >$data/ann.key; chmod 600 $data/*

        # What must not change anything.
        before=$(find ~ | sort)
        cp -r /release /tmp/bad; echo x >>/tmp/bad/wire-linux-x86_64
        ! install /tmp/bad 2>/tmp/said || fail "accepted a damaged program"
        grep -q checksum /tmp/said || fail "said $(cat /tmp/said)"
        if command -v openssl >/dev/null; then
            cp -r /release /tmp/forged; sed -i "1s/.*/wire 9.9.9/" /tmp/forged/SHA256SUMS
            ! install /tmp/forged 2>/tmp/said || fail "accepted a forged list"
            grep -q signature /tmp/said || fail "said $(cat /tmp/said)"
        fi
        ! install http://127.0.0.1/x 2>/dev/null || fail "accepted http"
        [ "$(find ~ | sort)" = "$before" ] || fail "a refused program changed something"

        install /release >/tmp/first
        [ ! -e $venv ] && [ ! -L $bin/wire ] && [ ! -e $bin/wire-server ] || fail "1.x is still there"
        [ "$(cat $data-before-2.0/ann.key)" = key ] && [ "$(stat -c %a $data-before-2.0)" = 700 ] || fail "no copy of the data"
        [ "$(cat $data/ann.key)" = key ] || fail "data gone"
        install /release >/tmp/second # an update
        [ "$(ls -A $bin | tr "\n" " ")" = "wire " ] || fail "left something behind"
        [ ! -e $data-before-2.0-2 ] || fail "copied again without a reason"
        [ "$($bin/wire --version)" = "wire $VERSION" ] || fail "version"

        printf "%s\n" "/private 127.0.0.1:1" "/signup inbox1" "a long password" "a long password" "/login inbox1" \
            "a long password" /identity /diagnose "/search x" /quit | $bin/wire >/tmp/out 2>&1
        for text in "made user inbox1" "signed in as inbox1" "WIRE DIAGNOSTICS" "no saved messages match"; do
            grep -q "$text" /tmp/out || { cat /tmp/out; fail "no $text"; }
        done
        grep -q "\"notifications\": *false" $data/settings.json || fail "settings lost"
        . /etc/os-release; echo "ok: $PRETTY_NAME, $(ldd --version | head -1)$(command -v openssl >/dev/null || echo ", no openssl")"'
done
