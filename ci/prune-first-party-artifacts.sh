#!/usr/bin/env bash
#
# Delete the build artifacts of every first-party (path) crate from a cargo
# target dir, so the Swatinem/rust-cache post-step does not persist them.
#
# Usage: ci/prune-first-party-artifacts.sh <workspace Cargo.toml> <target dir>
#
# WHY THIS EXISTS
#
# rust-cache already drops workspace members before it saves, but it decides
# membership by path: it keeps every package whose manifest lies outside the
# workspace root. For the capi/ and bindings/ workspaces that is all of
# crates/* (and, for bindings/, the ts/ + java/ glue crates), so their caches
# carried the whole first-party tree. No later run can reuse it: a fresh
# checkout gives every source file a new mtime, so cargo rebuilds every path
# crate anyway (the warm JS/TS and Java logs compiled exactly the cognee-*
# crates and nothing else). In capi-check those artifacts are also full-DWARF
# builds — capi/Cargo.toml sets `debug = true` per first-party package, which
# the workflow-wide CARGO_PROFILE_DEV_DEBUG=0 does not override.
#
# Matching follows rust-cache's own rule (cleanup.ts), for both of cargo's
# layouts: an entry of deps/, build/ or .fingerprint/ belongs to a package when
# its name — minus any extension and, in the v1 layout, the trailing
# `-<16 hex hash>` — is the package name, a target name, or `lib` + a target
# name (dashes mapped to underscores for the latter two). The v2 build-dir
# layout (the default on our toolchain) has only build/<package>/<hash>/.

set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: $0 <workspace Cargo.toml> <target dir>" >&2
    exit 2
fi
manifest=$1
target=$2

if [ ! -d "$target" ]; then
    echo "prune-first-party: $target does not exist; nothing to prune"
    exit 0
fi

declare -A first_party=()
while IFS= read -r name; do
    first_party["$name"]=1
    first_party["${name//-/_}"]=1
    first_party["lib${name//-/_}"]=1
# Not --offline: metadata resolves every platform's dependencies, and the
# build only downloaded this one's.
done < <(cargo metadata --format-version 1 --manifest-path "$manifest" |
    jq -r '.packages[] | select(.source == null) | .name, .targets[].name')

if [ "${#first_party[@]}" -eq 0 ]; then
    echo "prune-first-party: cargo metadata listed no path packages for $manifest" >&2
    exit 1
fi

before=$(du -sh "$target" | cut -f1)
removed=0
shopt -s nullglob dotglob
# Profile dirs sit at <target>/<profile> or <target>/<triple>/<profile>.
while IFS= read -r -d '' dir; do
    for entry in "$dir"/*; do
        base=${entry##*/}
        base=${base%%.*}
        if [[ $base =~ ^(.+)-[0-9a-f]{16}$ ]]; then
            base=${BASH_REMATCH[1]}
        fi
        if [ -n "${first_party[$base]:-}" ]; then
            rm -rf -- "$entry"
            removed=$((removed + 1))
        fi
    done
done < <(find "$target" -mindepth 2 -maxdepth 3 -type d \
    \( -name deps -o -name build -o -name .fingerprint \) -print0)

echo "prune-first-party: removed $removed entries from $target ($before -> $(du -sh "$target" | cut -f1))"
