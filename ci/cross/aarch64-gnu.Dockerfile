# aarch64 cross image for the shipped Linux arm64 prebuilds (cross-rs): x86_64
# host, aarch64 target. We reuse the cross-rs image only for its CMake
# toolchain file (cross points CMAKE_TOOLCHAIN_FILE at /opt/toolchain.cmake).
#
# Why ubuntu:24.04 (GCC 13, glibc 2.39 arm64 sysroot): lbug >= 0.23 needs
# libstdc++ 13. The crate's C++ bridge compiles lbug.hpp, which includes
# <format>, and GCC 11/12 do not ship it. No GCC 13 aarch64 *cross* toolchain
# exists for 22.04: the jammy archive stops at gcc-12-cross, and
# ubuntu-toolchain-r/test has native gcc-13 for jammy but no cross packages.
# The prebuilt aarch64 liblbug.a also imports __cxa_call_terminate
# (CXXABI_1.3.15, GCC 14's libstdc++), so a GCC 12 runtime (Ubuntu 22.04,
# Debian 12) could not load the result anyway.
# The previous base was ubuntu:22.04 (gcc-11, glibc 2.35), which lbug 0.14
# compiled with.
#
# Target floor: the same as x86_64-gnu.Dockerfile. It is recorded in
# ci/linux-glibc-floor.txt and asserted on every shipped artifact by
# ci/assert-glibc-floor.sh; changing this base image means updating both.
#
# lbug links OpenSSL 3 for the target, so libssl-dev:arm64 comes from
# ports.ubuntu.com (multiarch). The amd64 libssl-dev stays for host build
# scripts (ort-sys's download path). lbug picks its prebuilt archive by the
# build *host's* arch, so the workflows pre-seed the aarch64 one
# (ci/lbug/prefetch-cross.sh, LBUG_PREBUILT_CACHE_DIR).
FROM ghcr.io/cross-rs/aarch64-unknown-linux-gnu:main AS crossbase

FROM ubuntu:24.04
COPY --from=crossbase /opt/toolchain.cmake /opt/toolchain.cmake
ENV DEBIAN_FRONTEND=noninteractive
# Cross toolchain env that cross-rs's stock images normally bake in. Without
# these, Rust target links and cc-rs C builds fall back to the host gcc/ld and
# fail with "Relocations in generic ELF (EM: 183) / file in wrong format".
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++ \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
    CROSS_TOOLCHAIN_PREFIX=aarch64-linux-gnu- \
    CROSS_SYSROOT=/usr/aarch64-linux-gnu
# noble's ubuntu.sources (deb822) points at archive/security.ubuntu.com, which
# carry amd64 only; pin that stanza to amd64 and add ports.ubuntu.com for arm64.
RUN dpkg --add-architecture arm64 && \
    sed -i '/^Types: deb$/a Architectures: amd64' /etc/apt/sources.list.d/ubuntu.sources && \
    printf '%s\n' 'Types: deb' 'URIs: http://ports.ubuntu.com/ubuntu-ports/' \
        'Suites: noble noble-updates noble-security' 'Components: main universe' \
        'Architectures: arm64' 'Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg' \
        > /etc/apt/sources.list.d/ubuntu-ports-arm64.sources && \
    apt-get update && \
    apt-get install --assume-yes --no-install-recommends \
        build-essential crossbuild-essential-arm64 cmake pkg-config libssl-dev libssl-dev:arm64 \
        curl unzip ca-certificates && \
    curl -fsSL https://github.com/protocolbuffers/protobuf/releases/download/v25.1/protoc-25.1-linux-x86_64.zip -o /tmp/protoc.zip && \
    unzip -o /tmp/protoc.zip -d /usr/local bin/protoc 'include/*' && \
    chmod +x /usr/local/bin/protoc && \
    protoc --version && \
    aarch64-linux-gnu-g++ --version | head -1 && \
    rm -rf /var/lib/apt/lists/* /tmp/protoc.zip
