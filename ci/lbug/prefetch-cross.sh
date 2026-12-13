#!/usr/bin/env bash
#
# Put Ladybug's prebuilt liblbug for <rust-target> where lbug's build.rs finds
# it, for the `cross` Linux legs whose build host is not the target arch.
#
# lbug's build.rs downloads its prebuilt archive with scripts/download-liblbug.sh,
# which picks the archive by the *build host's* `uname -m`. In the x86_64 cross
# container that is liblbug-static-linux-x86_64-*, whatever the Rust target, so
# an aarch64 build compiles against the right header but links the wrong arch.
# build.rs skips the download when
#     $LBUG_PREBUILT_CACHE_DIR/version-<LBUG_VERSION>-<variant>/lib/liblbug.a
# exists; this script fills that directory with the target's archive. The
# build step then exports LBUG_PREBUILT_CACHE_DIR (passed into the container
# by bindings/Cross.toml and capi/Cross.toml).
#
# Unlike ci/ort/prefetch.sh this fails hard: without it the build is certain
# to fail at link time, a quarter of an hour later, with a less obvious error.
#
# Usage: prefetch-cross.sh <rust-target> <cache-dir>
set -euo pipefail

TARGET="${1:?usage: prefetch-cross.sh <rust-target> <cache-dir>}"
CACHE_DIR="${2:?usage: prefetch-cross.sh <rust-target> <cache-dir>}"

case "$TARGET" in
	aarch64-unknown-linux-gnu) arch=aarch64 machine=AArch64 ;;
	x86_64-unknown-linux-gnu) arch=x86_64 machine='Advanced Micro Devices X86-64' ;;
	*) echo "lbug-prefetch: no Ladybug Linux archive for '$TARGET'" >&2; exit 1 ;;
esac

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# One source of truth for the engine version: the [env] pin build.rs reads.
version="$(sed -nE 's/^LBUG_VERSION *= *\{ *value *= *"([^"]+)".*/\1/p' "$ROOT/.cargo/config.toml")"
[ -n "$version" ] || { echo "lbug-prefetch: LBUG_VERSION not found in .cargo/config.toml" >&2; exit 1; }
variant="${LBUG_LINUX_VARIANT:-compat}"

dest="$CACHE_DIR/version-$version-$variant/lib"
if [ -f "$dest/liblbug.a" ] && [ -f "$dest/lbug.hpp" ]; then
	echo "lbug-prefetch: $dest already holds liblbug.a; nothing to do"
	exit 0
fi

asset="liblbug-static-linux-$arch-$variant.tar.gz"
url="https://github.com/${LBUG_GITHUB_REPOSITORY:-LadybugDB/ladybug}/releases/download/v$version/$asset"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "lbug-prefetch: fetching $url"
curl -fsSL --retry 3 --retry-delay 5 -o "$tmp/$asset" "$url"
mkdir -p "$tmp/x"
tar xzf "$tmp/$asset" -C "$tmp/x"
[ -f "$tmp/x/liblbug.a" ] && [ -f "$tmp/x/lbug.hpp" ] ||
	{ echo "lbug-prefetch: $asset lacks liblbug.a / lbug.hpp" >&2; exit 1; }
if command -v readelf >/dev/null; then
	readelf -h "$tmp/x/liblbug.a" | grep -q "Machine: *$machine" ||
		{ echo "lbug-prefetch: $asset is not a $machine archive" >&2; exit 1; }
fi

mkdir -p "$dest"
cp -R "$tmp/x/." "$dest/"
echo "lbug-prefetch: installed $asset (v$version) at $dest"
