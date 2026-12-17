#!/usr/bin/env bash
#
# Native-dependency setup for the Windows (x86_64-pc-windows-msvc) release
# legs of capi-release.yml, java-prebuild.yml and ts-prebuild.yml. Run from the
# repo root in Git Bash, after ilammy/msvc-dev-cmd and before `cargo build`.
# Appends the variables the build needs to $GITHUB_ENV.
#
# Usage: prepare-release-build.sh <cargo-target-dir> <rust-target>
#   e.g. prepare-release-build.sh bindings/target x86_64-pc-windows-msvc
#
# 1. ort-sys 2.0.0-rc.13 `copy-dylibs` vs cargo's new build-dir layout.
#    ort's default `copy-dylibs` feature makes ort-sys's build script link the
#    DLLs of the downloaded ONNX Runtime dist (on Windows pyke always ships
#    DirectML.dll) into "the target dir" and its examples/ and deps/
#    subdirectories (build/dynamic_link.rs). It derives that dir as
#    OUT_DIR.ancestors().nth(3), which was target/<triple>/release under the
#    old `build/ort-sys-<hash>/out` layout. Since cargo 1.100 OUT_DIR is
#    `build/ort-sys/<hash>/out`, so it lands on target/<triple>/release/build,
#    whose examples/ and deps/ do not exist: the symlink fails, the copy
#    fallback hits the same missing dir and unwraps
#        dynamic_link.rs:42: Os { code: 3, NotFound }
#    Only Windows dists carry DLLs, so only Windows reaches this. Creating the
#    two dirs lets it finish (it only links DirectML.dll there; nothing reads
#    it). ort-sys rc.14+ derives the dir correctly and skips missing ones, so
#    this step can go when ort is bumped.
#
# 2. lbug's prebuilt engine. lbug's own Windows downloaders fail on the
#    runner, and the archive exports its bundled zstd/lz4/... symbols, which
#    collide with zstd-sys at link time (LNK2005). ci/lbug/prefetch-cross.sh
#    fetches the pinned release archive, renames those symbols, and puts it
#    where build.rs looks first; LBUG_PREBUILT_CACHE_DIR points at it. It
#    needs llvm-nm / llvm-objcopy, which the runner has in C:\Program Files\LLVM.
#
# 3. OpenSSL for lbug. Since lbug 0.22 the Ladybug engine calls OpenSSL
#    (lbug.lib references EVP_*, SSL_*, OPENSSL_init_ssl), and on a static
#    Windows link build.rs emits `rustc-link-lib=dylib=libssl` / `=libcrypto`,
#    finding them via OPENSSL_DIR, else vcpkg. The runner's vcpkg has no
#    OpenSSL installed. Install the x64-windows-static-md triplet (static
#    OpenSSL against the dynamic CRT, matching Rust's msvc default and the /MD
#    the rest of the C/C++ uses) so the shipped library carries OpenSSL
#    instead of needing libssl-3-x64.dll / libcrypto-3-x64.dll on the user's
#    machine. OPENSSL_DIR is read only by lbug's build.rs in this graph
#    (openssl-sys is not built for windows-msvc: native-tls uses schannel).
set -euo pipefail

TARGET_DIR="${1:?usage: prepare-release-build.sh <cargo-target-dir> <rust-target>}"
TARGET="${2:?usage: prepare-release-build.sh <cargo-target-dir> <rust-target>}"
: "${GITHUB_ENV:?GITHUB_ENV is not set (run this in GitHub Actions)}"

case "$TARGET" in
	x86_64-pc-windows-msvc) triplet=x64-windows-static-md ;;
	*) echo "prepare-release-build: unsupported target '$TARGET'" >&2; exit 1 ;;
esac

# Absolute Windows path with forward slashes, which both cargo build scripts
# and MSYS tools accept.
abs() { cygpath -m "$(cd "$1" && pwd)"; }

# 1. ort-sys copy-dylibs destinations.
build_dir="$TARGET_DIR/$TARGET/release/build"
mkdir -p "$build_dir/examples" "$build_dir/deps"
echo "prepare-release-build: created $build_dir/{examples,deps} for ort-sys copy-dylibs"

# 2. lbug prebuilt.
mkdir -p "$TARGET_DIR/lbug-prebuilt"
command -v llvm-objcopy >/dev/null || PATH="$PATH:/c/Program Files/LLVM/bin"
bash ci/lbug/prefetch-cross.sh "$TARGET" "$TARGET_DIR/lbug-prebuilt"
echo "LBUG_PREBUILT_CACHE_DIR=$(abs "$TARGET_DIR/lbug-prebuilt")" >>"$GITHUB_ENV"

# 3. Static OpenSSL.
vcpkg_root="${VCPKG_INSTALLATION_ROOT:?VCPKG_INSTALLATION_ROOT is not set}"
vcpkg_root="$(cygpath -u "$vcpkg_root")"
"$vcpkg_root/vcpkg" install "openssl:$triplet" --clean-after-build
openssl_dir="$vcpkg_root/installed/$triplet"
for lib in libssl libcrypto; do
	[ -f "$openssl_dir/lib/$lib.lib" ] ||
		{ echo "prepare-release-build: $openssl_dir/lib/$lib.lib missing after vcpkg install" >&2; exit 1; }
done
echo "OPENSSL_DIR=$(cygpath -m "$openssl_dir")" >>"$GITHUB_ENV"
echo "prepare-release-build: OPENSSL_DIR=$(cygpath -m "$openssl_dir")"
