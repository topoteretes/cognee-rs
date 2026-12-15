#!/usr/bin/env bash
# clean_all.sh — reclaim disk space by cleaning EVERY Cargo workspace in the repo.
#
# Why this exists: `cargo clean` at the repo root only empties the root
# workspace's target/. The bindings live in *separate* Cargo workspaces with
# their own target/ dirs, so they survive a root clean — and they are usually
# the biggest offenders (the Neon target/ alone regularly passes 20 GB):
#
#   Cargo.toml                      root workspace (crates/, examples/, python/)
#   capi/Cargo.toml                 C API workspace          (decision D10)
#   bindings/Cargo.toml             Neon + JNI cdylibs (members live in
#                                   ts/cognee-ts-neon and java/cognee-java-jni;
#                                   the shared target/ is bindings/target)
#
# Usage:
#   bash scripts/clean_all.sh                   # cargo clean every workspace above
#   bash scripts/clean_all.sh --all             # ...plus non-Cargo build outputs
#   bash scripts/clean_all.sh --dry-run --all   # report sizes, delete nothing
#
# Flags:
#   --all              also remove non-Cargo build outputs: ts/node_modules,
#                      ts/lib, the Neon .node files (incl. platform-packages/),
#                      java/target, capi/build*, ios/.build, python/dist,
#                      *.egg-info and __pycache__ dirs.
#   --include-models   also delete target/models. Kept by default: it holds
#                      downloaded ONNX/tokenizer files (the test harness's
#                      COGNEE_TEST_MODEL_DIR, and the SDK's legacy default
#                      EMBEDDING_MODEL_PATH) that no check script re-downloads.
#                      The SDK's current default, ./.cognee_cache/models
#                      (<cache_root_directory>/models), is never touched.
#   --xcframework      also delete capi/CogneeSDK.xcframework. Not in --all:
#                      rebuilding it costs 20–30 min via
#                      capi/scripts/build_xcframework.sh, and ios/Package.swift
#                      cannot resolve without it.
#   --docker           also remove the Docker images this repo builds (see
#                      DOCKER_IMAGES below). Not in --all: rebuilding the e2e
#                      image compiles both SDKs from scratch. A no-op when
#                      docker is absent or the daemon is down.
#   -n, --dry-run      report what would be freed, delete nothing.
#   --stale            INSTEAD of `cargo clean`-ing the workspaces, remove only
#                      build output that no current build uses, so the warm
#                      cache survives (see "Stale sweep" below). Combines with
#                      --dry-run (per-category sizes and total) and with
#                      --all / --xcframework / --docker (not --include-models).
#   --stale-days N     age threshold of --stale's "unused" category (default
#                      14, minimum 2). Implies --stale.
#   --repo DIR         act on the checkout at DIR instead of the one this
#                      script lives in (e.g. `--stale --dry-run --repo ../x`).
#
# Stale sweep (--stale). It covers every profile dir (anything holding a
# .cargo-lock: debug/, release/, <triple>/debug/, a nested CARGO_TARGET_DIR
# like target/check-noop/debug/) in the three workspaces' target/ dirs, plus
# agent worktrees. Three categories, each reported separately:
#
#   old-toolchain  Output the pinned toolchain can never reuse. A throwaway
#                  crate is built with the toolchain the workspace resolves
#                  (rust-toolchain.toml) to learn its target-dir layout and
#                  the rustc hash it writes into fingerprints. When that is
#                  the per-unit layout of cargo 1.100
#                  (<profile>/build/<pkg>/<hash>/{fingerprint,out,run}/ —
#                  test binaries live in out/ too; nothing goes to deps/), the
#                  older flat layout is dead: .fingerprint/, and every deps/
#                  or examples/ file and build/<pkg>-<hash>/ dir whose hash is
#                  not a live per-unit dir. Also per-unit dirs whose
#                  fingerprint names another rustc (a toolchain bump), and
#                  incremental/ caches whose dep-graph header names another
#                  rustc version (rustc discards those anyway). Skipped when
#                  the probe build fails or reports the flat layout.
#   unused-<N>d    Per-unit dirs no build has used for N days. "Used" is read
#                  from atime, not mtime: measured on cargo 1.100.1, a Fresh
#                  (no-op) build changes no mtime anywhere, but it does read
#                  each unit's fingerprint hash, dep-info and cached-output
#                  files (and run/ for build-script runs; never the *.json,
#                  which this sweep itself reads, so it is ignored). After a no-op
#                  `cargo test -p cognee-search --no-run` + `cargo check
#                  --workspace --all-targets`, all 1593 units those builds
#                  reported had a fresh atime and no other unit did. So a
#                  unit with no fingerprint/ or run/ file accessed or modified
#                  in N days took part in no build in that window.
#                  mtime alone would sweep untouched dependencies in daily
#                  use (mtime is frozen at their last compile), and "keep the
#                  newest hash per package" would sweep live siblings
#                  (check vs build, host vs target, per -p feature sets are
#                  routinely live at once). cargo-sweep's --time makes the
#                  same atime bet; cargo's own `cargo clean gc` only covers
#                  ~/.cargo, not target dirs. relatime (the Linux default)
#                  updates atime at most once a day, hence N >= 2; on noatime
#                  mounts and non-Linux hosts this category is skipped, since
#                  every unit would look unused. Anything else that reads
#                  those files (indexers, backups) only makes units look
#                  newer, i.e. keeps more. Also incremental/ dirs not written
#                  in N days: rustc reads them only when it recompiles that
#                  crate, so dropping one never makes a Fresh unit dirty.
#   worktrees      target/, capi/target and bindings/target of the Claude agent
#                  worktrees in the main checkout's .claude/worktrees/*:
#                  - no longer registered (`git worktree list`): removed;
#                  - registered, branch merged into origin/main (an ancestor
#                    of it, or squash-merged: the branch's combined diff has
#                    the patch-id of a commit on origin/main): removed, unless
#                    the worktree has uncommitted changes, or the branch is
#                    a plain ancestor (as a just-created worktree is too) and
#                    the worktree is locked by a still-running process;
#                  - anything else (unmerged, detached): kept.
#                  The worktree itself is never removed — `git worktree
#                  remove` it yourself. origin/main is not fetched.
#
# --stale never touches a profile dir or worktree target whose cargo lock is
# held (a build running right now), uplifted binaries in <profile>/, or
# target/models (a worktree's included). The locks are checked while scanning
# and taken again around each removal, so a build started mid-sweep is either
# left alone or waits for the removal to finish.
#
# Not touched: local databases and data stores (cognee.db, .data_storage/,
# .cognee_system/) — they can hold a developer's own knowledge graph.
#
# Docker: --docker removes only the images THIS repo builds. The daemon is
# shared, and a developer machine typically also holds unrelated images (kind
# node images, other services' local tags) — so `docker system prune` is never
# run from here, and neither are dangling images, which usually belong to
# whichever other build produced them. The overall reclaimable total is printed
# for information at the end of every run; acting on it is your call.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# Absolute path to this file: the header block below is re-read for --help,
# which must keep working after the `cd "$REPO_ROOT"` a few lines down (a
# relative $BASH_SOURCE would no longer resolve from the new cwd).
SELF="$SCRIPT_DIR/$(basename "${BASH_SOURCE[0]}")"
REPO_ROOT="$(dirname "$SCRIPT_DIR")"

# Parsed before the `cd` below: --repo changes the directory, and the
# ALL_ARTIFACTS globs further down expand against it.
ALL=0
DRY_RUN=0
INCLUDE_MODELS=0
XCFRAMEWORK=0
DOCKER=0
STALE=0
STALE_DAYS=14
REPO_ARG=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --all) ALL=1 ;;
        --include-models) INCLUDE_MODELS=1 ;;
        --xcframework) XCFRAMEWORK=1 ;;
        --docker) DOCKER=1 ;;
        -n | --dry-run) DRY_RUN=1 ;;
        --stale) STALE=1 ;;
        --stale-days)
            if [[ $# -lt 2 || ! $2 =~ ^[0-9]+$ ]] || ((10#$2 < 2)); then
                echo "error: --stale-days needs a whole number of days >= 2" >&2
                exit 2
            fi
            STALE=1
            STALE_DAYS=$((10#$2))
            shift
            ;;
        --repo)
            if [[ $# -lt 2 || ! -d $2 ]]; then
                echo "error: --repo needs an existing directory" >&2
                exit 2
            fi
            REPO_ARG=$2
            shift
            ;;
        -h | --help)
            # Print the header comment block (everything after the shebang up to
            # the first line of code).
            awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$SELF"
            exit 0
            ;;
        *)
            echo "error: unknown argument '$1' (try --help)" >&2
            exit 2
            ;;
    esac
    shift
done
if [[ $STALE -eq 1 && $INCLUDE_MODELS -eq 1 ]]; then
    echo "error: --include-models does not combine with --stale (which never removes target/models)" >&2
    exit 2
fi
if [[ -n $REPO_ARG ]]; then
    REPO_ROOT="$(cd "$REPO_ARG" && pwd)"
fi
cd "$REPO_ROOT"

# Cargo workspaces, each with its own target/ dir.
CARGO_MANIFESTS=(
    "Cargo.toml"
    "capi/Cargo.toml"
    "bindings/Cargo.toml"
)

# Non-Cargo build outputs, removed only with --all. Every entry is gitignored
# and reproducible from a check script or an npm/maven/maturin build. Globs are
# expanded at array-definition time; unmatched ones stay literal and are
# filtered by the `-e` test in the removal loop.
ALL_ARTIFACTS=(
    "ts/node_modules"                             # npm deps (ts/scripts/check.sh reinstalls)
    "ts/lib"                                      # tsc output
    "ts/cognee_ts_neon.node"                      # copied Neon cdylib (~470 MB)
    "ts/platform-packages/"*"/cognee_ts_neon.node" # prebuilt per-platform cdylibs (~240 MB each)
    "java/target"                                 # Maven output
    # Orphans from before the two cdylibs joined the bindings/ workspace: each
    # is a full ~3.3 GiB engine build that nothing writes to any more, and no
    # `cargo clean` reaches them now that their manifests are not workspace
    # roots. Harmless to keep listed once every checkout has been cleaned once.
    "ts/cognee-ts-neon/target"
    "java/cognee-java-jni/target"
    "capi/build"                                  # cmake/example build dir
    "capi/build-"*                                # per-platform variants
    "ios/.build"                                  # SwiftPM (re-resolves on next build)
    "python/dist"                                 # maturin/pip wheels
    "python/"*.egg-info
)

# target/models holds downloaded embedding models: the test harness's model
# cache (COGNEE_TEST_MODEL_DIR), the SDK's legacy default EMBEDDING_MODEL_PATH /
# EMBEDDING_TOKENIZER_PATH (now <cache_root_directory>/models, outside target/;
# docs/configuration.md) and the staging source for
# scripts/android-build-and-deploy.sh. `cargo clean`
# removes ./target wholesale and nothing re-downloads them, so stash the dir
# across the root clean unless --include-models is given.
MODELS_DIR="target/models"
MODELS_STASH=".tmp/clean_all-models"   # .tmp/ is gitignored and on the same fs

# Docker images built by this repo, removed only with --docker. Matched by
# repository name, so every tag of each is removed. Keep in sync with the
# `image:` keys of services that also carry a `build:` section in
# e2e-cross-sdk/docker-compose.yml — upstream base images pulled by that file
# (python:3.11-slim and friends) are deliberately absent: they are shared with
# everything else on the machine and cost a re-pull, not a rebuild.
DOCKER_IMAGES=(
    "cognee-e2e-cross-sdk"   # 3-stage Rust+Python e2e harness (~5 GB)
)

# size_kb PATH — apparent disk usage in KiB; 0 when the path is missing or
# unmeasurable. `du` exits non-zero when any entry underneath is unreadable or
# vanishes mid-walk (a concurrent cargo build is enough); under `set -e` with
# `pipefail` that status would propagate out of the command substitution and
# abort the script before anything is cleaned, so it is swallowed here.
size_kb() {
    [[ -e "$1" ]] || {
        echo 0
        return
    }
    local kb
    kb=$(du -sk "$1" 2>/dev/null | awk 'NR == 1 { print $1 }') || kb=""
    echo "${kb:-0}"
}

# human KIB — format a KiB count as KiB/MiB/GiB/TiB. Negative inputs (possible
# when a `du` failure makes one measurement read as 0) clamp to zero rather than
# printing a nonsensical "-2052 KiB".
human() {
    awk -v k="$1" 'BEGIN {
        if (k < 0) k = 0
        split("KiB MiB GiB TiB", u, " ")
        i = 1
        while (k >= 1024 && i < 4) { k /= 1024; i++ }
        printf (i == 1 ? "%d %s\n" : "%.1f %s\n"), k, u[i]
    }'
}

# docker_ok — true when docker is installed AND its daemon answers. Probed once
# and memoized: `docker` blocks for several seconds before failing when the
# daemon is down, and this is consulted from more than one place. Every docker
# use in this script is gated on it, so a machine without docker (or with it
# stopped) runs exactly as before.
DOCKER_OK=""
# si_to_kb — parse one or more docker size strings ("5.26GB", "621.4MB",
# "25.03GB (41%)") from stdin and print their sum in KiB. Docker prints SI
# units (1 GB = 10^9 B) while `human` and every other figure here is binary, so
# this converts through bytes rather than treating GB as GiB (~7 % overstated).
#
# Used for image sizes as well as the daemon-wide total: `docker image inspect`
# reports the *compressed* content size (1.16 GiB where `docker images` says
# 5.26 GB), and the on-disk figure is the one worth reporting.
si_to_kb() {
    awk '{
        v = $1
        sub(/[A-Za-z]+$/, "", v)
        unit = substr($1, length(v) + 1)
        mult = (unit == "TB") ? 1e12 : \
               (unit == "GB") ? 1e9 : \
               (unit == "MB") ? 1e6 : \
               (unit == "kB" || unit == "KB") ? 1e3 : \
               (unit == "B") ? 1 : 0
        total += v * mult
    } END { printf "%d", total / 1024 }'
}

docker_ok() {
    if [[ -z $DOCKER_OK ]]; then
        if command -v docker > /dev/null 2>&1 && docker system df > /dev/null 2>&1; then
            DOCKER_OK=yes
        else
            DOCKER_OK=no
        fi
    fi
    [[ $DOCKER_OK == yes ]]
}

# restore_models — move a stashed target/models back into place. Runs from the
# EXIT trap so an interrupted clean cannot lose the download.
restore_models() {
    [[ -d $MODELS_STASH ]] || return 0
    mkdir -p target
    rm -rf -- "$MODELS_DIR"
    mv -- "$MODELS_STASH" "$MODELS_DIR"
}
# Also drops --stale's scratch dir (in $TMPDIR) on an interrupted run.
trap 'restore_models; [[ -z ${STALE_TMP:-} ]] || rm -rf -- "$STALE_TMP"' EXIT
# Recover a stash left behind by a previous run that was killed outright
# (SIGKILL skips the trap above).
restore_models

# ---------------------------------------------------------------------------
# --stale: selective sweep. See "Stale sweep" in the header for what each
# category means and why it is safe; the functions below implement exactly
# that. Lists are newline-delimited: every path below a target dir is made of
# cargo-generated names (package names, hex hashes, rustc's base-36 ids), none
# of which can contain a newline, and a repo path containing one is refused.
# Plain variables, no associative arrays: macOS still ships bash 3.2.
# ---------------------------------------------------------------------------

STALE_TMP=""
KB_OLD=0
KB_UNUSED=0
KB_WORKTREES=0
WARNED_NO_FLOCK=0
PROBE_N=0

# list_kb LISTFILE — summed `du -sk` of every path in LISTFILE.
list_kb() {
    [[ -s $1 ]] || {
        echo 0
        return
    }
    tr '\n' '\0' < "$1" | xargs -0 du -sk 2> /dev/null |
        awk '{ s += $1 } END { printf "%d\n", s }' || true
}

# lock_held DIR — true when a cargo lock file directly in DIR is held by a
# running process. Probed with a non-blocking exclusive flock, which fails
# against cargo's shared and exclusive locks alike and is released at once.
lock_held() {
    local f
    if ! command -v flock > /dev/null 2>&1; then
        if [[ $WARNED_NO_FLOCK -eq 0 ]]; then
            echo "WARN  flock(1) not found: cannot detect a running build —"
            echo "      do not run --stale while cargo is building."
            WARNED_NO_FLOCK=1
        fi
        return 1
    fi
    for f in "$1"/.cargo-lock "$1"/.cargo-build-lock "$1"/.cargo-artifact-lock; do
        [[ -f $f ]] || continue
        flock -n "$f" true 2> /dev/null || return 0
    done
    return 1
}

# profile_dirs TARGET — every cargo profile dir below TARGET (one per line).
profile_dirs() {
    [[ -d $1 ]] || return 0
    find "$1" -mindepth 2 -maxdepth 4 -name .cargo-lock -type f 2> /dev/null |
        sed 's#/\.cargo-lock$##' | LC_ALL=C sort || true
}

# atime_tracked DIR — true when the filesystem holding DIR records reads in
# atime (any Linux mount but noatime). Everything else is treated as untracked.
atime_tracked() {
    [[ $(uname -s) == Linux ]] || return 1
    command -v findmnt > /dev/null 2>&1 || return 1
    local opts
    opts=$(findmnt -no OPTIONS -T "$1" 2> /dev/null) || return 1
    [[ -n $opts && ",$opts," != *,noatime,* ]]
}

# probe_toolchain WORKSPACE_DIR — check an empty crate with the toolchain that
# WORKSPACE_DIR resolves and print "<layout> <rustc-hash> <version>", layout
# being "unit" (per-unit build/<pkg>/<hash>/) or "flat"; prints nothing when
# the probe fails. Cached as one "<version>|<result>" line per toolchain.
probe_toolchain() {
    local ws=$1 ver dir json layout hash cached
    local -a bdir
    ver=$(cd "$ws" && RUSTUP_AUTO_INSTALL=0 rustc -V 2> /dev/null) || return 0
    ver=${ver#rustc }
    cached=$(grep -F -- "$ver|" "$STALE_TMP/probes" 2> /dev/null | head -n 1) || cached=""
    if [[ -z $cached ]]; then
        PROBE_N=$((PROBE_N + 1))
        dir="$STALE_TMP/probe-$PROBE_N"
        cached="$ver|"
        mkdir -p "$dir/src"
        printf '[package]\nname = "clean_all_probe"\nversion = "0.0.0"\nedition = "2021"\n\n[workspace]\n' \
            > "$dir/Cargo.toml"
        : > "$dir/src/lib.rs"
        # A build.build-dir from a cargo config file (stable since 1.91) would
        # send the probe's fingerprints elsewhere: pin it into the probe dir.
        # Toolchains that predate the key get no override.
        bdir=()
        if (cd "$ws" && RUSTUP_AUTO_INSTALL=0 cargo -V 2> /dev/null) |
            awk '{ split($2, v, "."); exit !(v[1] > 1 || v[2] >= 91) }'; then
            bdir=(--config "build.build-dir='$dir/target'")
        fi
        if (cd "$ws" && env -u CARGO_TARGET_DIR -u CARGO_BUILD_TARGET_DIR \
            -u CARGO_BUILD_BUILD_DIR -u CARGO_BUILD_TARGET RUSTUP_AUTO_INSTALL=0 \
            cargo check --quiet --offline --manifest-path "$dir/Cargo.toml" \
            --target-dir "$dir/target" "${bdir[@]+"${bdir[@]}"}") > /dev/null 2>&1; then
            json=$(find "$dir/target" -path '*fingerprint*' -name 'lib-clean_all_probe.json' 2> /dev/null |
                head -n 1) || json=""
            layout=""
            case "$json" in
                */build/clean_all_probe/*/fingerprint/*) layout=unit ;;
                */.fingerprint/clean_all_probe-*) layout=flat ;;
            esac
            hash=$(sed -n 's/^{"rustc":\([0-9]*\),.*/\1/p' "$json" 2> /dev/null) || hash=""
            if [[ -n $layout && -n $hash ]]; then
                cached="$ver|$layout $hash $ver"
            fi
        fi
        echo "$cached" >> "$STALE_TMP/probes"
    fi
    if [[ -n ${cached#*|} ]]; then
        echo "${cached#*|}"
    fi
}

# report_and_queue CATEGORY LABEL LISTFILE MODE LOCKDIR... — print one line for
# the paths in LISTFILE, add them to the category total and queue them as one
# removal group. MODE is "rm" (delete in place) or "rename" (move aside under
# the lock, delete after releasing it). LOCKDIRs are the profile dirs whose
# cargo locks are taken around the removal (see remove_group).
GROUP_N=0
report_and_queue() {
    local cat=$1 label=$2 list=$3 mode=$4 kb n g
    shift 4
    [[ -s $list ]] || return 0
    n=$(wc -l < "$list" | tr -d ' ')
    kb=$(list_kb "$list")
    printf '%s  %-14s %-44s %10s  (%s entries)\n' \
        "$([[ $DRY_RUN -eq 1 ]] && echo 'WOULD REMOVE' || echo 'REMOVE      ')" \
        "$cat" "$label" "$(human "$kb")" "$n"
    case "$cat" in
        old-toolchain) KB_OLD=$((KB_OLD + kb)) ;;
        worktrees) KB_WORKTREES=$((KB_WORKTREES + kb)) ;;
        *) KB_UNUSED=$((KB_UNUSED + kb)) ;;
    esac
    GROUP_N=$((GROUP_N + 1))
    g="$STALE_TMP/g.$GROUP_N"
    cp "$list" "$g.paths"
    : > "$g.locks"
    if [[ $# -gt 0 ]]; then
        printf '%s\n' "$@" > "$g.locks"
    fi
    printf '%s\t%s\t%s\t%s\n' "$mode" "$kb" "$cat" "$label" > "$g.meta"
}

# remove_group N — delete queued group N while holding the cargo locks of its
# profile dirs. The scan can take minutes; a build that started since then
# either holds a lock already (the group is skipped and its size taken off the
# totals) or blocks on it until the removal is done. "rename" groups (whole
# worktree target dirs, which hold the lock files themselves) are only moved
# aside under the lock — a build starting afterwards sees no target/ and starts
# fresh — and deleted once it is released. Without flock(1) nothing is locked
# (lock_held already warned).
remove_group() {
    local g="$STALE_TMP/g.$1" mode kb cat label d f rc=0
    local -a cmd=()
    IFS=$'\t' read -r mode kb cat label < "$g.meta"
    if command -v flock > /dev/null 2>&1; then
        while IFS= read -r d; do
            [[ -n $d ]] || continue
            for f in "$d"/.cargo-lock "$d"/.cargo-build-lock "$d"/.cargo-artifact-lock; do
                if [[ -f $f ]]; then
                    cmd+=(flock -n -E 75 "$f")
                fi
            done
        done < "$g.locks"
    fi
    : > "$g.doomed"
    if [[ $mode == rename ]]; then
        # shellcheck disable=SC2016 # expanded by the inner shell
        "${cmd[@]+"${cmd[@]}"}" bash -c '
            while IFS= read -r p; do
                [[ -e $p ]] || continue
                if mv -- "$p" "$p.clean_all-stale.$3"; then
                    printf "%s\n" "$p.clean_all-stale.$3" >> "$2"
                fi
            done < "$1"' _ "$g.paths" "$g.doomed" "$$" || rc=$?
    else
        # Also drop the package dirs the unit removals left empty.
        # shellcheck disable=SC2016 # expanded by the inner shell
        "${cmd[@]+"${cmd[@]}"}" bash -c '
            tr "\n" "\0" < "$1" | xargs -0 rm -rf --
            while IFS= read -r d; do
                if [[ -d $d/build ]]; then
                    find "$d/build" -mindepth 1 -maxdepth 1 -type d -empty -delete 2> /dev/null || true
                fi
            done < "$2"' _ "$g.paths" "$g.locks" || rc=$?
    fi
    if [[ $rc -eq 75 ]]; then
        printf 'SKIP  %-14s %-44s a cargo build started during the sweep\n' "$cat" "$label"
        case "$cat" in
            old-toolchain) KB_OLD=$((KB_OLD - kb)) ;;
            worktrees) KB_WORKTREES=$((KB_WORKTREES - kb)) ;;
            *) KB_UNUSED=$((KB_UNUSED - kb)) ;;
        esac
        return 0
    fi
    if [[ -s $g.doomed ]]; then
        tr '\n' '\0' < "$g.doomed" | xargs -0 rm -rf --
    fi
}

# sweep_profile PROFILE_DIR LAYOUT RUSTC_HASH VERSION ATIME_OK
sweep_profile() {
    local p=$1 layout=$2 rhash=$3 ver=$4 atime_ok=$5 label
    local t="$STALE_TMP/p"
    label=${p#"$REPO_ROOT"/}
    rm -f "$t".*
    : > "$t.units"
    : > "$t.old"
    : > "$t.unused"

    if lock_held "$p"; then
        printf 'SKIP  %-44s a cargo build holds its lock right now\n' "$label"
        return 0
    fi
    if [[ $layout != unit ]]; then
        printf 'SKIP  %-44s toolchain does not write the per-unit layout\n' "$label"
        return 0
    fi

    # Live per-unit dirs: build/<pkg>/<16-hex>/, the parent not being itself a
    # flat-layout <pkg>-<hash> dir.
    if [[ -d $p/build ]]; then
        find "$p/build" -mindepth 2 -maxdepth 2 -type d 2> /dev/null |
            grep -E '/[0-9a-f]{16}$' | grep -vE -- '-[0-9a-f]{16}/[0-9a-f]{16}$' |
            LC_ALL=C sort > "$t.units" || true
    fi
    sed 's#.*/##' "$t.units" | LC_ALL=C sort -u > "$t.unit_hashes"

    # --- old-toolchain -----------------------------------------------------
    if [[ -d $p/.fingerprint ]]; then
        echo "$p/.fingerprint" >> "$t.old"
    fi
    # Flat-layout files in deps/ and examples/ whose hash is not a live unit.
    # Unhashed entries (uplifted examples) are left alone.
    find "$p/deps" "$p/examples" -mindepth 1 -maxdepth 1 2> /dev/null |
        awk -v hashes="$t.unit_hashes" '
            BEGIN { while ((getline h < hashes) > 0) live[h] = 1 }
            {
                n = split($0, parts, "/"); name = parts[n]
                if (match(name, /-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]([.]|$)/)) {
                    h = substr(name, RSTART + 1, 16)
                    if (!(h in live)) print
                }
            }' >> "$t.old" || true
    # Flat-layout build-script dirs: build/<pkg>-<hash>/ without unit children.
    if [[ -d $p/build ]]; then
        find "$p/build" -mindepth 1 -maxdepth 1 -type d 2> /dev/null |
            grep -E -- '-[0-9a-f]{16}$' |
            while IFS= read -r d; do
                if ! find "$d" -mindepth 1 -maxdepth 1 -type d 2> /dev/null |
                    grep -qE '/[0-9a-f]{16}$'; then
                    echo "$d"
                fi
            done >> "$t.old" || true
    fi
    # Per-unit dirs fingerprinted by another rustc (a toolchain bump): units
    # with a fingerprint json, none of which names the current rustc.
    if [[ -s $t.units ]]; then
        find "$p/build" -mindepth 4 -maxdepth 4 -type f -path '*/fingerprint/*.json' 2> /dev/null |
            tr '\n' '\0' | xargs -0 grep -L "^{\"rustc\":$rhash," 2> /dev/null |
            sed 's#/fingerprint/[^/]*$##' | LC_ALL=C sort -u > "$t.foreign" || true
        find "$p/build" -mindepth 4 -maxdepth 4 -type f -path '*/fingerprint/*.json' 2> /dev/null |
            tr '\n' '\0' | xargs -0 grep -l "^{\"rustc\":$rhash," 2> /dev/null |
            sed 's#/fingerprint/[^/]*$##' | LC_ALL=C sort -u > "$t.native" || true
        LC_ALL=C comm -23 "$t.foreign" "$t.native" |
            LC_ALL=C comm -12 - "$t.units" >> "$t.old" || true
    fi
    # incremental/ caches whose dep-graph header names another rustc version
    # (only dirs that have one; the rest are left to the age rule below).
    if [[ -d $p/incremental ]]; then
        find "$p/incremental" -mindepth 3 -maxdepth 3 -name dep-graph.bin 2> /dev/null |
            while IFS= read -r f; do
                if head -c 96 "$f" 2> /dev/null | LC_ALL=C grep -qaF -- "$ver"; then
                    echo "current ${f%/*/dep-graph.bin}"
                else
                    echo "other ${f%/*/dep-graph.bin}"
                fi
            done |
            awk '{ seen[$2] = seen[$2] " " $1 } END {
                    for (d in seen) if (seen[d] !~ /current/) print d
                }' >> "$t.old" || true
    fi
    LC_ALL=C sort -u -o "$t.old" "$t.old"
    report_and_queue old-toolchain "$label" "$t.old" rm "$p"

    # --- unused-<N>d -------------------------------------------------------
    if [[ $atime_ok -ne 1 ]]; then
        return 0
    fi
    # A unit is recent when any fingerprint/ or run/ file was read or written
    # in the window, or the unit dir itself is that new (a build in progress,
    # or one that failed before writing its fingerprint). The *.json files'
    # atime does not count: a Fresh build never reads them, and the rustc
    # check above does, so counting it would make this very sweep refresh
    # every unit it looked at.
    if [[ -s $t.units ]]; then
        {
            find "$p/build" -mindepth 4 -maxdepth 4 -type f \
                \( -path '*/fingerprint/*' -o -path '*/run/*' \) \
                \( \( -atime "-$STALE_DAYS" ! -name '*.json' \) -o -mtime "-$STALE_DAYS" \) 2> /dev/null |
                sed 's#/[^/]*/[^/]*$##'
            find "$p/build" -mindepth 2 -maxdepth 2 -type d -mtime "-$STALE_DAYS" 2> /dev/null
        } | LC_ALL=C sort -u > "$t.recent" || true
        LC_ALL=C comm -23 "$t.units" "$t.recent" |
            LC_ALL=C comm -23 - "$t.old" >> "$t.unused" || true
    fi
    # incremental/<crate>-<id>/ dirs with nothing written in the window.
    if [[ -d $p/incremental ]]; then
        find "$p/incremental" -mindepth 1 -maxdepth 1 -type d 2> /dev/null |
            LC_ALL=C sort > "$t.inc" || true
        find "$p/incremental" -mindepth 1 -maxdepth 3 -mtime "-$STALE_DAYS" 2> /dev/null |
            awk -v pre="$p/incremental/" '{
                rest = substr($0, length(pre) + 1); sub(/\/.*/, "", rest); print pre rest
            }' | LC_ALL=C sort -u > "$t.increcent" || true
        LC_ALL=C comm -23 "$t.inc" "$t.increcent" |
            LC_ALL=C comm -23 - "$t.old" >> "$t.unused" || true
    fi
    LC_ALL=C sort -u -o "$t.unused" "$t.unused"
    report_and_queue "unused-${STALE_DAYS}d" "$label" "$t.unused" rm "$p"
}

# is_live_lock REASON — true when a `git worktree lock` reason names a process
# (Claude agents write "pid N start S") that is still running, or names none
# at all (a manual lock: assume someone means it).
is_live_lock() {
    local reason=$1 pid start actual
    [[ $reason =~ pid\ ([0-9]+) ]] || return 0
    pid=${BASH_REMATCH[1]}
    kill -0 "$pid" 2> /dev/null || return 1
    if [[ $reason =~ start\ ([0-9]+) && -r /proc/$pid/stat ]]; then
        start=${BASH_REMATCH[1]}
        # starttime is field 22, i.e. the 20th after the parenthesized comm
        # field (which may itself contain spaces). A reused pid fails this.
        actual=$(sed 's/.*) //' "/proc/$pid/stat" | awk '{ print $20 }') || actual=""
        [[ -z $actual || $actual == "$start" ]] || return 1
    fi
    return 0
}

# merge_state GIT_DIR REF BASE — "ancestor", "squash" or "no". Read-only: the
# squash check compares patch-ids instead of synthesizing a squash commit.
merge_state() {
    local g=$1 ref=$2 base=$3 mb pid
    if git -C "$g" merge-base --is-ancestor "$ref" "$base" 2> /dev/null; then
        echo ancestor
        return
    fi
    mb=$(git -C "$g" merge-base "$base" "$ref" 2> /dev/null) || {
        echo no
        return
    }
    pid=$(git -C "$g" diff "$mb" "$ref" 2> /dev/null | git patch-id --stable 2> /dev/null |
        awk 'NR == 1 { print $1 }') || pid=""
    if [[ -n $pid ]] &&
        git -C "$g" log --format='commit %H' -p "$mb..$base" 2> /dev/null |
        git patch-id --stable 2> /dev/null | awk -v p="$pid" '$1 == p { f = 1 } END { exit !f }'; then
        echo squash
    else
        echo no
    fi
}

# sweep_worktrees — category "worktrees" (see the header).
sweep_worktrees() {
    local common main wt_root base b wt real self reason branch locked state label tgt
    local row registered why busy pd rp rb rl rr
    local -a pds
    local list="$STALE_TMP/wt"
    common=$(git -C "$REPO_ROOT" rev-parse --path-format=absolute --git-common-dir 2> /dev/null) || {
        echo "SKIP  worktrees: $REPO_ROOT is not a git checkout"
        return 0
    }
    main=$(dirname "$common")
    wt_root="$main/.claude/worktrees"
    [[ -d $wt_root ]] || return 0
    self=$(cd "$REPO_ROOT" && pwd -P)
    base=""
    for b in refs/remotes/origin/main refs/heads/main; do
        if git -C "$main" rev-parse -q --verify "$b^{commit}" > /dev/null 2>&1; then
            base=$b
            break
        fi
    done

    # Registered worktrees, one per line: path, branch ref (or -), locked 0/1,
    # lock reason; tab-separated.
    git -C "$main" worktree list --porcelain 2> /dev/null | awk '
        function flush() {
            if (p != "") print p "\t" (b == "" ? "-" : b) "\t" l "\t" r
            p = ""; b = ""; l = 0; r = ""
        }
        /^worktree / { flush(); p = substr($0, 10) }
        /^branch /   { b = substr($0, 8) }
        /^locked/    { l = 1; r = substr($0, 8) }
        END { flush() }' > "$STALE_TMP/registered" || true

    for wt in "$wt_root"/*/; do
        wt=${wt%/}
        [[ -d $wt ]] || continue
        real=$(cd "$wt" && pwd -P)
        label=${wt#"$main"/}
        # Never the checkout this script is acting on.
        [[ $real != "$self" ]] || continue
        : > "$list"
        for tgt in target capi/target bindings/target; do
            if [[ $tgt == target && -d $wt/$MODELS_DIR ]]; then
                # Keep the downloaded models (see MODELS_DIR): queue the rest.
                find "$wt/target" -mindepth 1 -maxdepth 1 ! -name models 2> /dev/null |
                    LC_ALL=C sort >> "$list" || true
            elif [[ -d $wt/$tgt ]]; then
                echo "$wt/$tgt" >> "$list"
            fi
        done
        [[ -s $list ]] || continue

        row=""
        while IFS=$'\t' read -r rp rb rl rr; do
            if [[ -d $rp && $(cd "$rp" && pwd -P) == "$real" ]]; then
                row="$rp"$'\t'"$rb"$'\t'"$rl"$'\t'"$rr"
                break
            fi
        done < "$STALE_TMP/registered"
        registered=0
        branch="-"
        locked=0
        reason=""
        if [[ -n $row ]]; then
            registered=1
            IFS=$'\t' read -r _ branch locked reason <<< "$row"
        fi

        if [[ $registered -eq 0 ]]; then
            why="not registered"
        elif [[ $branch == "-" ]]; then
            printf 'KEEP  %-44s detached HEAD\n' "$label"
            continue
        elif [[ -z $base ]]; then
            printf 'KEEP  %-44s no origin/main to compare against\n' "$label"
            continue
        else
            state=$(merge_state "$main" "$branch" "$base")
            if [[ $state == no ]]; then
                printf 'KEEP  %-44s %s not merged into %s\n' \
                    "$label" "${branch#refs/heads/}" "${base#refs/remotes/}"
                continue
            fi
            if [[ -n $(git -C "$wt" --no-optional-locks status --porcelain 2> /dev/null | head -n 1) ]]; then
                printf 'KEEP  %-44s merged (%s) but has uncommitted changes\n' "$label" "$state"
                continue
            fi
            if [[ $state == ancestor && $locked -eq 1 ]] && is_live_lock "$reason"; then
                printf 'KEEP  %-44s no commits beyond %s, locked by a running process\n' \
                    "$label" "${base#refs/remotes/}"
                continue
            fi
            why="${branch#refs/heads/} merged ($state)"
        fi

        busy=0
        pds=()
        for tgt in target capi/target bindings/target; do
            while IFS= read -r pd; do
                pds+=("$pd")
                if lock_held "$pd"; then
                    busy=1
                fi
            done < <(profile_dirs "$wt/$tgt")
        done
        if [[ $busy -eq 1 ]]; then
            printf 'SKIP  %-44s a cargo build holds its lock right now\n' "$label"
            continue
        fi
        report_and_queue worktrees "$label ($why)" "$list" rename "${pds[@]+"${pds[@]}"}"
    done
}

stale_sweep() {
    local manifest ws target probe layout rhash ver atime_ok p n total_kb=0
    if [[ $REPO_ROOT == *$'\n'* ]]; then
        echo "error: --stale refuses a repo path containing a newline" >&2
        exit 2
    fi
    STALE_TMP=$(mktemp -d "${TMPDIR:-/tmp}/clean_all-stale.XXXXXX")
    : > "$STALE_TMP/probes"

    echo "================================================================"
    echo "=== Stale build output (--stale; unused = ${STALE_DAYS}+ days) ==="
    echo "================================================================"
    for manifest in "${CARGO_MANIFESTS[@]}"; do
        [[ -f $manifest ]] || continue
        ws=$(dirname "$manifest")
        target="$REPO_ROOT/$ws/target"
        if [[ $ws == . ]]; then
            target="$REPO_ROOT/target"
        fi
        [[ -d $target ]] || continue
        total_kb=$((total_kb + $(size_kb "$target")))
        probe=$(probe_toolchain "$REPO_ROOT/$ws")
        if [[ -z $probe ]]; then
            printf 'SKIP  %-44s probe build with its toolchain failed\n' "${target#"$REPO_ROOT"/}"
            continue
        fi
        read -r layout rhash ver <<< "$probe"
        atime_ok=0
        if atime_tracked "$target"; then
            atime_ok=1
        else
            printf 'NOTE  %-44s atime not tracked here: unused-%sd skipped\n' \
                "${target#"$REPO_ROOT"/}" "$STALE_DAYS"
        fi
        while IFS= read -r p; do
            sweep_profile "$p" "$layout" "$rhash" "$ver" "$atime_ok"
        done < <(profile_dirs "$target")
    done
    sweep_worktrees

    if [[ $DRY_RUN -eq 0 ]]; then
        for ((n = 1; n <= GROUP_N; n++)); do
            remove_group "$n"
        done
    fi

    echo ""
    printf '  %-14s %10s\n' old-toolchain "$(human "$KB_OLD")" \
        "unused-${STALE_DAYS}d" "$(human "$KB_UNUSED")" worktrees "$(human "$KB_WORKTREES")"
    freed_kb=$((freed_kb + KB_OLD + KB_UNUSED + KB_WORKTREES))
    printf '  %-14s %10s  (old-toolchain + unused: %s of the %s in this checkout'"'"'s target/ dirs)\n' \
        total "$(human "$freed_kb")" "$(human $((KB_OLD + KB_UNUSED)))" "$(human "$total_kb")"
    rm -rf -- "$STALE_TMP"
}

freed_kb=0

if [[ $STALE -eq 1 ]]; then
    stale_sweep
else
    echo "================================================================"
    echo "=== Cargo workspaces ==="
    echo "================================================================"

    models_kb=$(size_kb "$MODELS_DIR")
    if [[ $INCLUDE_MODELS -eq 0 && $models_kb -gt 0 ]]; then
        printf 'KEEP   %-34s %s  (--include-models to drop)\n' \
            "$MODELS_DIR" "$(human "$models_kb")"
    fi

    for manifest in "${CARGO_MANIFESTS[@]}"; do
        if [[ ! -f "$manifest" ]]; then
            echo "SKIP  $manifest (not found)"
            continue
        fi
        # Report the conventional target/ next to the manifest. A caller-set
        # CARGO_TARGET_DIR redirects the real output elsewhere; `cargo clean`
        # still honors it, only the size below reads as 0.
        target_dir="$(dirname "$manifest")/target"
        before=$(size_kb "$target_dir")

        # Only the root workspace's target/ contains the model cache.
        keep_models=0
        if [[ "$manifest" == "Cargo.toml" && $INCLUDE_MODELS -eq 0 && -d $MODELS_DIR ]]; then
            keep_models=1
        fi

        if [[ $DRY_RUN -eq 1 ]]; then
            would=$before
            if [[ $keep_models -eq 1 ]]; then
                # Clamped: an unmeasurable target/ reads as 0, which would otherwise
                # make the subtraction negative.
                would=$((before > models_kb ? before - models_kb : 0))
            fi
            printf 'WOULD CLEAN  %-34s %s\n' "$manifest" "$(human "$would")"
            freed_kb=$((freed_kb + would))
            continue
        fi

        printf 'CLEAN  %-34s %s' "$manifest" "$(human "$before")"
        if [[ $keep_models -eq 1 ]]; then
            mkdir -p "$(dirname "$MODELS_STASH")"
            rm -rf -- "$MODELS_STASH"
            mv -- "$MODELS_DIR" "$MODELS_STASH"
        fi
        cargo clean --manifest-path "$manifest" --quiet
        restore_models
        after=$(size_kb "$target_dir")
        freed_kb=$((freed_kb + (before > after ? before - after : 0)))
        echo " -> $(human "$after")"
    done
fi

# Assemble the non-Cargo removal list from the flags that were passed.
# Written as `if` blocks, not `[[ … ]] && …`: the latter evaluates to 1 when the
# flag is off, and a false `&&` list as a top-level command aborts under `set -e`.
EXTRAS=()
if [[ $ALL -eq 1 ]]; then
    EXTRAS+=("${ALL_ARTIFACTS[@]}")
fi
if [[ $XCFRAMEWORK -eq 1 ]]; then
    EXTRAS+=("capi/CogneeSDK.xcframework")
fi

if [[ ${#EXTRAS[@]} -gt 0 ]]; then
    echo ""
    echo "================================================================"
    echo "=== Other build artifacts ==="
    echo "================================================================"
    for path in "${EXTRAS[@]}"; do
        # Unmatched globs stay literal in bash; skip those along with
        # artifacts that were simply never built.
        [[ -e "$path" ]] || continue
        sz=$(size_kb "$path")
        if [[ $DRY_RUN -eq 1 ]]; then
            printf 'WOULD REMOVE  %-34s %s\n' "$path" "$(human "$sz")"
        else
            printf 'REMOVE  %-34s %s\n' "$path" "$(human "$sz")"
            rm -rf -- "$path"
        fi
        freed_kb=$((freed_kb + sz))
    done
fi

if [[ $ALL -eq 1 ]]; then
    # Python bytecode caches are scattered; sweep them in one pass.
    pycache_kb=0
    # NUL-delimited: a directory name containing newlines must stay one entry —
    # newline-splitting would feed an arbitrary fragment to `rm -rf`.
    while IFS= read -r -d '' d; do
        sz=$(size_kb "$d")
        pycache_kb=$((pycache_kb + ${sz:-0}))
        [[ $DRY_RUN -eq 1 ]] || rm -rf -- "$d"
    done < <(find python e2e-cross-sdk scripts -type d -name __pycache__ -prune -print0 2>/dev/null)
    if [[ $pycache_kb -gt 0 ]]; then
        printf '%s  %-34s %s\n' \
            "$([[ $DRY_RUN -eq 1 ]] && echo 'WOULD REMOVE' || echo 'REMOVE      ')" \
            "__pycache__ dirs" "$(human "$pycache_kb")"
        freed_kb=$((freed_kb + pycache_kb))
    fi
fi

if [[ $DOCKER -eq 1 ]]; then
    echo ""
    echo "================================================================"
    echo "=== Docker images built by this repo ==="
    echo "================================================================"
    if ! docker_ok; then
        echo "SKIP  docker unavailable (not installed, or the daemon is down)"
    else
        # IDs already counted, so N tags of one image don't count N times over:
        # `docker images` reports the full image size against every tag, but the
        # layers are only freed once, when the last reference goes.
        counted_ids=" "
        for repo_name in "${DOCKER_IMAGES[@]}"; do
            # One line per tag: "<id> <repo:tag> <size>". --filter reference=
            # matches the repository across every tag it carries.
            #
            # Removal is by repo:tag, never by image ID. Several tags routinely
            # share one ID (a `docker tag` alias, a kind.local/ mirror, or an
            # unrelated image with identical content), and `docker rmi <id>`
            # deletes *every* tag pointing at it — which would take unrelated
            # projects' images down with ours. Removing the reference untags
            # just this one and frees the layers only when it was the last tag.
            while read -r img_id img_ref img_size; do
                [[ -n "$img_ref" ]] || continue
                img_kb=$(echo "$img_size" | si_to_kb)
                if [[ $DRY_RUN -eq 1 ]]; then
                    printf 'WOULD REMOVE  %-34s %s\n' "$img_ref" "$(human "$img_kb")"
                else
                    printf 'REMOVE  %-34s %s' "$img_ref" "$(human "$img_kb")"
                    # -f only overrides a stopped container still referencing
                    # the image; against a repo:tag it cannot widen the blast
                    # radius beyond that one reference.
                    if docker rmi -f "$img_ref" > /dev/null 2>&1; then
                        echo " -> gone"
                    else
                        echo " -> FAILED (in use by a running container?)"
                        continue
                    fi
                fi
                if [[ $counted_ids != *" $img_id "* ]]; then
                    counted_ids+="$img_id "
                    freed_kb=$((freed_kb + img_kb))
                fi
            done < <(docker images --filter "reference=$repo_name" \
                --format '{{.ID}} {{.Repository}}:{{.Tag}} {{.Size}}' 2> /dev/null)
        done
    fi
fi

echo ""
echo "================================================================"
if [[ $DRY_RUN -eq 1 ]]; then
    echo "=== Dry run: $(human "$freed_kb") would be freed ==="
else
    echo "=== Freed $(human "$freed_kb") ==="
fi
echo "================================================================"

# Whole-daemon total, for information only. Never pruned from here: it counts
# images, build cache and volumes belonging to every project on the machine,
# not just this one. --docker (above) removes this repo's images specifically.
if docker_ok; then
    # Four rows: images, containers, volumes, build cache.
    docker_reclaimable=$(docker system df --format '{{.Reclaimable}}' 2> /dev/null | si_to_kb)
    if [[ ${docker_reclaimable:-0} -gt 0 ]]; then
        echo ""
        printf 'Docker, whole daemon: %s reclaimable across ALL projects.\n' \
            "$(human "$docker_reclaimable")"
        if [[ $DOCKER -eq 0 ]]; then
            echo "  --docker removes just this repo's images; 'docker system prune'"
            echo "  would also drop other projects' images, volumes and build cache."
        else
            echo "  Mostly build cache and other projects' images — 'docker system"
            echo "  prune' reclaims it, but it is not scoped to this repo."
        fi
    fi
fi

if [[ $ALL -eq 0 && $STALE -eq 0 ]]; then
    echo "Cargo targets only. --all also drops node_modules, the Neon .node"
    echo "files, java/target, capi/build*, ios/.build and python/dist."
    echo "See --help for the full list."
fi
