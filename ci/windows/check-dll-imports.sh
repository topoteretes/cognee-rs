#!/usr/bin/env bash
#
# List the DLLs a Windows release library imports, and fail if it needs an
# OpenSSL DLL. ci/windows/prepare-release-build.sh links OpenSSL statically
# (lbug's engine calls it); a libssl-*.dll / libcrypto-*.dll import here means
# that fell back to the runner's OpenSSL import libraries, and the library
# would not load on a machine without those DLLs.
#
# Usage: check-dll-imports.sh <library.dll>   (needs dumpbin: run after
# ilammy/msvc-dev-cmd)
set -euo pipefail

LIB="${1:?usage: check-dll-imports.sh <library.dll>}"
[ -f "$LIB" ] || { echo "check-dll-imports: $LIB not found" >&2; exit 1; }

# `-dependents`, not `/dependents`: MSYS would rewrite the latter as a path.
imports="$(dumpbin -nologo -dependents "$LIB" | tr -d '\r' | sed -nE 's/^ +([A-Za-z0-9_.+-]+\.(dll|DLL|exe|EXE))$/\1/p')"
[ -n "$imports" ] || { echo "check-dll-imports: could not read the imports of $LIB" >&2; exit 1; }
echo "check-dll-imports: $LIB imports:"
while read -r dll; do echo "  $dll"; done <<<"$imports"
if grep -qiE '^lib(ssl|crypto)' <<<"$imports"; then
	echo "check-dll-imports: $LIB needs an OpenSSL DLL; it must link OpenSSL statically" >&2
	exit 1
fi
