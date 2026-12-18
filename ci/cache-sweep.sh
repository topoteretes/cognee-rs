#!/usr/bin/env bash
#
# Keep a Swatinem/rust-cache entry down to what the job that saves it used.
#
# Usage:
#   ci/cache-sweep.sh mark  <target dir>...   right after the rust-cache restore
#   ci/cache-sweep.sh sweep <target dir>...   as the job's last step
#
# WHY THIS EXISTS
#
# rust-cache decides what to keep by package *name*: every build unit of a
# non-workspace package survives its cleanup, whatever its hash. When the
# dependency resolution changes (any Cargo.lock / Cargo.toml edit) the job
# restores the previous entry through the restore-key fallback, cargo builds
# the changed units under new hashes next to the old ones, and the save keeps
# both. A bump of a widely used crate re-hashes everything above it, so each
# lockfile change on main adds another partial copy of the dependency tree to
# the entry, and nothing ever removes the old one.
#
# With cargo's v2 build-dir layout (the default on our toolchain) every unit is
# one directory, <target>/<profile>/build/<package>/<hash>/, whose fingerprint/
# subdirectory cargo reads for every unit of the build graph — fresh or not —
# to decide whether it is up to date. So:
#
#   mark   sets the access time of every restored fingerprint file to 2000-01-01
#          and records the time. Under `relatime` (the runner default) the next
#          read of a file whose atime is older than its ctime updates it.
#   sweep  deletes every unit directory none of whose fingerprint files was
#          read (atime) or written (mtime) since the mark: units this job's
#          cargo invocations never looked at. Units a cargo command built or
#          checked are kept, whether they were rebuilt or fresh.
#
# The sweep first proves that reads update atime on this filesystem; if they
# do not (a `noatime` mount), it deletes no unit and says so. Run `mark` before
# any cargo command, and `sweep` only after the last one whose units the cache
# should keep.
#
# sweep also deletes the downloaded crate archives, $CARGO_HOME/registry/
# cache/*/*.crate. rust-cache saves every one the build used (~170 MB of
# already-gzipped data in each root-workspace entry, so it does not compress),
# and every Rust job's entry carried its own copy. A run that restores an entry
# without them downloads the archives again: `cargo fetch` of the whole root
# lockfile from an empty CARGO_HOME takes ~5 s on a hosted runner, against ~2 s
# to restore the same bytes from the Actions cache. The unpacked -sys sources
# that rust-cache keeps (so their build scripts do not rerun) are left alone.

set -euo pipefail

if [ "$#" -lt 2 ]; then
    echo "usage: $0 mark|sweep <target dir>..." >&2
    exit 2
fi
mode=$1
shift

stamp_file=${RUNNER_TEMP:-/tmp}/cache-sweep.stamp

# Fingerprint files of every unit of every profile under the given target dirs
# (also nested ones such as target/<triple>/debug).
fingerprints() {
    find "$@" -path '*/build/*/fingerprint/*' -type f -print0 2>/dev/null
}

atime_works() {
    local probe
    probe=$(mktemp "${stamp_file}.atime.XXXXXX")
    echo probe > "$probe"
    touch -a -d '2000-01-01T00:00:00' "$probe"
    cat "$probe" > /dev/null
    local atime
    atime=$(stat -c %X "$probe")
    rm -f "$probe"
    [ "$atime" -gt 946771200 ]
}

case $mode in
mark)
    existing=()
    for t in "$@"; do [ -d "$t" ] && existing+=("$t"); done
    date +%s > "$stamp_file"
    if [ "${#existing[@]}" -eq 0 ]; then
        echo "cache-sweep: nothing restored under $*; marked the time only"
        exit 0
    fi
    # 2000-01-01 is older than any restored ctime, so the next read updates it.
    count=$(fingerprints "${existing[@]}" | tr -cd '\0' | wc -c)
    fingerprints "${existing[@]}" | xargs -0 -r touch -a -d '2000-01-01T00:00:00'
    echo "cache-sweep: marked $count restored fingerprint files under ${existing[*]}"
    ;;
sweep)
    stamp=0
    if [ ! -f "$stamp_file" ]; then
        echo "cache-sweep: no mark recorded (did the mark step run?); keeping every unit"
        set -- # no target dir to sweep
    elif ! atime_works; then
        echo "cache-sweep: reads do not update atime on this filesystem; keeping every unit"
        set --
    else
        stamp=$(cat "$stamp_file")
    fi
    : > "$stamp_file.removed"
    removed=0
    removed_kb=0
    kept=0
    for t in "$@"; do
        [ -d "$t" ] || continue
        before=$(du -sh "$t" | cut -f1)
        while IFS= read -r -d '' unit; do
            [ -d "$unit/fingerprint" ] || continue
            # Newest access or modification time of any fingerprint file, in
            # whole seconds (the files cargo reads to check freshness, and
            # writes when it builds the unit).
            newest=$(find "$unit/fingerprint" -type f -printf '%A@\n%T@\n' |
                cut -d. -f1 | sort -n | tail -n 1)
            if [ "${newest:-0}" -ge "$stamp" ]; then
                kept=$((kept + 1))
            else
                kb=$(du -sk "$unit" | cut -f1)
                removed_kb=$((removed_kb + kb))
                printf '%s\t%s\n' "$kb" "${unit#"$t"/}" >> "$stamp_file.removed"
                rm -rf -- "$unit"
                removed=$((removed + 1))
            fi
        done < <(find "$t" -mindepth 4 -maxdepth 5 -type d -path '*/build/*/*' \
            -regex '.*/build/[^/]+/[0-9a-f]+' -print0)
        # Drop package directories the sweep emptied.
        find "$t" -mindepth 3 -maxdepth 4 -type d -path '*/build/*' -empty -delete
        echo "cache-sweep: $t $before -> $(du -sh "$t" | cut -f1)"
    done
    echo "cache-sweep: removed $removed unused unit dirs ($((removed_kb / 1024)) MiB), kept $kept"
    if [ -s "$stamp_file.removed" ]; then
        echo "cache-sweep: largest removed units (KiB):"
        sort -rn "$stamp_file.removed" | head -n 15 | sed 's/^/  /'
    fi
    crates=${CARGO_HOME:-$HOME/.cargo}/registry/cache
    if [ -d "$crates" ]; then
        echo "cache-sweep: deleting $(du -sh "$crates" | cut -f1) of downloaded .crate archives in $crates"
        find "$crates" -name '*.crate' -type f -delete
    fi
    ;;
*)
    echo "usage: $0 mark|sweep <target dir>..." >&2
    exit 2
    ;;
esac
