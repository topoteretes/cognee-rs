#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PYTHON_DIR="$(dirname "$SCRIPT_DIR")"

cd "$PYTHON_DIR"

echo "================================================================"
echo "=== Python: Building bindings with maturin ==="
echo "================================================================"

if ! command -v maturin &> /dev/null; then
    echo "ERROR: maturin not found. Install it with: pip install maturin"
    exit 1
fi

# Drop any stale prebuilt extension module from a previous Python version or
# architecture so it cannot shadow the freshly-built one.
rm -f cognee_py/_native*.so

# --extras installs the [test] extra's dependencies as part of this same
# dev-profile install, which is why there is no `pip install -e ".[test]"`
# afterwards. That command looked free but was not: it handed the build to the
# maturin PEP-517 backend, which defaults to --release, so the whole ~630-crate
# graph was compiled a second time in a second profile — measured at 9.8 GiB of
# target/release and ~4 minutes — purely to land two pure-Python wheels.
#
# Let maturin/pip resolve the specifiers rather than parsing pyproject.toml
# here: they handle PEP 508 markers, quoting and spaces correctly, and this
# script then needs no TOML parser (python < 3.11 has no stdlib tomllib).
maturin develop --extras test

echo ""
echo "================================================================"
echo "=== Python: Running tests ==="
echo "================================================================"

pytest tests/ -v

# The extension is an abi3 (stable-ABI) module — `pyo3/abi3-py39` in
# Cargo.toml — so the one `cognee_py/_native.abi3.so` built above loads on
# every CPython >= 3.9. COGNEE_PY_CHECK_EXTRA_PYTHONS (space-separated
# interpreter names or paths; CI passes `python3.9 python3.11`) runs the same
# suite against that same file under further interpreters, with no rebuild.
# Each gets a throwaway venv holding only the [test] extra; the package itself
# comes from this directory via PYTHONPATH, exactly as the editable install
# above serves it (incl. the `cognee` shim test_compat_api imports).
# Each interpreter needs the stdlib `venv` with ensurepip — on Debian/Ubuntu
# system Pythons that is the separate `python3.X-venv` package
# (actions/setup-python interpreters ship it).
if [[ -n "${COGNEE_PY_CHECK_EXTRA_PYTHONS:-}" ]]; then
    shopt -s nullglob
    native=(cognee_py/_native*.so)
    shopt -u nullglob
    if [[ ${#native[@]} -ne 1 || "${native[0]}" != *.abi3.so ]]; then
        echo "ERROR: expected exactly one cognee_py/_native.abi3.so, found: ${native[*]:-none}" >&2
        echo "       (an interpreter-specific build cannot be tested under other Pythons)" >&2
        exit 1
    fi
    # The [test] extra's requirements, as the install above resolved them from
    # pyproject.toml — read back from the installed metadata so this script
    # still needs no TOML parser.
    # A command substitution (not `< <(…)`), so a failing script fails check.sh.
    # The interpreter `maturin develop` installed into: the active venv's
    # (maturin develop requires one), not whatever `python` PATH finds first.
    build_python="${VIRTUAL_ENV:+$VIRTUAL_ENV/bin/}python"
    test_reqs_text="$("$build_python" - <<'PY'
import re
import sys
from importlib.metadata import PackageNotFoundError, requires

try:
    reqs = requires("cognee-py") or []
except PackageNotFoundError:
    sys.exit(f"cognee-py is not installed in {sys.executable}; "
             "run check.sh from the venv `maturin develop` installed into")
for req in reqs:
    spec, _, marker = req.partition(";")
    if re.fullmatch(r"""\s*extra\s*==\s*["']test["']\s*""", marker):
        print(spec.strip())
    elif re.search(r"""extra\s*==\s*["']test["']""", marker):
        raise SystemExit(f"unsupported marker on a [test] requirement: {req!r}")
PY
)"
    mapfile -t test_reqs <<<"$test_reqs_text"
    if [[ -z "$test_reqs_text" ]]; then
        echo "ERROR: found no [test] requirements in the installed cognee-py metadata" >&2
        exit 1
    fi
    venv_root="$(mktemp -d "${TMPDIR:-/tmp}/cognee-py-check.XXXXXX")"
    trap 'rm -rf "$venv_root"' EXIT
    i=0
    for interp in $COGNEE_PY_CHECK_EXTRA_PYTHONS; do
        i=$((i + 1))
        echo ""
        echo "================================================================"
        echo "=== Python: Running tests under $interp (same ${native[0]}) ==="
        echo "================================================================"
        # Indexed, so two interpreters with the same basename
        # (/opt/a/bin/python3, /opt/b/bin/python3) never share a venv.
        venv="$venv_root/$i-$(basename "$interp")"
        "$interp" -m venv "$venv"
        "$venv/bin/python" -m pip install --quiet --disable-pip-version-check "${test_reqs[@]}"
        "$venv/bin/python" --version
        PYTHONPATH="$PYTHON_DIR${PYTHONPATH:+:$PYTHONPATH}" "$venv/bin/python" -m pytest tests/ -v
    done
fi

echo ""
echo "================================================================"
echo "=== Python: Smoke-testing examples (credential-gated) ==="
echo "================================================================"

# Run the core example only when LLM credentials are present.
# Uses MOCK_EMBEDDING=true to skip the ONNX model download (fast, no GPU).
# Prints a SKIP message and exits 0 when OPENAI_URL or OPENAI_TOKEN is absent,
# matching the C API examples' skip-guard pattern.
if [[ -n "${OPENAI_URL:-}" && -n "${OPENAI_TOKEN:-}" ]]; then
    echo "Credentials detected — running add_cognify_search.py with MOCK_EMBEDDING=true"
    MOCK_EMBEDDING=true python examples/add_cognify_search.py
else
    echo "SKIP: OPENAI_URL or OPENAI_TOKEN not set — skipping example smoke test"
fi

echo ""
echo "================================================================"
echo "=== Python check passed ==="
echo "================================================================"
