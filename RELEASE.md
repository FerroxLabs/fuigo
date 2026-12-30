# Releasing Fuigo

Fuigo ships to npm as seven packages: the meta package `fuigo`
and six platform binary packages under `@fuigo` (for example,
`@fuigo/darwin-arm64`) listed as its exact-version `optionalDependencies`.
Local platform directories retain names such as `fuigo-darwin-arm64`; their
package manifests define the scoped published names. npm
downloads only the one matching the host's `os`/`cpu`, so a user pulls one
~42 MB package, not six.

---

## The version has exactly one source

`crates/codegen/fuigo-version/Cargo.toml` is the one place the number is
written. Three things derive from it, and all three are checked:

| derivation | mechanism | what catches drift |
|---|---|---|
| `fuigo_version::VERSION` | that crate's own `CARGO_PKG_VERSION` | — |
| the binary's `<version> (<source tree id>)` stamp | `fuigo-pager-bin/build.rs` reads the manifest above | `the_stamped_version_is_the_one_source_of_truth` |
| the seven npm packages | `sync-version.js` | `npm run check-version`, `prepublishOnly` |

**This section used to claim the same thing while it was false.** `build.rs`
stamped `fuigo-pager-bin`'s *own* `CARGO_PKG_VERSION`, so the version lived in
two manifests that had to be bumped together and nothing noticed when only one
was. v1.0.2 was tagged and pushed with the binary reporting `1.0.1`; the CI
smoke test caught it after the tag, which is the last place it could still be
caught for free. `build.rs` now reads the manifest directly and panics if it
cannot — there is no fallback, because a wrong version is not a degraded build,
it is a build that lies about which one it is.

To cut a version, edit `fuigo-version/Cargo.toml` and run `sync-version`:

```sh
cd crates/codegen/fuigo-pager/npm/fuigo
npm run sync-version      # stamp meta + 6 pins + 6 platform packages
npm run check-version     # verify only; non-zero exit on drift
```

Do not hand-edit any npm `version` or `optionalDependencies` pin. They drifted
once — the meta package said `0.1.220-alpha.4`, copied from an unrelated
internal crate, while the binary said `1.0.1`. npm publishes the meta package's
number, so users would have installed an alpha-looking version of a release
build.

Three guards now make that unpublishable:

| guard | when it fires |
|---|---|
| `sync-version.js` refuses a non-`x.y.z` version | any run without `--allow-prerelease` |
| `assemble-platform-packages.js` runs `--check` first | every assemble |
| `prepublishOnly` runs `--check` | every `npm publish` |

---

## Check bundled models

Run `curl -fsS https://models.dev/api.json | python3 scripts/release/model_diff.py` from the repository root.
Review changes to the input snapshot and the catalog's output, image and reasoning support.
Use the provider's input limit when available and total context otherwise. Check gateway-only
listings and routed Flux limits separately.

## Building the six binaries

The assemble step reads one binary per target. Point it at them with env vars —
this is the only supported way to supply cross-built artifacts, because the
default paths assume an internal cross toolchain that is not public.

| env var | target triple |
|---|---|
| `FUIGO_DARWIN_ARM64` | `aarch64-apple-darwin` |
| `FUIGO_DARWIN_X64` | `x86_64-apple-darwin` |
| `FUIGO_LINUX_ARM64` | `aarch64-unknown-linux-gnu` |
| `FUIGO_LINUX_X64` | `x86_64-unknown-linux-gnu` |
| `FUIGO_WIN32_ARM64` | `aarch64-pc-windows-msvc` |
| `FUIGO_WIN32_X64` | `x86_64-pc-windows-msvc` |

`.cargo/config.toml` pins jemalloc’s `LG_VADDR` to 57 for both GNU/Linux targets.
Otherwise, jemalloc can detect 48 or 57 bits on x86_64 depending on the runner’s
CPU, producing different binaries from the same source.

Native build for the host:

```sh
CARGO_TARGET_DIR=/tmp/fuigo-bin cargo build --release -p fuigo-pager-bin
# -> /tmp/fuigo-bin/release/fuigo-pager   (166 MB, ~42 MB brotli)
```

**Do not assemble with a partial set.** Every one of the six env vars must point
at a binary built for *that* triple. The script cannot tell a Mach-O arm64
binary from a Windows PE — it just compresses bytes — so a placeholder there
publishes a package that installs cleanly and then fails to execute, on a
platform you probably cannot test from.

`.github/workflows/release.yml` produces all six and is the supported path.
Building them by hand is for debugging, not for shipping.

**Every binary you hand to anyone must be built with `FUIGO_VERSION` set.** A build without it trusts every folder and runs
a project's own commands without asking, yet `--version` looks like a release (1.0.11 and 1.0.12 shipped that way). The
workflow runs `scripts/release/trust-probe.py <binary>` on every binary right after the smoke test and again after signing,
and a failure stops the release; an unstamped build also prints `dev build: trusts every folder` as a second line of
`--version`.

Runner availability was probed 2026-09-01 and is worth knowing before editing
that matrix: `ubuntu-24.04`, `ubuntu-24.04-arm`, `windows-latest`,
`windows-11-arm` and `macos-15` all schedule. **`macos-13` does not** — the job
queues indefinitely rather than failing, which is the worst way to find out at
the end of a two-hour build. `darwin-x64` therefore cross-compiles on
`macos-15`; aws-lc-sys builds its C for x86_64 there in under a minute, and
Rosetta 2 on the image means the smoke test still executes the binary.

---

## Assembling and publishing

### Publish a checked trial

After preflight, run **Actions → release → Run workflow** on the candidate
with `dry_run=true`, `mac_sign=true` and `from_trial_run` empty. Wait for a
green first attempt. Check the commit, all six platform checks, signing,
package archives and GitHub Release layout. Record the numeric run ID from
`/actions/runs/<id>`. The unsigned binaries and their per-platform
`trial-sha256-*` manifests last 14 days. Debug symbols stay on the trial.

1. **Pushing the matching `v<version>` tag on the trial commit starts a
   full-build publish. Cancel that run immediately and confirm Actions shows
   it cancelled before either npm publish step started and before you promote.**
2. Check that the release version is absent from `fuigo` and all six
   `@fuigo/*` packages on npm. Promotion stops if any of the seven already exists.
3. Set `VERSION` without the leading `v` and `TRIAL_ID` to the checked run ID.
   From the repository root, run

   ```sh
   gh workflow run release.yml --ref "v$VERSION" -f dry_run=false -f mac_sign=true -f from_trial_run="${TRIAL_ID:?}"
   ```

Only the `reuse` job uses the workflow token with `actions: read`. A rerun,
wrong commit, missing trial manifest, expired artifact or digest mismatch stops
reuse. Start a new trial if the trial was rerun, the commit changed or files
expired. The publishing run rechecks the verified digests before signing and
before packaging the Linux binaries. It signs and notarizes the verified inputs
again, so signatures can change, and compares the signed digests before assembly.
The npm provenance attestation names the promotion run. The trial run identified
by that run's `from_trial_run` input built the binaries. Security checks and
registry verification run as usual. Leaving `from_trial_run` empty builds from
source. Dry runs always build.

**If promotion published only some packages**, check `npm stage list` and
the registry for all seven versions. Confirm any staged or published packages
belong to this release, resolve staging, and wait for accepted versions to become
visible. Then dispatch a full build on the same tag. It skips versions already
published and ships newly built binaries for the remaining platforms.

```sh
gh workflow run release.yml --ref "v$VERSION" -f dry_run=false -f mac_sign=true -f from_trial_run=
```

### Local assembly

```sh
cd crates/codegen/fuigo-pager/npm/fuigo

FUIGO_DARWIN_ARM64=… FUIGO_DARWIN_X64=… \
FUIGO_LINUX_ARM64=…  FUIGO_LINUX_X64=…  \
FUIGO_WIN32_ARM64=…  FUIGO_WIN32_X64=…  \
UV_THREADPOOL_SIZE=6 npm run assemble
```

`UV_THREADPOOL_SIZE=6` matters: brotli runs on the libuv thread pool, whose
default size is 4, so without it two of the six compressions serialise.

Then publish the six platform packages **first**, the meta package **last** —
the meta package's `optionalDependencies` pin exact versions, so publishing it
first leaves a window where `npm i` resolves nothing installable:

```sh
cd ../fuigo-darwin-arm64 && npm publish --access public
# … the other five platform directories, published as @fuigo/<platform> …
cd ../fuigo             && npm publish --access public
```

Assembly also copies the repository LICENSE, NOTICE and comprehensive
THIRD-PARTY-NOTICES, tool attribution and vendored notices into all seven
packages. `node scripts/package-notices.js --check` verifies exact source
bytes before meta publication. Keep these files in each manifest's `files`
list; the release archives must contain them alongside their actual binaries.

The workflow publishes with the configured npm token and requests provenance attestations
(`npm publish --access public --provenance` on every publish). `FerroxLabs/fuigo` is public, so
npm accepts provenance from it. Three things work together: each of the seven `package.json`
files carries a `repository` field naming `git+https://github.com/FerroxLabs/fuigo.git` (with
its own `directory`; `sync-version.js` stamps it and `--check` fails on drift, and
`verify-package-archives.js` and `verify-published-platform.js` require it in the packed and
the published manifest, and, under Actions, equal to `GITHUB_REPOSITORY`, because npm refuses a
provenance publish whose `repository.url` does not match the repository that built it),
`id-token: write` on the `publish` and `publish-meta` jobs only (and `sign`, which never publishes to
npm), and `--provenance` on both publish commands.
Nothing proves the attestation itself until a real tagged run publishes, and no step verifies
it afterwards: the `github-release` job trusts the registry tarballs after the `dist.integrity`
match and the signature identity check, not after an attestation check.

The post-publish verifier downloads through the same pinned public npm as
`scripts/release/registry-release-inputs.sh` (empty environment, no npmrc, both registries
pinned; `scripts/pinned-npm.js`). Each verify job uploads its digests (tarball sha512 and raw
executable sha256), and the `github-release` job compares all six with the release assets it
laid out (`scripts/release/verify-release-digests.js`) before creating the release.

Nothing else in the release path depends on the repository's visibility: the
publish job downloads the build artifacts of its own run (no token), publishes
with `--access public` (the scoped `@fuigo/*` packages need it on every first
publish, whatever the repository is) and uses no submodules. Users install from
the public npm registry without credentials.

---

## GitHub Release

From 1.0.21 on, a tag push also publishes a GitHub Release `v<version>`
(decision D20). Users who installed through the gh-release path
(`installer = "gh-release"` in `~/.fuigo/config.toml`) update with two `gh`
commands from `crates/codegen/fuigo-update`:

```sh
gh release list --repo FerroxLabs/fuigo --limit 1 --exclude-drafts --exclude-pre-releases \
  --json tagName --jq '.[0].tagName'                       # newest by creation date
gh release download v<version> --repo FerroxLabs/fuigo \
  --pattern fuigo-<version>-<os>-<arch> --output … --clobber
```

`<os>-<arch>` is one of `macos-aarch64`, `macos-x86_64`, `linux-aarch64`,
`linux-x86_64`, `windows-aarch64`, `windows-x86_64`. No release before 1.0.21
carried an asset under that name (v1.0.7 to v1.0.11 shipped only the npm
tarballs), so that path had stopped updating at 1.0.11.

The `github-release` job in `release.yml` runs after `verify-published` and `verify-meta`,
only on a tag ref, and is the only job with `contents: write`. It uses the
runner's `gh` CLI, no third-party action. `scripts/release/github-release-assets.sh`
lays out 15 assets:

| asset | source |
|---|---|
| `fuigo-<version>-<os>-<arch>` (6) | the executable decompressed from the matching npm tarball that the registry serves (never this run's own build; a build that differs is only reported as drift). `registry-release-inputs.sh` checks the macOS and Windows ones for the release signing identity with `check-signed-binary.py` |
| `fuigo-<version>.tgz`, `fuigo-<platform>-<version>.tgz` (7) | the npm tarballs, exactly what npm received |
| `release-manifest.json` | `verify-package-archives.js`: name, version, integrity, shasum, size per tarball |
| `SHA256SUMS` | sha256 of the other 14 assets, the v1.0.11 format |

Release notes come from `docs/release-notes-<version>.md`; without that file the
body is a short install line. A version with a `-` suffix is marked prerelease,
so stable installers skip it. The publish job runs the same layout script on
every run, dry runs included, so a broken layout fails before anything ships.

**Re-running** is supported. An existing release for the tag, draft or not, is
completed rather than duplicated: missing assets are uploaded, assets already
present with the same sha256 (GitHub's asset `digest`) are left alone, a draft is
published, and existing notes are never overwritten. An asset whose content
differs fails the job; to replace it on purpose, run the workflow by hand on the
tag with `dry_run` off and `replace_release_assets` on. After publishing, the job
reads the release back, runs the installer's `gh release list` query and fails if
it does not return this tag while this tag is the newest stable release, then
downloads `fuigo-<version>-linux-x86_64` with the installer's command and checks
it against SHA256SUMS.

### Distribution after verified publication

After `github-release` verifies the published assets, four independent jobs can
sync the destinations below. A missing environment secret disables its job.
The run summary reports disabled, unchanged, updated or failed for each
destination. Failures leave the release published. Use **Re-run jobs** on the
original verified tag for a missed destination, including after enabling its
secret. Jobs configured to tolerate errors can appear in a successful run. If a run
replaced release assets (`replace_release_assets`), every job stops at "same version has
different bytes": remove or fix that version's recipe in the tap and bucket by hand
before re-running the jobs.

| Environment | Environment secret | Destination |
|---|---|---|
| `gtm-homebrew` | `HOMEBREW_TAP_SSH_KEY` | `FerroxLabs/homebrew-fuigo`, `main` |
| `gtm-scoop` | `SCOOP_BUCKET_SSH_KEY` | `FerroxLabs/scoop-fuigo`, `main` |
| `gtm-aur` | `AUR_SSH_KEY` | AUR `fuigo-bin`, `master` |
| `gtm-review` | `REVIEW_ACTION_SSH_KEY` | `FerroxLabs/fuigo-review-action`, `main` and the exact release tag |

Restrict source `v*` tag creation to release maintainers and protect tags from
updates and deletion. In each source environment allow only matching tags and
keep the credential at environment scope. Set up the three GitHub repositories
as standalone private repos until publish day. Initialize the tap and bucket
with a short README linking the source, `LICENSE` and `NOTICE` at the package's
source tag. Leave the review mirror empty with `main` as its default branch.
Protect its `v*` tags from changes and deletion while allowing creation. Never add
a tag other than `vX.Y.Z` to the mirror (a tag such as `v1` stops every later sync);
a release that syncs out of order gets no mirror tag. Use a
distinct writable Ed25519 deploy key per GitHub repo. Verify the GitHub host pin
against [GitHub's published SSH fingerprints](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/githubs-ssh-key-fingerprints)
before enabling writes. Removing a secret disables the next run. Revoke a
compromised key at its destination as well.

Leave AUR disabled while registration is closed. No public text names an AUR
package: add the README and user guide entry only after `fuigo-bin` exists under our own account.
Before enabling it, register
the maintainer and create the `fuigo-bin` package repository. Review the recipe,
add a dedicated Ed25519 key at AUR, and add AUR's independently verified
Ed25519 host key to `scripts/release/gtm_known_hosts`. Set the `gtm-aur`
environment variable `GTM_ARCH_IMAGE` to the reviewed Arch base-devel image at
`docker.io/library/archlinux@sha256:<digest>` for `makepkg --printsrcinfo`.

#### Open the WinGet PR

For each stable release, download and extract the `winget-manifests` artifact
from the verified workflow run. Use the existing FerroxLabs login and its
public fork of [microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs).
Check upstream and the open PRs for the exact version first. Skip the artifact
if upstream has a newer version. Reuse an identical merged submission or open
PR. If a previous attempt left only an identical branch, open the PR from it.
Investigate competing content, an unrelated branch or a closed unmerged
submission before proceeding.

Start `fuigo-<version>` from upstream `master`. Commit only the three supplied
YAML files under `manifests/f/FerroxLabs/Fuigo/<version>/`. Run
`winget validate --manifest <directory>` and test a local manifest install on
both Windows architectures. Open the PR against upstream `master` with the
[contribution template](https://github.com/microsoft/winget-pkgs/blob/master/.github/PULL_REQUEST_TEMPLATE.md)
and mark only the checks actually performed. Record the PR URL and accept
Microsoft's contributor agreement as FerroxLabs on publish day if prompted.
Verify the indexed installation after Microsoft merges the PR.

#### Publish the review Action on Marketplace

On publish day make the mirror public. As a 2FA-enabled FerroxLabs owner, open
the mirror's root `action.yml`, choose **Draft a release**, and select
**Publish this Action to the GitHub Marketplace**. Accept the Marketplace
Developer Agreement as FerroxLabs if prompted. Confirm the name **Fuigo review**
is accepted and the listing passes validation. Select **Code review** as its
primary category, use the existing exact mirror tag, title the release
`Fuigo review v<V>`, add release notes and link the two-job instructions.
Publish a stable release and verify the listing and both usage examples.
Repeat the release form for later versions that should appear on the listing.

**Recovering with six platform packages and no meta package.** The meta package `fuigo`
publishes in its own job, `publish-meta`, only after `verify-published` has installed and run
all six platform packages from the registry. So a failure in `verify-published` or
`publish-meta` leaves the six `@fuigo/*` packages on npm and `fuigo@<V>` unpublished. Users
cannot install that version yet, but nothing irreversible points at it. Do not publish the
meta package by hand: npm accepts it only through trusted publishing from this workflow, and
the job publishes the exact tarball it verified.

`publish-meta` is bound to the `npm-publish` environment like `publish`, so it asks for a
**second approval** once `verify-published` passes, which can be hours after the first. The
version is not installable until that approval is given: stay with the run, or come back
to approve it. To resume:

1. Find out why the job failed. A registry that was slow to show a package is fixed by
   waiting. A platform package that fails `verify-published` (wrong stamp, does not run,
   wrong architecture) is a broken release: never pin it. Fix the cause and release a new
   version instead.
2. If the failure was transient, use "Re-run failed jobs" on the publishing run. It re-runs
   the failed job and the ones after it (`verify-published` if that failed, then
   `publish-meta`, `verify-meta` and `github-release`); a job that passed keeps its result.
3. If that run can no longer be re-run (its artifacts have expired, or it was a promotion run
   that stopped partway), dispatch a full build on the tag (`dry_run=false`, no
   `from_trial_run`). The publish job finds the six packages, checks each with
   `verify-published-platform.js --no-exec`, and skips them. Then `verify-published` runs them
   natively, and `publish-meta` publishes the meta package from this run's tarball.
4. If `fuigo@<V>` turns out to exist already, `publish-meta` accepts it only when its six
   `optionalDependencies` pin exactly `<V>` and the registry serves it byte for byte as the
   tarball this run packed (its `dist.integrity`). Otherwise the job fails, and the version
   must be replaced by a new release.

**Recovering after npm published all seven packages.** If only `verify-published`,
`verify-meta` or `github-release` failed, use "Re-run failed jobs" on the publishing run, including
a promotion run. This starts from the failed job and uses the tag's copy of the
workflow and scripts. For a script bug, finish by hand from a checkout of the
fixed scripts whose `crates/codegen/fuigo-pager/npm/fuigo/package.json` version equals
the release version (the verifier reads its version from that file). Needs node 22,
npm, `gh` (write access), `jq`, and Linux or macOS for the shell scripts:

```sh
V=1.0.21; W=$(mktemp -d)
# 1. Run the verifier for every platform on a machine of that platform (the two win32
#    ones need Windows; the others can run anywhere that platform is available):
node crates/codegen/fuigo-pager/npm/fuigo/scripts/verify-published-platform.js <platform> \
  --digest-out "$W/verified/verified-<platform>.json"      # all six JSON files into one dir
# 2. Lay the assets out from the registry bytes and compare them with what was executed:
scripts/release/registry-release-inputs.sh "$V" "$W/bin" "$W/npm"
scripts/release/github-release-assets.sh "$V" "$W/bin" "$W/npm" "$W/gh-release"
node scripts/release/verify-release-digests.js "$V" "$W/verified" "$W/gh-release"
# 3. Create the release, exactly as the workflow does (add --prerelease for a "-" version).
#    The notes file is optional: without docs/release-notes-$V.md the notes are the short install line the workflow writes.
NOTES=(--notes "## Fuigo $V

Install or update: \`npm install -g fuigo@$V\`

SHA256SUMS lists the sha256 of every asset.")
[ -s "docs/release-notes-$V.md" ] && NOTES=(--notes-file "docs/release-notes-$V.md")
gh release create "v$V" --repo FerroxLabs/fuigo --verify-tag --title "Fuigo $V" \
  "${NOTES[@]}" "$W"/gh-release/*
```

If a release or draft for the tag already exists, `gh release upload` the missing assets
and `gh release edit "v$V" --draft=false` instead of `create`. Do not skip step 1 or 2:
they are what proves the release carries the bytes that executed.

The client and the script agree on asset names through
`gh_release_asset_names_match_release_layout_script` in
`crates/codegen/fuigo-update/src/auto_update_tests.rs`; change both together.
The gh-release installer checks the downloaded asset against `SHA256SUMS` before it
installs it (`verify_gh_asset` in `crates/codegen/fuigo-update/src/auto_update.rs`).
`SHA256SUMS` comes from the same release as the binary, so it proves the download is intact,
not who published it; the signature checks in the sign job and above cover origin.

---

## Code signing

**npx needs none.** npm never sets `com.apple.quarantine` or Windows'
Mark-of-the-Web, so neither Gatekeeper nor SmartScreen assesses the file. The
release binaries are signed anyway (below).

Two places that *do* need real signing:

- **Bundled inside a `.app`** (e.g. Murage's Electron build): the binary must
  carry the same Developer ID as the app and be inside the notarised bundle, or
  `codesign --verify` fails on the app and notarization is rejected.
- **GitHub Releases direct download**: browser-downloaded files are quarantined,
  so macOS needs Developer ID + notarization and Windows wants Authenticode.
  The release workflow's `sign` job signs the macOS binaries with a Developer ID
  and notarizes them, and Authenticode-signs the Windows binaries (Azure Artifact
  Signing); tag pushes always sign macOS. The raw binaries on the GitHub Release
  are those signed bytes. The gh-release installer fetches them with `gh`, not a browser.

If you strip to save size, note the trade: 166 MB → 141 MB raw, 42 MB → 43 MB
brotli, so roughly 10% compressed for the loss of symbols in crash reports.
Xcode's `strip` re-signs automatically; `llvm-strip` and GNU binutils do not,
and an invalidated signature on arm64 is `Killed: 9` with no diagnostic.

## Internal installer base (per-binary digest)

The built-in internal CLI base URLs (`CLI_BASE_URL_PRIMARY` and `CLI_BASE_URL_FALLBACK` in
`crates/codegen/fuigo-update/src/version.rs`) are empty in the public tree, so the internal updater downloads nothing
and this section changes no behaviour today. Once a base is set, the updater requires `<binary>.sha256` (for example
`fuigo-1.2.3-linux-x86_64.sha256`, a bare 64-digit hex digest or `<digest>  <binary>`) next to every binary it
downloads from a non-loopback base, and refuses the update, before running the file, when that digest is missing or
malformed. The error names the file. Publish the digest in the same step as the binary so a base never serves one
without the other. The digest is read from the same base as the binary, so it catches a corrupt or half-published
upload, not a compromised base: signing or pinning the digest is a separate step and is not done yet.

---

## Preflight: run it before any dry run

**Run preflight before any dry run.** A dry run is hours of build matrix; in 1.0.45 one shellcheck info in
`scripts/release/test-release-scripts.sh` failed the run at "assemble and publish" -> "Check versions", after
everything else had built. The preflight runs the cheap checks of that job (and of the build jobs' script tests)
in about 20 minutes:

- GitHub: Actions -> preflight -> Run workflow, or push the candidate to a `release/*` branch
  (`.github/workflows/preflight.yml`). It publishes and signs nothing.
- Locally, no GitHub needed: `scripts/release/preflight-local.sh [--compile-check] [--require-shellcheck]`.
  The same script runs in the workflow, and `pr-ci-replay.sh` (the pre-squash replay) calls it.

It covers the npm layout and provenance tests, `test-release-scripts.sh`, the version check, the same-version
reinstall test, the signed-binary and Linux-floor checker tests, shellcheck, that every action in `release.yml`
is pinned to a commit SHA, and the **leak guard**. The workflow adds a linux-x64 `cargo check --profile
release-dist -p fuigo-pager-bin` (type-check only; a full LTO link does not fit 20 minutes).

**Leak guard** (`scripts/release/check-token-leaks.py`, also run by `public-squash.sh` on the release tree):
fails on an unsplit vendor-shaped token in tracked source (`sk_live_`, `rk_live_`, `shpat_`, `ghp_`, `gho_`,
`github_pat_`, `xoxb-`, `AKIA`, `AIza`, `glpat-`, `npm_`, `sk-ant-`, ...). Fake fixtures must be split, for
example `concat!("sk_", "live_...")`, so push protection never sees a token. Lines that predate the guard are
listed by hash in `scripts/release/token-leak-baseline.txt`; editing one puts it back under the guard.
Token-shaped fuzz inputs are stored ROT13 (`*.rot13`) and decoded at run time. On the publish GO, push the squash
with `scripts/release/check-push-protection.sh <squash> <remote-url> refs/heads/main`: it reruns the leak guard,
pushes, and on a push-protection rejection lists each flagged type and path:line. Never bypass or allowlist: fix the
tree and rebuild the squash.

---

## Benchmark gate

Protects the edge: a release fails when it solves more than 2 fewer tasks than the previous one; a rise in cost per
solved task is reported as a warning (see Verdict below). The gate
runs a fixed 12-task subset of the 2026-10-13 hardbench suite (`scripts/bench/subset12.txt`, with the reasoning for the
choice in its header) on the Docker host, N=2 repeats per arm, same model (`claude-sonnet-5-5`, effort medium), same
provider key and same limits for both arms; the arms differ only by the fuigo binary.

```sh
# On hetzner-dsm, once: stage the hardbench subset (tasks/, deps/, harness-1028/) under $HB_ROOT and build the deps
HB_ROOT=/root/hardbench scripts/bench/stage-deps.sh <any gate image>
# Per release (about 3 h, about 10 USD; provider key from the environment only, never argv):
FUIGO_API_KEY=... HB_ROOT=/root/hardbench scripts/bench/run-gate.sh <candidate> <baseline>
#   <candidate>/<baseline>: npm:<version> or the path of a linux-x64 fuigo-native binary
```

Verdict (`verdict.md` / `verdict.json` in the run dir; exit 0 PASS, 1 FAIL, 2 INCOMPLETE): FAIL when candidate solved
tasks drop by more than 2 against the baseline. A rise in cost per solved task is reported as a warning, not a
failure: the same binary measured a 21% spread between runs, so a cost rule would fail at random. A task counts
as solved when both repeats pass. Blocked or unrun attempts make the gate INCOMPLETE, never a pass. Rerunning until
green is not allowed: record every run; a FAIL is investigated, not retried. The same-binary variance run (baseline =
candidate) is the noise floor and is recorded in the lane notes.

---

## Pre-release checklist

- [ ] Before adding any distribution credential, restrict `v*` tag creation to release
      maintainers, protect tags from updates and deletion, and limit each `gtm-*`
      environment to matching tags (a key added earlier is readable by anyone who can push a tag).
- [ ] Before enabling distribution credentials, rehearse with a published stable
      fixture and disposable environments. Run `brew audit`, install and
      `brew test` on macOS and Linux, install Scoop on x64 and ARM64, and
      validate and locally install the WinGet manifests on both Windows
      architectures. In a clean Arch chroot, verify source hashes, compare
      `makepkg --printsrcinfo`, build the package, run `namcap` and verify
      runtime dependencies. Check the command, version, installed hash,
      upgrade and uninstall for each channel. Repeat on the first live outputs.
- [ ] A dry dispatch leaves destinations untouched. On the first stable release,
      confirm all 15 assets, the four destination summaries, the WinGet artifact
      and PR, and the versions and hashes of each enabled destination.

- [ ] `RUST_MIN_STACK=16777216 cargo test --workspace` passes
- [ ] **benchmark gate** PASS (`scripts/bench/run-gate.sh <candidate> <previous release>`, see "Benchmark gate"
      below); attach `verdict.md` to the release PR
- [ ] `python3 tools/acp-probe.py --key …` against the **release** binary, not
      just the debug one
- [ ] fuzz the parsers: `scripts/fuzz/run-all.sh 60` on the build box (needs nightly + cargo-fuzz; see the script header);
      no crash artifacts, and every input in `fuzz/regressions/` still replays clean. The sanitizer target follows the
      safety contract (header of `fuzz/fuzz_targets/sanitizer.rs`): BLOCKING = a panic; a secret still visible (known
      shape, URL userinfo, a credential the independent `url`-crate oracle or the assignment oracle finds); super-linear
      time (the 10 s `-timeout`, output over `4 * input + 256`); a regression against the frozen 1.0.45 redactor (gated
      by `cargo test -p fuigo-secrets` and one `SANITIZER_DIFFERENTIAL_INPUTS=100000` run, not the fuzz target). NOT
      blocking = idempotence (`redact(redact(x)) != redact(x)`): each case prints `IDEMPOTENCE_WARN <hex16> <function>`
      and the summary reports the count per target; record it in the release notes. It fails safe: the callers that
      re-scrub treat a second pass that still changes the text as "still secret" (fuigo-telemetry `sentry.rs` replaces
      the group or breadcrumbs with the marker, fuigo-memory `safety.rs` refuses a text that gains a marker)
- [ ] `fuigo --version` prints the intended version with no channel suffix
      (a `[alpha]` suffix means `derive_channel` found a stable pointer ahead of
      you — check the update channel pointers)
- [ ] `npm run check-version` clean
- [ ] all six binaries built for their own triple
- [ ] `npm pack --dry-run` in the meta package shows `bin/` and nothing unexpected
- [ ] tag the commit; `fuigo --version` embeds the short hash
- [ ] `docs/release-notes-<version>.md` committed before tagging (the GitHub
      Release body)
- [ ] after the run: the `github-release` job is green and
      `gh release view v<version> --repo FerroxLabs/fuigo` lists 15 assets
