#!/usr/bin/env bash
#
# Put Ladybug's prebuilt liblbug for <rust-target> where lbug's build.rs finds
# it, for the legs where build.rs's own download cannot be used:
#
# - the `cross` Linux legs whose build host is not the target arch.
#   lbug's build.rs downloads its prebuilt archive with
#   scripts/download-liblbug.sh, which picks the archive by the *build host's*
#   `uname -m`. In the x86_64 cross container that is
#   liblbug-static-linux-x86_64-*, whatever the Rust target, so an aarch64
#   build compiles against the right header but links the wrong arch.
# - the native Windows legs (x86_64-pc-windows-msvc). Both of lbug 0.23's
#   Windows downloaders fail on GitHub's windows runners: download-liblbug.sh
#   (run by Git Bash's `sh`) needs `unzip`, which Git for Windows does not
#   ship ("unzip: command not found", exit 127), and download_lbug.ps1 (run by
#   Windows PowerShell 5.1) dies in `Expand-Archive` ("Cannot find an overload
#   for ExtractToDirectory and the argument count: 3"). build.rs then falls
#   back to a source build, which does not compile under MSVC (windows.h's
#   min/max macros, C2589 in src/lbug_rs.cpp) and would export the bundled
#   zstd/lz4 symbols anyway (see LBUG_VERSION in .cargo/config.toml).
#
# build.rs skips the download when
#     $LBUG_PREBUILT_CACHE_DIR/version-<LBUG_VERSION>-<variant>/lib/liblbug.a   (Linux)
#     $LBUG_PREBUILT_CACHE_DIR/version-<LBUG_VERSION>/lib/lbug.lib              (Windows)
# exists; this script fills that directory with the target's archive. The
# build step then exports LBUG_PREBUILT_CACHE_DIR (passed into the container
# by bindings/Cross.toml and capi/Cross.toml on the cross legs).
#
# Unlike ci/ort/prefetch.sh this fails hard: without it the build is certain
# to fail at link time, a quarter of an hour later, with a less obvious error.
#
# Usage: prefetch-cross.sh <rust-target> <cache-dir>
set -euo pipefail

TARGET="${1:?usage: prefetch-cross.sh <rust-target> <cache-dir>}"
CACHE_DIR="${2:?usage: prefetch-cross.sh <rust-target> <cache-dir>}"

variant="${LBUG_LINUX_VARIANT:-compat}"
case "$TARGET" in
	aarch64-unknown-linux-gnu) arch=aarch64 machine=AArch64 ;;
	x86_64-unknown-linux-gnu) arch=x86_64 machine='Advanced Micro Devices X86-64' ;;
	x86_64-pc-windows-msvc) arch=x86_64 machine= ;;
	*) echo "lbug-prefetch: no Ladybug archive for '$TARGET'" >&2; exit 1 ;;
esac
case "$TARGET" in
	*-windows-*)
		# build.rs adds no variant suffix off Linux; the archive is a zip.
		key_suffix='' asset="liblbug-static-windows-$arch.zip" lib=lbug.lib ;;
	*)
		key_suffix="-$variant" asset="liblbug-static-linux-$arch-$variant.tar.gz" lib=liblbug.a ;;
esac

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# One source of truth for the engine version: the [env] pin build.rs reads.
version="$(sed -nE 's/^LBUG_VERSION *= *\{ *value *= *"([^"]+)".*/\1/p' "$ROOT/.cargo/config.toml")"
[ -n "$version" ] || { echo "lbug-prefetch: LBUG_VERSION not found in .cargo/config.toml" >&2; exit 1; }

dest="$CACHE_DIR/version-$version$key_suffix/lib"
if [ -f "$dest/$lib" ] && [ -f "$dest/lbug.hpp" ]; then
	echo "lbug-prefetch: $dest already holds $lib; nothing to do"
	exit 0
fi

url="https://github.com/${LBUG_GITHUB_REPOSITORY:-LadybugDB/ladybug}/releases/download/v$version/$asset"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "lbug-prefetch: fetching $url"
curl -fsSL --retry 3 --retry-delay 5 -o "$tmp/$asset" "$url"
mkdir -p "$tmp/x"
case "$asset" in
	# No `unzip` in Git for Windows; Python's zipfile is on every runner.
	# (MSYS turns the /tmp-style paths into Windows ones for python.exe.)
	*.zip)
		py=
		for cand in python python3; do
			if "$cand" -c 'import zipfile' >/dev/null 2>&1; then py=$cand; break; fi
		done
		[ -n "$py" ] || { echo "lbug-prefetch: need python to unpack $asset" >&2; exit 1; }
		"$py" -c 'import sys, zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])' "$tmp/$asset" "$tmp/x" ;;
	*) tar xzf "$tmp/$asset" -C "$tmp/x" ;;
esac
[ -f "$tmp/x/$lib" ] && [ -f "$tmp/x/lbug.hpp" ] ||
	{ echo "lbug-prefetch: $asset lacks $lib / lbug.hpp" >&2; exit 1; }
if [ -n "$machine" ] && command -v readelf >/dev/null; then
	readelf -h "$tmp/x/liblbug.a" | grep -q "Machine: *$machine" ||
		{ echo "lbug-prefetch: $asset is not a $machine archive" >&2; exit 1; }
fi

mkdir -p "$dest"
cp -R "$tmp/x/." "$dest/"
echo "lbug-prefetch: installed $asset (v$version) at $dest"
