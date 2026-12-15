#!/usr/bin/env bash
# check_lockfiles.sh — fail when a committed Cargo.lock no longer matches its
# workspace's manifests (a dependency was added, removed or re-required without
# the lock being regenerated). Resolution only, against the registry index: no
# build, under a second per workspace.
#
# Fix a failure with a plain build or `cargo update --workspace` in that
# workspace, which adds/removes what changed and leaves every other locked
# version alone. Do not run a bare `cargo update` in a feature PR — the weekly
# cargo-update workflow refreshes versions in a PR of its own.
set -euo pipefail
cd "$(dirname "$0")/.."

status=0
for manifest in Cargo.toml capi/Cargo.toml bindings/Cargo.toml; do
    if ! cargo update --workspace --locked --quiet --manifest-path "$manifest"; then
        echo "error: $(dirname "$manifest")/Cargo.lock is out of date with its manifests;" \
            "run \`cargo update --workspace --manifest-path $manifest\` and commit it" >&2
        status=1
    fi
done
exit $status
