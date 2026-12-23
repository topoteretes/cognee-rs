# Release runbook

Releasing cognee-rust is a **two-phase, release-PR-driven** flow:

1. **Open** — label an issue `release:X.Y.Z` → a bot opens a `release/X.Y.Z` PR
   that bumps every version and updates the changelog. Nothing is published.
2. **Verify** — the normal PR CI builds everything and dry-run-packages the
   crates; you review the changelog and the green checks.
3. **Publish** — merging the PR (with a required-reviewer approval on the publish
   job) publishes to **crates.io + npm + Maven Central + the C-API GitHub
   Release**.

## TL;DR — cut a release

1. Make sure `main` is green and the [required secrets](#required-secrets-and-setup) exist.
2. Open a tracking issue (e.g. "Release 0.1.3") and add a label named exactly
   `release:0.1.3`.
3. A `release/0.1.3` PR opens automatically. Wait for CI, review the `CHANGELOG.md`
   diff, approve, and **merge**.
4. Approve the `release` environment gate on the **release-publish** run. Done.

Only users with write access can add labels or approve the environment, so those
are the authorization gates.

## The flow in detail

### Phase 1 — `release-open.yml` (trigger: `release:X.Y.Z` label on an issue)
Uses `RELEASE_PAT`. Creates branch `release/X.Y.Z`, runs
[`scripts/release/set-version.sh`](../scripts/release/set-version.sh),
regenerates the changelog with `git-cliff` ([`cliff.toml`](../cliff.toml)),
commits, pushes, and opens a PR labelled `autorelease:pending`. The PAT (not
`GITHUB_TOKEN`) is required so the PR triggers CI.

### Phase 1 verification — the PR checks (all pre-existing, plus one)
- `ci.yml` — workspace build/test + `capi-check` (C library) + `bindings-check` (Neon
  addon + JNI library) + `python-check`. Runs on same-repo PRs, so the release branch qualifies.
- `publish-dry-run.yml` — `cargo publish --dry-run` over every crate. **Note it
  deliberately SKIPS on `release/*` PRs**, so it is not part of this barrier: a
  release branch bumps every internal `cognee-* = "^X.Y.Z"` requirement to a
  version not yet on the index, which a per-crate dry run cannot resolve. It
  gates normal PRs and `main`; the ordered real publish is the only thing that
  exercises a release branch's dependency graph.
- `release-verify.yml` (release branches only) — asserts every version location
  is consistent ([`assert-version.sh`](../scripts/release/assert-version.sh)) and
  runs an early `npm whoami` to confirm the npm token.

A human reviews the changelog diff + green checks, approves the review, and merges.

**What the changelog review must actually check** — `cliff.toml` drops
repo-internal churn (CI, chores, cassettes, benchmark/fixture scopes, intra-PR
review fixups, build plumbing) so the generated section is user-facing by
default. Two things it cannot do for you:

- **Reposition the breaking notes.** The generated section is inserted directly
  after the `## [Unreleased]` marker, so any hand-written `### Breaking changes`
  prose ends up *below* it. Move that block to the top of the new version's
  section (see the `RELEASER:` comment in `CHANGELOG.md`).
- **Catch a mis-typed commit.** The skip rules are categorical, so a user-facing
  change committed as `chore:`/`ci:` — or whose subject happens to mention a
  plumbing keyword — is silently dropped. Skim `git log <prev-tag>..HEAD` against
  the generated bullets and hand-add anything missing.

### Phase 2 — `release-publish.yml` (trigger: the release PR is merged)
Runs behind the **`release` environment** (required reviewers). Order:
0. **Preflight** — `cargo owner --list cognee-models` and `npm whoami` (real
   authenticated calls; `cargo publish --dry-run` does **not** validate a token,
   so this is the only way to fail before anything irreversible), plus an
   assertion that **every crate name in `publish-order.sh` already exists on
   crates.io** (see [New crates](#new-crates-must-be-reserved-first)).
1. **crates.io** — `cargo publish` each crate in
   [`publish-order.sh`](../scripts/split/publish-order.sh) order (cargo waits for
   the index between dependents; already-published versions are skipped, so
   re-runs are safe).
2. **Tag** — push `vX.Y.Z` with `RELEASE_PAT`, which cascades into:
   - `capi-release.yml` → 4 per-platform C-API tarballs (linux-x86_64,
     linux-aarch64, macos-aarch64, windows-x86_64) attached to the Release.
     x86_64-apple-darwin is intentionally not built — `ort` ships no prebuilt
     ONNX Runtime for it (mirrors ts-prebuild dropping darwin-x64).
   - `ts-prebuild.yml` → prebuilt `.node` binaries + `@cognee/neon-*` and
     `@cognee/cognee-ts` npm packages (gated on `NPM_TOKEN`).
   - `java-prebuild.yml` → 4 per-platform classifier jars (linux-x86_64,
     linux-aarch_64, osx-aarch_64, windows-x86_64) + the main/sources/javadoc
     jars, GPG-signed and uploaded as a bundle to the Central Portal as
     `io.github.topoteretes:cognee:X.Y.Z` (gated on `MAVEN_CENTRAL_PASSWORD`).
     `autoPublish=false` — the bundle lands in the Portal and **a human must
     review and release it**, so Maven Central is the one target that is not
     fully automatic. Its version comes solely from `java/pom.xml`, and Central
     releases are immutable: re-deploying an existing version fails.

   All three build both Linux legs through `cross`, in pinned images
   (`ci/cross/*.Dockerfile`), so the oldest glibc / libstdc++ / libgcc_s the
   Linux artifacts load on is fixed by those images rather than by the GitHub
   runner: glibc 2.39 on x86_64 (Ubuntu 24.04; ort's prebuilt ONNX Runtime
   rules out anything below 2.38) and 2.39 on aarch64 (Ubuntu 24.04; lbug
   0.23 needs GCC 13's libstdc++, and there is no GCC 13 aarch64 cross
   toolchain for 22.04).
   [`ci/linux-glibc-floor.txt`](../ci/linux-glibc-floor.txt) records the
   promise; every Linux leg asserts it on the artifact before upload, and
   ci.yml's `capi-check` asserts the x86_64 floor on every PR. Changes to the
   build environment also run the three workflows on the PR (Linux legs only;
   nothing publishes from a PR).
3. **GitHub Release** — created/updated with the changelog section.

`ios.yml` is **not** part of the release. It is a `main`/PR check only — it
links both iOS targets with `cargo rustc --crate-type cdylib` and type-checks
the Swift wrapper with `swiftc -typecheck` — and ships no artifact; the Swift
package is consumed from source.

Publishing crates.io *before* the tag cascade means a crates.io failure aborts
before any npm / C-API artifact ships.

## Version locations (all bumped by `set-version.sh`)

| Location | How |
|---|---|
| Root `Cargo.toml` + internal `cognee-*` dep reqs in `crates/*/Cargo.toml` | `cargo set-version --workspace` |
| `capi/Cargo.toml` | `cargo set-version --manifest-path capi/Cargo.toml` |
| `ts/cognee-ts-neon/Cargo.toml` | `cargo set-version --manifest-path …` |
| `ts/package.json` + `@cognee/neon-*` pins + `ts/platform-packages/*/package.json` | node script |
| `java/cognee-java-jni/Cargo.toml` | `cargo set-version --manifest-path …` (bindings/ workspace member, like ts-neon) |
| `java/pom.xml` (`<project>` version) | python edit, anchored to the `io.github.topoteretes:cognee` coordinates so dependency/plugin `<version>` tags are untouched |
| `python/` (`cognee-python`) | **automatic** — inherits `version.workspace`; `pyproject.toml` is `dynamic` |

The Python binding is **not published to PyPI**; users build from source
(`cd python && maturin develop`, or `maturin build --release`) — which
yields one `cp39-abi3` wheel per platform, since the extension targets the
stable ABI (`pyo3/abi3-py39` in `python/Cargo.toml`). A future PyPI workflow
therefore needs one wheel per OS/arch, not one per Python version.

## New crates must be reserved first

**Before a release that introduces a new `cognee-*` crate, publish a `0.0.0`
placeholder for it.** Otherwise the release aborts in preflight.

Why: publishing a brand-new crate *name* requires the crates.io **`publish-new`**
token scope, while updating an existing crate only needs `publish-update`.
crates.io offers no way to introspect a token's scopes, and `cargo owner --list`
only proves the token can read a crate that already exists — so a token holding
just `publish-update` passes every check and then **403s partway down the publish
loop**, leaving some crates live at the new version, the rest not, and no tag.

That is not hypothetical: cutting 0.2.0, 14 crates published and then
`cognee-components` failed with `403 Forbidden: this token does not have the
required permissions`, and the release had to be finished with a re-issued token.

Since the scope cannot be probed, `release-publish.yml` asserts the property that
makes it moot — every name in
[`publish-order.sh`](../scripts/split/publish-order.sh) must already be on
crates.io, so every release publish is an *update*. Reserving a name is a one-off
action at crate-creation time, not release time; `cognee` itself sat as a `0.0.0`
placeholder until 0.2.0 filled it in.

```bash
# From the new crate's directory, with version = "0.0.0" in its Cargo.toml:
cargo publish -p cognee-<newcrate>
# then restore the workspace-inherited version and commit
```

If `CARGO_REGISTRY_TOKEN` definitely holds `publish-new` and you would rather
publish new names directly, re-trigger via `workflow_dispatch` with
`allow_new_crates=true`. That only skips the check — if the scope is in fact
missing, you get the partial release the check exists to prevent.

## Required secrets and setup

| Secret | Scope | Used by |
|---|---|---|
| `RELEASE_PAT` | Repo secret. Fine-grained PAT scoped to this repo with **Contents: Read and write**, **Pull requests: Read and write**, **Issues: Read and write** (or a classic PAT with the `repo` scope). The owner only needs **write** access, not admin — the flow never pushes to `main` (it pushes a `release/*` branch and a tag; `main` advances via the PR merge). It must be a PAT rather than `GITHUB_TOKEN` so the opened PR triggers CI and the pushed tag cascades. | `release-open.yml` (open PR, push branch), `release-publish.yml` (push tag, create Release) |
| `CARGO_REGISTRY_TOKEN` | **Environment** secret on `release`. crates.io token with publish rights for all `cognee-*` crates. Needs **`publish-update`**; also **`publish-new`** if you publish unreserved crate names (see [New crates](#new-crates-must-be-reserved-first)). Scope it to all crates or a pattern covering `cognee` **and** `cognee-*` — a list of literal names silently omits new ones. | `release-publish.yml` preflight + publish |
| `NPM_TOKEN` | Repo secret. npm token with publish rights to the `@cognee` org. | `release-verify.yml`, `ts-prebuild.yml`, `release-publish.yml` preflight |
| `MAVEN_CENTRAL_USERNAME` / `MAVEN_CENTRAL_PASSWORD` | Repo secrets. Central Portal user token for `io.github.topoteretes`. `MAVEN_CENTRAL_PASSWORD` doubles as the publish gate — absent, the Java deploy silently no-ops. | `java-prebuild.yml` |
| `MAVEN_GPG_PRIVATE_KEY` / `MAVEN_GPG_PASSPHRASE` | Repo secrets. GPG key used to sign the Maven artifacts (Central requires signatures). | `java-prebuild.yml` |

**One-time setup:** in **Settings → Environments**, create an environment named
`release`, add the required reviewers who must approve each publish, and store
`CARGO_REGISTRY_TOKEN` as an environment secret there (so it stays encrypted
until a reviewer approves the publish job).

## Manual fallback

```bash
# Bump every version to X.Y.Z (needs cargo-edit + node), then assert + preview:
bash scripts/release/set-version.sh 0.1.3
bash scripts/release/assert-version.sh 0.1.3
git-cliff --unreleased --tag v0.1.3 --strip all      # changelog preview

# Preflight tokens (these actually authenticate; dry-runs do not):
cargo owner --list -p cognee-models                  # crates.io
npm whoami --registry https://registry.npmjs.org     # npm

# Publish crates.io in dependency order, then tag (tag push drives capi/ts):
scripts/split/publish-order.sh | while read -r c; do cargo publish -p "$c"; done
git commit -am "chore: release v0.1.3" && git tag -a v0.1.3 -m "cognee-rust v0.1.3"
git push origin main v0.1.3
```

## Pre-flight checklist

1. `main` is green (`ci.yml`, `publish-dry-run.yml`, cross-SDK parity where applicable).
2. `scripts/check_all.sh` passes locally.
3. `CARGO_REGISTRY_TOKEN` owns (or can create) every `cognee-*` crate name.
4. The `release` environment exists with required reviewers.

## Post-release

1. Verify the GitHub Release has the C-API tarballs attached and the changelog body.
2. Verify installs: `npm install @cognee/cognee-ts@X.Y.Z` and a `maturin develop`
   smoke build for the Python binding.
3. Confirm the `cognee-*` crates are live on crates.io.
4. **Release the Maven bundle** — `java-prebuild.yml` uploads with
   `autoPublish=false`, so the deploy is not live until someone reviews and
   releases it in the [Central Portal](https://central.sonatype.com/publishing).
   Then confirm `io.github.topoteretes:cognee:X.Y.Z` resolves.

## Notes / tradeoffs

- **PR-time build verification is native, not full-matrix.** `ci.yml` builds the
  C library and Neon addon for the runner's platform on the release PR; the full
  5-platform C-API and 4-platform npm matrices run at publish (tag) time. To also
  cross-compile all platforms on the release PR, add a `release/*`-gated
  `pull_request` trigger to `capi-release.yml` / `ts-prebuild.yml` (build only,
  publish gated off) — heavier CI, stronger guarantee.
- **First release after this change (0.1.3):** only `v0.1.0` is tagged, so
  git-cliff's `--unreleased` span includes the never-tagged 0.1.1/0.1.2 commits.
  Review/trim the generated changelog section in the release PR before merging.
- **Merge this infrastructure to `main` via a normal PR before cutting a
  release.** `release-publish.yml` is triggered by `pull_request: closed`, which
  GitHub evaluates from the workflow file on the PR's *base* branch (`main`). If
  it were introduced by a release PR it could not trigger its own publish; once
  it is on `main` (via the setup PR), every subsequent release PR publishes
  correctly.
- **npm publish scope is not fully preflighted.** `npm whoami` proves the token
  authenticates, not that it can publish to `@cognee`. The npm publish itself
  runs in the tag-cascaded `ts-prebuild.yml` (idempotent, not environment-gated),
  so a scope failure there does not roll back crates.io — see recovery below.

## Recovery from a partial release

The publish order is: crates.io → tag push → (cascade) npm + C-API → GitHub
Release. If it fails partway:

- **crates.io loop failed midway** — for a transient failure, use **"Re-run
  failed jobs"** (reuses the same workflow; already-published crates are skipped
  and the tag is only pushed after all crates succeed). If the fix was a change
  to `release-publish.yml` itself, "Re-run" would reuse the *old* file — instead
  land the fix on `main` and re-trigger with
  `gh workflow run release-publish.yml -f version=X.Y.Z` (the `workflow_dispatch`
  path publishes from `main`, still behind the `release` approval gate).

  If it failed with **`403 Forbidden: this token does not have the required
  permissions`**, the token is missing a scope for that specific crate — almost
  always `publish-new` on a brand-new name (see
  [New crates](#new-crates-must-be-reserved-first)). Re-issue
  `CARGO_REGISTRY_TOKEN` on the `release` environment with `publish-new` +
  `publish-update` and a crate scope covering `cognee` and `cognee-*`, then
  "Re-run failed jobs" — a re-run re-reads secrets, so no workflow change is
  needed. Crates already published stay published; the loop skips them.
- **Tag pushed but the npm / C-API cascade failed** (e.g. `ts-prebuild.yml` hit a
  transient npm error) — re-running `release-publish` will **not** re-fire the
  cascade (it skips the already-pushed tag). Instead re-run the failed workflow
  directly: `capi-release.yml` (`workflow_dispatch` with the tag) and/or
  `ts-prebuild.yml` (`workflow_dispatch`). Both are idempotent — they skip
  platforms/packages already published.
- **The Java deploy failed** — re-run `java-prebuild.yml` via
  `workflow_dispatch`. Unlike the others this is **not** idempotent against a
  *released* Central version (releases are immutable, so a duplicate deploy
  fails); if `java/pom.xml` was left at the previous version, fix the pom on
  `main` first, then dispatch. A bundle that is merely *uploaded* (not yet
  released in the Portal) can be dropped there and re-deployed.
