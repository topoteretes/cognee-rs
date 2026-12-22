#!/usr/bin/env bash
# check_test_modules.sh — every integration-test file must belong to a test target.
#
# Most crates turn cargo's test auto-discovery off (`autotests = false`) and
# compile their ungated integration tests as modules of one aggregated binary,
# `tests/it.rs`, instead of one statically linked executable per file (see
# CONTRIBUTING.md § "Integration-test layout"). The price is that a new file
# under `tests/` is no longer picked up on its own: unless it is declared as a
# `mod` of `tests/it.rs` (or of another target) or given its own `[[test]]`
# entry, it never compiles and its tests never run — and nothing fails.
#
# This script closes that gap. For every crate with `autotests = false` it walks
# the module tree of each `[[test]]` target (following `mod name;` and
# `#[path = "..."] mod name;`) and fails if any of the files cargo would have
# auto-discovered or a helper module directory — `tests/*.rs`,
# `tests/*/main.rs`, `tests/*/mod.rs` — is reached by none of them. Fixture
# `.rs` files deeper in `tests/` are data, not code, and are not checked.
#
# It also fails if a feature-gated file — a file-level `#![cfg(... feature ...)]`,
# or `#[cfg(... feature ...)]` on the `mod` item that declares it — is compiled
# by a target that declares no `required-features`: such a module
# silently compiles to nothing in a lane without the feature, so the target
# reports green with its tests missing (.claude/CLAUDE.md "Feature-gated tests").
# Give the file its own `[[test]]` with `required-features` instead.
#
# Crates that keep auto-discovery are not checked: cargo builds every file there.
#
# Needs Python 3.11+ (tomllib) or the `tomli` package.
#
# Usage: scripts/check_test_modules.sh
set -euo pipefail

cd "$(dirname "$0")/.."

exec python3 - "$@" <<'PY'
import glob
import os
import re
import sys
try:
    import tomllib  # Python 3.11+
except ModuleNotFoundError:  # older python3 (e.g. stock macOS): the tomli backport
    try:
        import tomli as tomllib
    except ModuleNotFoundError:
        sys.exit("check_test_modules: needs Python 3.11+ (tomllib) or `pip install tomli`")

# Outer attributes may sit on the `mod` line or on lines above it.
MOD = re.compile(
    r"^[ \t]*(?:#\[[^\]]*\]\s*)*"
    r"(?:pub(?:\([^)]*\))?\s+)?mod\s+(?P<name>[A-Za-z_][A-Za-z0-9_]*)\s*;",
    re.M,
)
# A file-level cfg that mentions a cargo feature (`not(feature = ...)` included).
FEATURE_GATE = re.compile(r"^[ \t]*#!\[cfg\([^\]]*\bfeature\b", re.M)
# The same gate written on the declaring `mod` item: `#[cfg(feature = ...)] mod x;`.
MOD_FEATURE_GATE = re.compile(r"#\[cfg\([^\]]*\bfeature\b")
# A `#[path]` that is separated from its `mod` by other attributes.
PATH_ATTR = re.compile(r'#\[path\s*=\s*"([^"]+)"\]')


CHAR_LIT = re.compile(r"'(?:\\u\{[0-9A-Fa-f_]+\}|\\.|[^\\'\n])'")
RAW_STR = re.compile(r'b?r(#*)"')


def strip_comments(src):
    """`src` with every comment replaced by spaces (newlines kept), leaving
    string, raw-string and char literals intact, so a `"*/*"` or `"//"` inside
    a literal cannot swallow the code after it (`mod` lines included)."""
    out = []
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        two = src[i:i + 2]
        if two == "//":
            j = src.find("\n", i)
            j = n if j == -1 else j
            out.append(" " * (j - i))
            i = j
        elif two == "/*":  # Rust block comments nest
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            out.append(re.sub(r"[^\n]", " ", src[i:j]))
            i = j
        elif c in "rb" and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")) \
                and RAW_STR.match(src, i):
            m = RAW_STR.match(src, i)
            end = src.find('"' + m.group(1), m.end())
            end = n if end == -1 else end + 1 + len(m.group(1))
            out.append(src[i:end])
            i = end
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            out.append(src[i:j + 1])
            i = j + 1
        elif c == "'" and CHAR_LIT.match(src, i):  # a char literal, not a lifetime
            m = CHAR_LIT.match(src, i)
            out.append(m.group(0))
            i = m.end()
        else:
            out.append(c)
            i += 1
    return "".join(out)


def children(path, is_dir_owner):
    """Module files declared by the file at `path` (non-inline `mod` items), as
    (file, owns_its_directory, feature_gated_on_the_mod_item) triples."""
    src = strip_comments(open(path, encoding="utf-8").read())
    here = os.path.dirname(path)
    base = here if is_dir_owner else os.path.join(here, os.path.splitext(os.path.basename(path))[0])
    out = []
    for m in MOD.finditer(src):
        block = m.group(0)
        gated = bool(MOD_FEATURE_GATE.search(block))
        attr = PATH_ATTR.search(block)
        if attr:
            # A `#[path]` on a non-inline `mod` is relative to the declaring file's directory.
            out.append((os.path.normpath(os.path.join(here, attr.group(1))), True, gated))
            continue
        name = m.group("name")
        flat = os.path.join(base, name + ".rs")
        nested = os.path.join(base, name, "mod.rs")
        if os.path.isfile(flat):
            out.append((os.path.normpath(flat), False, gated))
        elif os.path.isfile(nested):
            out.append((os.path.normpath(nested), True, gated))
    return out


failures = []
for manifest in sorted(glob.glob("crates/*/Cargo.toml")):
    crate = os.path.dirname(manifest)
    tests = os.path.join(crate, "tests")
    if not os.path.isdir(tests):
        continue
    cfg = tomllib.load(open(manifest, "rb"))
    if cfg.get("package", {}).get("autotests", True):
        continue

    reached = set()
    for t in cfg.get("test", []):
        if "path" in t:
            root = os.path.normpath(os.path.join(crate, t["path"]))
        else:  # cargo's inference: tests/<name>.rs, else tests/<name>/main.rs
            root = os.path.normpath(os.path.join(tests, t["name"] + ".rs"))
            if not os.path.isfile(root):
                root = os.path.normpath(os.path.join(tests, t["name"], "main.rs"))
        if not os.path.isfile(root):
            failures.append(f"{manifest}: [[test]] {t['name']}: path {root} does not exist")
            continue
        gated_target = bool(t.get("required-features"))
        seen = set()
        stack = [(root, True, False)]
        while stack:
            path, owner, mod_gated = stack.pop()
            if path in seen:
                continue
            seen.add(path)
            if not gated_target and mod_gated:
                failures.append(
                    f"{path}: declared under `#[cfg(...feature...)]` in [[test]] {t['name']}, which has no "
                    f"required-features — give the file its own [[test]] with required-features in {manifest}"
                )
            if not gated_target and FEATURE_GATE.search(open(path, encoding="utf-8").read()):
                failures.append(
                    f"{path}: file-level `#![cfg(...feature...)]` in [[test]] {t['name']}, which has no "
                    f"required-features — give the file its own [[test]] with required-features in {manifest}"
                )
            # Files named mod.rs / main.rs / lib.rs and crate roots own their directory.
            stack.extend(children(path, owner or os.path.basename(path) in ("mod.rs", "main.rs", "lib.rs")))
        reached |= seen

    candidates = glob.glob(os.path.join(tests, "*.rs"))
    candidates += glob.glob(os.path.join(tests, "*", "main.rs"))
    candidates += glob.glob(os.path.join(tests, "*", "mod.rs"))
    for f in sorted(os.path.normpath(c) for c in candidates):
        if f not in reached:
            if f.endswith(os.sep + "main.rs"):
                # A `tests/<dir>/main.rs` is a crate root, not a module: a plain
                # `mod <dir>;` in it.rs would look for `<dir>/mod.rs` and fail
                # to compile.
                d = os.path.basename(os.path.dirname(f))
                hint = (f"declare it as its own [[test]] (name = \"{d}\") in {manifest}, or add "
                        f"`#[path = \"{d}/main.rs\"] mod {d};` to {tests}/it.rs")
            else:
                name = (os.path.basename(os.path.dirname(f)) if f.endswith(os.sep + "mod.rs")
                        else os.path.splitext(os.path.basename(f))[0])
                hint = f"add `mod {name};` to {tests}/it.rs, or declare it as its own [[test]] in {manifest}"
            failures.append(f"{f}: not compiled by any test target of {crate} — {hint}")

if failures:
    print("check_test_modules: integration-test files not compiled as they must be:", file=sys.stderr)
    for f in failures:
        print(f"  {f}", file=sys.stderr)
    sys.exit(1)
print("check_test_modules: every integration-test file belongs to a test target.")
PY
