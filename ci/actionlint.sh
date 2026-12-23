#!/usr/bin/env bash
# Lint every workflow under .github/workflows/ with actionlint, including its
# ShellCheck pass over each `run:` script.
#
# Both tools are pinned and checksum-verified. ShellCheck is pinned too, rather
# than taken from the runner image, because actionlint silently skips its
# ShellCheck pass when no `shellcheck` is on PATH. A runner image without it
# would turn this check into a green no-op, and an image upgrade could change
# the findings.
#
# The tarballs are kept in $ACTIONLINT_CACHE_DIR when it is set (CI restores it
# with actions/cache, so the `lint` gate does not depend on a github.com
# download on every run) and are checksum-verified on every use, cached or not.
#
# Pinned downloads exist for Linux x86_64 only (the CI runners). Elsewhere the
# script uses `actionlint` + `shellcheck` from PATH if both are installed
# (versions may then differ from CI's), and otherwise skips with a message, so
# scripts/check_all.sh stays runnable on every platform.
#
# Not covered: composite actions under .github/actions/ (e.g.
# free-disk-space/action.yml). actionlint only lints workflow files, so their
# `run:` scripts get no ShellCheck pass here.
#
# Usage: bash ci/actionlint.sh
set -euo pipefail

ACTIONLINT_VERSION=1.7.12
ACTIONLINT_SHA256=8aca8db96f1b94770f1b0d72b6dddcb1ebb8123cb3712530b08cc387b349a3d8
SHELLCHECK_VERSION=0.11.0
SHELLCHECK_SHA256=8c3be12b05d5c177a04c29e3c78ce89ac86f1595681cab149b65b97c4e227198

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

if [ "$(uname -s)-$(uname -m)" != "Linux-x86_64" ]; then
  if command -v actionlint >/dev/null && command -v shellcheck >/dev/null; then
    echo "ci/actionlint.sh: no pinned build for $(uname -s)-$(uname -m); using actionlint/shellcheck from PATH (versions may differ from CI)"
    cd "$repo_root"
    actionlint -version
    exec actionlint -shellcheck="$(command -v shellcheck)" .github/workflows/*.yml
  fi
  echo "ci/actionlint.sh: SKIP: no pinned build for $(uname -s)-$(uname -m) and actionlint/shellcheck not on PATH; CI's lint job runs it"
  exit 0
fi

work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/actionlint.XXXXXX")"
trap 'rm -rf "$work"' EXIT
cache="${ACTIONLINT_CACHE_DIR:-$work}"
cache="${cache/#\~/$HOME}" # a workflow env value keeps a literal leading ~
mkdir -p "$cache"

fetch() { # <url> <sha256> <dest>: reuse a cached copy only if its checksum matches
  if [ -f "$3" ] && echo "$2  $3" | sha256sum -c --quiet - 2>/dev/null; then
    return
  fi
  curl -fsSL --retry 3 -o "$3" "$1"
  echo "$2  $3" | sha256sum -c --quiet -
}

fetch "https://github.com/rhysd/actionlint/releases/download/v${ACTIONLINT_VERSION}/actionlint_${ACTIONLINT_VERSION}_linux_amd64.tar.gz" \
  "$ACTIONLINT_SHA256" "$cache/actionlint-${ACTIONLINT_VERSION}.tar.gz"
tar -xzf "$cache/actionlint-${ACTIONLINT_VERSION}.tar.gz" -C "$work" actionlint

fetch "https://github.com/koalaman/shellcheck/releases/download/v${SHELLCHECK_VERSION}/shellcheck-v${SHELLCHECK_VERSION}.linux.x86_64.tar.xz" \
  "$SHELLCHECK_SHA256" "$cache/shellcheck-${SHELLCHECK_VERSION}.tar.xz"
tar -xJf "$cache/shellcheck-${SHELLCHECK_VERSION}.tar.xz" -C "$work" --strip-components=1 "shellcheck-v${SHELLCHECK_VERSION}/shellcheck"

cd "$repo_root"
"$work/actionlint" -version
"$work/shellcheck" --version
"$work/actionlint" -shellcheck="$work/shellcheck" .github/workflows/*.yml
