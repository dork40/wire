#!/bin/sh
# Builds wire-rs in a container with glibc 2.28, so that it starts on every distribution since 2019, for every x86-64.
# The result: rust/target/dist/wire-rs-linux-x86_64 and its .sha256
set -eu
cd "$(dirname "$0")/../.."
mkdir -p rust/target/dist
podman build -q -t wire-rs-build - <<'END'
FROM docker.io/library/almalinux:8
RUN dnf install -y --enablerepo=powertools gcc-toolset-13-gcc-c++ gcc-toolset-13-libstdc++-devel cmake make clang-devel perl pkgconf
RUN curl --proto =https --tlsv1.2 -fsS https://sh.rustup.rs | sh -s -- -y --profile minimal
# Only its headers are used and nothing of it ends up in the program, but its build wants to find the libraries. The version
# has to be the one of the bindings (ffmpeg-sys-next). The checksum was taken after checking FFmpeg's signature.
RUN curl -fsSO https://ffmpeg.org/releases/ffmpeg-9.0.1.tar.xz && \
    echo "cf38e0e28c7e5605942c4a77755349b0145804a397af37eb1fb4c77cb237f635  ffmpeg-9.0.1.tar.xz" | sha256sum -c && \
    tar xf ffmpeg-9.0.1.tar.xz && cd ffmpeg-9.0.1 && . /opt/rh/gcc-toolset-13/enable && \
    ./configure --prefix=/usr/local --disable-everything --disable-autodetect --disable-programs --disable-doc \
        --disable-x86asm --enable-shared --disable-static && nice make -j4 && make install
ENV PKG_CONFIG_PATH=/usr/local/lib/pkgconfig
ENV PATH=/opt/rh/gcc-toolset-13/root/usr/bin:/root/.cargo/bin:/usr/bin:/bin
END
# The project is read-only in there; crates and objects stay in volumes for the next build.
podman run --rm --security-opt label=disable -v "$PWD:/wire:ro" -v "$PWD/rust/target/dist:/out" \
    -v wire-rs-target:/target -v wire-rs-crates:/root/.cargo/registry \
    -e CARGO_TARGET_DIR=/target -e RUSTFLAGS="-C target-cpu=x86-64" -w /wire/rust wire-rs-build sh -euc '
    nice cargo build --locked --release -j4 -p wire-cli
    cp /target/release/wire-rs /out/wire-rs-linux-x86_64
    strip /out/wire-rs-linux-x86_64
    needed=$(objdump -T /out/wire-rs-linux-x86_64 | grep -o "GLIBC_[0-9.]*" | sort -Vu | tail -1)
    ! ldd /out/wire-rs-linux-x86_64 | grep -E "libav|libstdc"
    echo "needs $needed"
    [ "$(printf "%s\nGLIBC_2.28\n" "$needed" | sort -V | tail -1)" = GLIBC_2.28 ]'
cd rust/target/dist
sha256sum wire-rs-linux-x86_64 >wire-rs-linux-x86_64.sha256
ls -l wire-rs-linux-x86_64
