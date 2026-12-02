#!/usr/bin/env bash
# Build the Ladybug engine that `.cargo/config.toml` pins, from source.
#
# Usage: scripts/build-lbug-engine.sh [<repo root>]
#
# Temporary (SDK-1694 F5): no Ladybug release contains the pre-0.15 catalog
# fixes yet (https://github.com/LadybugDB/ladybug/pull/1743 and
# https://github.com/LadybugDB/ladybug/pull/1744), so cognee links an engine
# built from a pinned LadybugDB `main` commit instead of a release prebuilt.
# Once a release contains them, delete this script and go back to
# `LBUG_VERSION`; docs/build/lbug-rebuilds.md ("Linking a Ladybug main
# commit") lists the exact swap.
#
# The pin lives in one place: the `LBUG_LIBRARY_DIR` entry of the repo's
# `.cargo/config.toml`, `.lbug-engine/<40-hex LadybugDB commit>/lib`. This
# script reads the commit from that path, so there is nothing to keep in step.
# It defaults to the repo this script belongs to; the closed cognee-cloud-rs
# workspace passes its own root, whose config points into the submodule.
#
# What it does, once per commit and machine:
#   1. fetch that one commit of https://github.com/LadybugDB/ladybug (no
#      submodules: the engine needs none of them);
#   2. configure it the way upstream's release workflow builds its static
#      archive (precompiled-bin-workflow.yml): Release, no shell, the
#      single-file header, and on Linux LBUG_LOCALIZE_STATIC_SYMBOLS=TRUE;
#   3. install liblbug.a, lbug.hpp and lbug.h into the cache, then link
#      `<repo root>/.lbug-engine/<commit>` to it.
#
# LBUG_LOCALIZE_STATIC_SYMBOLS is what keeps the source build linkable: the
# archive bundles zstd/lz4 (and brotli, simsimd, CRoaring, yyjson) under their
# ordinary names, and a binary that also links LanceDB's zstd-sys / lz4-sys
# fails with `rust-lld: duplicate symbol: ZSTD_*` otherwise. lbug's own
# `LBUG_BUILD_FROM_SOURCE` path (the crate's build.rs running CMake) does not
# pass that option, which is why cognee does not use it here.
#
# Environment:
#   COGNEE_LBUG_ENGINE_CACHE  cache root (default
#                             ${XDG_CACHE_HOME:-$HOME/.cache}/cognee/lbug-engine);
#                             one finished engine is ~0.2 GiB.
#   COGNEE_LBUG_ENGINE_JOBS   build parallelism (default: nproc).
#   COGNEE_LBUG_ENGINE_KEEP_BUILD=1  keep the source and CMake build trees.
#   COGNEE_LBUG_ENGINE_NO_LINK=1     build into the cache only; do not touch
#                             `.lbug-engine/` (a container build that points
#                             LBUG_LIBRARY_DIR / LBUG_INCLUDE_DIR at the cache
#                             itself, as e2e-cross-sdk/build-rust-binaries.sh).
#   COGNEE_LBUG_ENGINE_LD     GNU ld for the symbol localization (Linux), when
#                             `ld.bfd` / `ld` on PATH are not GNU ld.
#   OPENSSL_ROOT_DIR, CC, CXX are passed through to CMake.
# Needs git, cmake (>= 3.15), a C++20 compiler (GCC 13+ / recent clang), Python
# 3.9+, OpenSSL 3 headers, and ninja when available (make otherwise). Linux
# and macOS only.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "${1:-$script_dir/..}" && pwd)"
config="$repo_root/.cargo/config.toml"

if [[ ! -f "$config" ]]; then
    echo "build-lbug-engine: no $config" >&2
    exit 2
fi

# The LBUG_LIBRARY_DIR line, e.g.
#   LBUG_LIBRARY_DIR = { value = ".lbug-engine/<sha>/lib", relative = true, ... }
lib_line="$(grep -E '^[[:space:]]*LBUG_LIBRARY_DIR[[:space:]]*=' "$config" || true)"
if [[ -z "$lib_line" ]]; then
    echo "build-lbug-engine: $config has no LBUG_LIBRARY_DIR entry; nothing to build" >&2
    echo "(the engine is then the release prebuilt LBUG_VERSION names)" >&2
    exit 0
fi
lib_rel="$(sed -nE 's/.*value[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' <<<"$lib_line")"
rev="$(sed -nE 's#(^|.*/)\.lbug-engine/([0-9a-f]{40})/lib$#\2#p' <<<"$lib_rel")"
if [[ -z "$rev" ]]; then
    echo "build-lbug-engine: cannot read a 40-hex commit from LBUG_LIBRARY_DIR = \"$lib_rel\"" >&2
    echo "expected <prefix>/.lbug-engine/<commit>/lib" >&2
    exit 2
fi
link_path="$repo_root/${lib_rel%/lib}"

cache_root="${COGNEE_LBUG_ENGINE_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/cognee/lbug-engine}"
engine="$cache_root/$rev"

link_engine() {
    if [[ "${COGNEE_LBUG_ENGINE_NO_LINK:-0}" == 1 ]]; then
        return
    fi
    mkdir -p "$(dirname "$link_path")"
    if [[ -L "$link_path" || -e "$link_path" ]]; then
        if [[ "$(readlink "$link_path" 2>/dev/null || true)" == "$engine" ]]; then
            return
        fi
        rm -rf "$link_path"
    fi
    ln -s "$engine" "$link_path"
}

if [[ -f "$engine/.complete" ]]; then
    link_engine
    echo "build-lbug-engine: Ladybug $rev already built at $engine"
    exit 0
fi

case "$(uname -s)" in
    Linux) localize=TRUE ;;
    Darwin) localize=FALSE ;; # ELF only; ld64 keeps the first copy instead of failing
    *)
        echo "build-lbug-engine: unsupported host $(uname -s); see docs/build/lbug-rebuilds.md" >&2
        exit 2
        ;;
esac

mkdir -p "$cache_root"
# Two cold-cache runs for one commit (two worktrees, or the OSS and closed
# check_all.sh started together) must not share a source and CMake tree.
# With flock(1), the second waits for the first and then finds the engine
# built; without it (macOS has none by default), each run builds in a work
# directory of its own and the first to finish installs.
if command -v flock >/dev/null 2>&1; then
    exec 9>"$cache_root/.lock-$rev"
    if ! flock -n 9; then
        echo "build-lbug-engine: another run is building Ladybug $rev; waiting for it"
        flock 9
    fi
    if [[ -f "$engine/.complete" ]]; then
        link_engine
        echo "build-lbug-engine: Ladybug $rev already built at $engine"
        exit 0
    fi
    work="$cache_root/.work-$rev"
else
    work="$cache_root/.work-$rev.$$"
fi
src="$work/src"
build="$work/build"
stage="$work/install"
rm -rf "$stage"
mkdir -p "$src" "$build"

if [[ ! -f "$src/CMakeLists.txt" ]] || [[ "$(git -C "$src" rev-parse HEAD 2>/dev/null)" != "$rev" ]]; then
    echo "build-lbug-engine: fetching LadybugDB/ladybug $rev"
    rm -rf "$src"
    git init -q "$src"
    git -C "$src" fetch -q --depth 1 https://github.com/LadybugDB/ladybug.git "$rev"
    git -C "$src" -c advice.detachedHead=false checkout -q FETCH_HEAD
fi

generator=()
if command -v ninja >/dev/null 2>&1; then
    generator=(-G Ninja)
fi
launcher=()
if command -v ccache >/dev/null 2>&1; then
    launcher=(-DCMAKE_C_COMPILER_LAUNCHER=ccache -DCMAKE_CXX_COMPILER_LAUNCHER=ccache)
fi
openssl=()
if [[ -n "${OPENSSL_ROOT_DIR:-}" ]]; then
    openssl=("-DOPENSSL_ROOT_DIR=$OPENSSL_ROOT_DIR")
fi
# The localization step partially links the archive with `ld -r
# --force-group-allocation`, which only GNU ld implements. A host can make
# `ld` (and even `ld.bfd`) mold: CI's setup-mold `make-default` overwrites the
# file `ld` resolves to. So take the first candidate that reports GNU ld:
# COGNEE_LBUG_ENGINE_LD, then ld.bfd, then ld; fail clearly if none does.
# (mold prints "mold … (compatible with GNU ld)", hence the anchor.)
linker=()
if [[ "$localize" == TRUE ]]; then
    for candidate in "${COGNEE_LBUG_ENGINE_LD:-}" ld.bfd "$(uname -m)-linux-gnu-ld.bfd" ld; do
        [[ -n "$candidate" ]] || continue
        path="$(command -v "$candidate" 2>/dev/null || true)"
        if [[ -n "$path" ]] && "$path" --version 2>/dev/null | head -1 | grep -q "^GNU ld"; then
            linker=("-DCMAKE_LINKER:FILEPATH=$path")
            break
        fi
    done
    if [[ ${#linker[@]} -eq 0 ]]; then
        echo "build-lbug-engine: no GNU ld found (ld is not GNU ld, e.g. mold); point" >&2
        echo "COGNEE_LBUG_ENGINE_LD at one (binutils' ld.bfd)" >&2
        exit 2
    fi
fi
jobs="${COGNEE_LBUG_ENGINE_JOBS:-$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)}"

echo "build-lbug-engine: building Ladybug $rev (Release, localize=$localize, -j $jobs)"
cmake -S "$src" -B "$build" "${generator[@]}" "${launcher[@]}" "${openssl[@]}" "${linker[@]}" \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_INSTALL_PREFIX="$stage" \
    -DBUILD_SHELL=OFF \
    -DBUILD_SHARED_LBUG=OFF \
    -DBUILD_STATIC_LBUG=ON \
    -DBUILD_SINGLE_FILE_HEADER=ON \
    -DAUTO_UPDATE_GRAMMAR=OFF \
    -DLBUG_LOCALIZE_STATIC_SYMBOLS="$localize"
cmake --build "$build" --parallel "$jobs"
cmake --install "$build"

# Same layout as the release prebuilt: one directory with the archive and both
# headers; lbug's build.rs takes it through LBUG_LIBRARY_DIR + LBUG_INCLUDE_DIR.
out="$work/engine"
rm -rf "$out"
mkdir -p "$out/lib" "$out/include"
lib_file="$(find "$stage" -name liblbug.a -print -quit)"
if [[ -z "$lib_file" ]]; then
    echo "build-lbug-engine: no liblbug.a under $stage" >&2
    exit 1
fi
cp -L "$lib_file" "$out/lib/"
cp "$stage/include/lbug.hpp" "$stage/include/lbug.h" "$out/include/"
if [[ "$localize" == TRUE ]] && nm -g --defined-only "$out/lib/liblbug.a" 2>/dev/null \
    | grep -qE ' [TDBR] (ZSTD_compressBound|LZ4_compress_default)$'; then
    echo "build-lbug-engine: zstd/lz4 symbols are still global in liblbug.a" >&2
    exit 1
fi
printf '%s\n' "$rev" >"$out/.complete"

# Under the lock nothing else installs this commit; without it, a run that
# finished first wins and this build is discarded.
if [[ -f "$engine/.complete" ]]; then
    rm -rf "$out"
else
    rm -rf "$engine"
    mv "$out" "$engine"
fi
if [[ "${COGNEE_LBUG_ENGINE_KEEP_BUILD:-0}" != 1 ]]; then
    rm -rf "$work"
fi
link_engine
echo "build-lbug-engine: Ladybug $rev installed at $engine"
