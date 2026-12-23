#!/usr/bin/env bash
# Lint every workflow under .github/workflows/ with actionlint, including its
# ShellCheck pass over each `run:` script.
#
# Both tools are pinned and checksum-verified. ShellCheck is pinned too, rather
# than taken from the runner image, because actionlint silently skips its
# ShellCheck pass when no `shellcheck` is on PATH. A runner image without it
# would turn this check into a green no-op, and an image upgrade could change
# the findings. Linux x86_64 only (the CI runners). Elsewhere, install both
# tools and run `actionlint` from the repository root.
#
# Usage: bash ci/actionlint.sh
set -euo pipefail

ACTIONLINT_VERSION=1.7.12
ACTIONLINT_SHA256=8aca8db96f1b94770f1b0d72b6dddcb1ebb8123cb3712530b08cc387b349a3d8
SHELLCHECK_VERSION=0.11.0
SHELLCHECK_SHA256=8c3be12b05d5c177a04c29e3c78ce89ac86f1595681cab149b65b97c4e227198

if [ "$(uname -s)-$(uname -m)" != "Linux-x86_64" ]; then
  echo "ci/actionlint.sh: only Linux x86_64 is supported; install actionlint + shellcheck and run actionlint directly" >&2
  exit 1
fi

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/actionlint.XXXXXX")"
trap 'rm -rf "$work"' EXIT

fetch() { # <url> <sha256> <dest>
  curl -fsSL --retry 3 -o "$3" "$1"
  echo "$2  $3" | sha256sum -c --quiet -
}

fetch "https://github.com/rhysd/actionlint/releases/download/v${ACTIONLINT_VERSION}/actionlint_${ACTIONLINT_VERSION}_linux_amd64.tar.gz" \
  "$ACTIONLINT_SHA256" "$work/actionlint.tar.gz"
tar -xzf "$work/actionlint.tar.gz" -C "$work" actionlint

fetch "https://github.com/koalaman/shellcheck/releases/download/v${SHELLCHECK_VERSION}/shellcheck-v${SHELLCHECK_VERSION}.linux.x86_64.tar.xz" \
  "$SHELLCHECK_SHA256" "$work/shellcheck.tar.xz"
tar -xJf "$work/shellcheck.tar.xz" -C "$work" --strip-components=1 "shellcheck-v${SHELLCHECK_VERSION}/shellcheck"

cd "$repo_root"
"$work/actionlint" -version
"$work/shellcheck" --version
"$work/actionlint" -shellcheck="$work/shellcheck" .github/workflows/*.yml
