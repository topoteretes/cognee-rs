#!/usr/bin/env bash
#
# Feature-unification contracts that keep CI's feature lanes on the cached
# workspace build. Dependency resolution only (`cargo tree`), no rustc: about
# two seconds. Run by the `lint` jobs of .github/workflows/ci.yml and
# community.yml, and by scripts/check_all.sh.
#
# Why these exist: a `cargo test -p <crate> --features ...` step resolves
# features for that package alone, so every dependency whose feature set differs
# from the workspace build gets a new unit hash and recompiles. For anything that
# reaches arrow (lancedb, datafusion, lance) that is 10+ minutes on a CI runner,
# while the tests themselves take seconds. The lanes therefore run as
# `cargo test --workspace --test <target>`, which resolves exactly like the
# `test` job's cached `cargo nextest run --workspace` build. Two things can
# silently break that, and each check below guards one:
#
# 1. `cognee-vector` must build with `lancedb` in the workspace build. The
#    `cargo test -p cognee-vector --features lancedb` lane was dropped from
#    `feature-lanes` because the workspace `test` run already executes every one
#    of its tests with that feature on (and capi-check / bindings-check compile
#    cognee-vector with exactly [lancedb, testing]). If a change ever stops the
#    workspace from enabling it, those tests would stop running in CI without
#    anything failing -- so fail here instead, and restore the lane.
#
#    Likewise `telemetry` in cognee-telemetry and cognee-observability: the
#    `telemetry-lanes` job dropped its `cargo test -p <crate> --features
#    telemetry` steps because the workspace `test` run executes all those tests
#    (and doctests) with it on, and its `cargo doc --features telemetry` because
#    the `docs` job's plain `cargo doc --no-deps` documents the same units. The
#    check resolves without dev-dependencies, as `cargo doc` does, so it covers
#    both.
#
# 2. Some lane steps add features to the workspace build: the `docs` job's
#    config-key golden step (`cognee/session-fs,cognee/session-redis`) and the
#    pggraph lane's cognify step (`cognee-cognify/pggraph`). Each may add
#    packages (redis and its deps compile fresh, which is cheap), but it must
#    not change the feature set of any third-party package the
#    plain workspace build already has: one such change re-hashes that package
#    and everything above it. That is not hypothetical -- redis turns on
#    `num-bigint/default`, which re-hashed arrow-buffer and the whole
#    arrow -> datafusion -> lance chain until crates/lib/Cargo.toml pinned the
#    feature with a dev-dependency. Workspace members are excluded: the point of
#    each step is to change a member's features, so it and its dependents
#    rebuild by design, and they are cheap compared with the arrow stack.
#
# Output is captured into variables and grepped as here-strings rather than
# piped into `grep -q`: under `pipefail`, `grep -q` exiting at the first match
# would SIGPIPE `cargo tree` mid-output and fail the step on success.

set -euo pipefail

# Every `--features` set a CI step adds to a `--workspace` build. Add a new one
# here whenever a lane step does the same.
EXTRA_FEATURE_SETS=(
  "cognee/session-fs,cognee/session-redis" # ci.yml docs: config-key golden
  "cognee-cognify/pggraph"                 # ci.yml pggraph-postgres: cognify step
)

# ── 1. lancedb on in the workspace build ───────────────────────────────────
vector_tree=$(cargo tree --workspace --locked -e features -i cognee-vector --depth 1)
if ! grep -qF 'cognee-vector feature "lancedb"' <<<"$vector_tree"; then
  echo "::error::The workspace build no longer enables cognee-vector's 'lancedb' feature. The cognee-vector LanceDB tests only run in CI because the workspace 'test' job builds them with it; restore a 'cargo test -p cognee-vector --features lancedb' step in ci.yml's 'feature-lanes' job (and update scripts/ci/check_feature_unification.sh), or turn the feature back on."
  exit 1
fi
echo "ok: the workspace build enables cognee-vector/lancedb"

for pkg in cognee-telemetry cognee-observability; do
  tel_tree=$(cargo tree --workspace --locked -e features,normal,build -i "$pkg" --depth 1)
  if ! grep -qF "$pkg feature \"telemetry\"" <<<"$tel_tree"; then
    echo "::error::The workspace build (without dev-dependencies) no longer enables $pkg's 'telemetry' feature. Its telemetry-feature tests and rustdoc only run in CI because the workspace 'test' and 'docs' jobs build it with that feature; restore the 'cargo test -p $pkg --features telemetry' and 'cargo doc --no-deps --features telemetry' steps in ci.yml's 'telemetry-lanes' job (and update scripts/ci/check_feature_unification.sh), or turn the feature back on."
    exit 1
  fi
  echo "ok: the workspace build enables $pkg/telemetry"
done

# ── 2. extra lane features add packages but re-hash none ───────────────────
# One line per (package, feature set), with cargo tree's `(*)` de-dup marker
# dropped and workspace members (path packages, printed as `name vX (/path)`)
# left out. A package can legitimately appear with two feature sets (host and
# target builds of a build-dependency), so whole lines are compared, not keys.
feature_lines() {
  local tree
  tree=$(cargo tree --workspace --locked -e normal,build,dev --prefix none \
    -f '{p} [{f}]' "$@")
  awk '{ sub(/ \(\*\)$/, "") } !/ \(\//' <<<"$tree" | sort -u
}

base=$(feature_lines)
status=0
for features in "${EXTRA_FEATURE_SETS[@]}"; do
  with_extra=$(feature_lines --features "$features")

  # Lines in only one of the two builds whose package also exists in the other
  # build: a feature-set change. Lines whose package exists in only one build
  # are packages added (or removed) outright, which leave the shared ones
  # untouched.
  drift=$(
    awk '
      function key(line) { sub(/ \[[^]]*\]$/, "", line); return line }
      FNR == 1 { file++ }
      file == 1 { a[$0] = 1; ka[key($0)] = 1; next }
      { b[$0] = 1; kb[key($0)] = 1 }
      END {
        for (l in a) if (!(l in b) && (key(l) in kb)) print "  without: " l
        for (l in b) if (!(l in a) && (key(l) in ka)) print "  with:    " l
      }
    ' <(printf '%s\n' "$base") <(printf '%s\n' "$with_extra") | sort
  )
  if [[ -n "$drift" ]]; then
    printf '%s\n' "$drift"
    echo "::error::'--features $features' changes the feature set of the third-party package(s) above, so the CI step that adds it to the workspace build re-hashes them (and everything that depends on them) instead of reusing the cached workspace build. Pin the extra features in the workspace build -- see the num-bigint dev-dependency in crates/lib/Cargo.toml for the pattern."
    status=1
  else
    echo "ok: --features $features only adds packages; no shared package changes features"
  fi
done
exit "$status"
