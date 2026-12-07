# OSTT Release Runbook

This file describes how to go from merged code changes to a finished OSTT release across GitHub Releases, Homebrew, the documentation site, and all AUR packages.

Assumptions:

- Run commands from the main repository at `../ostt` unless another path is shown.
- The documentation repository is checked out at sibling path `../ostt-web`.
- The AUR repositories are checked out at sibling paths `../aur-ostt`, `../aur-ostt-bin`, `../aur-ostt-cuda-bin`, and `../aur-ostt-vulkan-bin`.
- The Omarchy package repository is checked out at sibling path `../omarchy-pkgs`, with `origin` pointing at `omacom/omarchy-pkgs` and `fork` at `kristoferlund/omarchy-pkgs`.
- The Homebrew tap is updated by the GitHub release workflow.

## Release Targets

Every release must update or verify these targets:

- GitHub Release: `https://github.com/kristoferlund/ostt/releases/tag/v<VERSION>`
- Homebrew tap: `kristoferlund/homebrew-ostt`
- Documentation changelog: `../ostt-web/guide/changelog.md`
- Install manifest: `../ostt-web/public/latest.json`
- AUR source package: `../aur-ostt`
- AUR CPU binary package: `../aur-ostt-bin`
- AUR CUDA binary package: `../aur-ostt-cuda-bin`
- AUR Vulkan binary package: `../aur-ostt-vulkan-bin`
- Omarchy package recipes: `ostt-bin`, `ostt-cuda-bin` and `ostt-vulkan-bin` in `../omarchy-pkgs`

## 1. Prepare Main Release

Choose the next semantic version. For a patch release after `0.0.20`, use `0.0.21` and tag `v0.0.21`.

Update files in `../ostt`:

- `Cargo.toml`: set `[package].version` to `<VERSION>`
- `Cargo.lock`: update the `ostt` package version to `<VERSION>`
- `CHANGELOG.md`: move `[Unreleased]` entries into `## <VERSION> - <YYYY-MM-DD>`

Keep an empty `## [Unreleased]` section at the top of `CHANGELOG.md`.

## 2. Update Documentation Changelog

Update the public documentation changelog in the sibling website repository:

```bash
cd ../ostt-web
```

Edit:

- `guide/changelog.md`

Add the same release notes that were moved into `../ostt/CHANGELOG.md`.

If this is only a changelog edit, no new page is being added. Still do a targeted website diff review before committing:

```bash
git diff -- guide/changelog.md .vitepress/config.mts public/llms.txt public/robots.txt
```

Ask before running `pnpm docs:build`; full website builds require approval in that workspace.

Commit and push the docs changelog update:

```bash
git status --short --branch
git diff -- guide/changelog.md
git add guide/changelog.md
git commit -m "Update changelog for <VERSION>"
git push
```

## 3. Verify Main Release Locally

Run release verification in `../ostt`:

```bash
scripts/check.sh
cargo build --profile dist --locked
```

Do not continue if any command fails.

Pull requests build CUDA only when they touch the native build, so check that
the latest full Release run on main (scheduled twice a week, or started by
hand) built CUDA successfully:

```bash
gh run list --workflow Release --branch main --event schedule --limit 1
gh run list --workflow Release --branch main --event workflow_dispatch --limit 1
```

If neither passed since the last change that could affect CUDA, start one and
wait for it:

```bash
gh workflow run Release --ref main
```

## 4. Commit And Tag Main Release

Inspect before committing:

```bash
git status --short --branch
git diff -- CHANGELOG.md Cargo.toml Cargo.lock
git log --oneline -10
```

Commit and tag:

```bash
git add CHANGELOG.md Cargo.toml Cargo.lock
git commit -m "Release v<VERSION>"
git tag v<VERSION>
```

Push the release commit and tag:

```bash
git push origin main
git push origin v<VERSION>
```

The tag push starts `.github/workflows/release.yml` through cargo-dist.

## 5. Watch GitHub Release Workflow

Find and watch the release workflow:

```bash
gh run list --workflow Release --limit 5
gh run watch <RUN_ID> --exit-status
```

The workflow must complete successfully — `host` requires every build job to
succeed, so a single failed matrix leg (one CUDA major, say) blocks the release
entirely and no GitHub Release is created, even though the tag is already
pushed. That is deliberate: a release missing an artifact would fail the
manifest refresh in step 6. To recover, fix the cause and rerun just the failed
legs rather than re-tagging:

```bash
gh run rerun --failed <RUN_ID>
```

It is expected to:

- Build CPU binaries for Linux and macOS
- Build CUDA Linux binaries, once per CUDA major version (`cuda` for CUDA 12, `cuda13` for CUDA 13)
- Build Vulkan Linux binaries
- Build `.deb` and `.rpm` packages
- Upload release assets
- Create the GitHub Release
- Publish the Homebrew formula to `kristoferlund/homebrew-ostt`

Verify the release exists:

```bash
gh release view v<VERSION> --json url,name,tagName,isDraft,isPrerelease,publishedAt
```

Do not update the binary AUR packages until the GitHub release assets exist.

## 6. Refresh The Install Manifest

The one-line installer at `https://ostt.ai/install` resolves download URLs and
checksums from `https://ostt.ai/latest.json`. That file is a static artifact in
the website repository and does **not** update itself when a release is
published. If this step is skipped, the installer keeps installing the previous
version.

The installer fails with an explicit error if the manifest is unreachable; it
does not silently fall back to guessing filenames. It also compares the
manifest version against the newest GitHub release and warns loudly when they
disagree, so a skipped refresh shows up in user-visible output rather than
quietly serving an old release.

Run this only after step 5 has confirmed the release assets exist.

```bash
cd ../ostt-web
node scripts/gen-manifest.mjs
```

The generator reads the latest GitHub release and derives every URL and SHA-256
from the published assets, so it never requires a new release to run. It exits
non-zero if the release is missing a target the installer knows how to request —
that means the release itself is incomplete, so fix that before continuing.

Set `GITHUB_TOKEN` if you hit the unauthenticated API rate limit:

```bash
GITHUB_TOKEN="$(gh auth token)" node scripts/gen-manifest.mjs
```

To regenerate for a specific tag instead of the latest release, pass it:

```bash
node scripts/gen-manifest.mjs v<VERSION>
```

Confirm the manifest points at the new version:

```bash
git diff -- public/latest.json
grep '"version"' public/latest.json
```

Commit and push:

```bash
git add public/latest.json
git commit -m "Update install manifest for <VERSION>"
git push
```

**ostt.ai does not deploy itself.** Pushing to `ostt-web` publishes nothing; the
site is built on the Hetzner host from a checkout there. This is the step that
was missed in the v0.0.26 release, which left the installer serving the previous
version for a day. Deploy once, after both the docs changes (step 2) and this
manifest commit are on `main`:

```bash
ssh <hetzner-host>
cd <ostt-web checkout on the host>
git pull
pnpm install --frozen-lockfile
pnpm docs:build
```

Then verify the live file from your own machine:

```bash
curl -fsSL https://ostt.ai/latest.json | grep '"version"'
```

This must report `<VERSION>`. Do not continue until it does. A quick way to
confirm the docs deployed alongside it is to check that a string from this
release's changelog appears on `https://ostt.ai/guide/changelog`.

## 7. Collect AUR Checksums

Create a temporary checksum directory:

```bash
mkdir -p /tmp/opencode/aur-ostt-<VERSION>
cd /tmp/opencode/aur-ostt-<VERSION>
```

Download release sources and binary archives:

```bash
curl -L -o source-archive.tar.gz \
  "https://github.com/kristoferlund/ostt/archive/refs/tags/v<VERSION>.tar.gz"

curl -L -o ostt-x86_64-unknown-linux-gnu.tar.gz \
  "https://github.com/kristoferlund/ostt/releases/download/v<VERSION>/ostt-x86_64-unknown-linux-gnu.tar.gz"

curl -L -o ostt-aarch64-unknown-linux-gnu.tar.gz \
  "https://github.com/kristoferlund/ostt/releases/download/v<VERSION>/ostt-aarch64-unknown-linux-gnu.tar.gz"

curl -L -o ostt-<VERSION>-cuda.tar.gz \
  "https://github.com/kristoferlund/ostt/releases/download/v<VERSION>/ostt-<VERSION>-x86_64-unknown-linux-gnu-cuda.tar.gz"

curl -L -o ostt-<VERSION>-cuda13.tar.gz \
  "https://github.com/kristoferlund/ostt/releases/download/v<VERSION>/ostt-<VERSION>-x86_64-unknown-linux-gnu-cuda13.tar.gz"

curl -L -o ostt-<VERSION>-vulkan.tar.gz \
  "https://github.com/kristoferlund/ostt/releases/download/v<VERSION>/ostt-<VERSION>-x86_64-unknown-linux-gnu-vulkan.tar.gz"
```

The GPU archives carry the version in the filename; the CPU archives do not.
The local names above match the `::` names in the AUR PKGBUILDs, so the
`SRCDEST` cache in step 9 is reused instead of re-downloading.

Compute checksums:

```bash
sha256sum source-archive.tar.gz
sha256sum ostt-x86_64-unknown-linux-gnu.tar.gz
sha256sum ostt-aarch64-unknown-linux-gnu.tar.gz
sha256sum ostt-<VERSION>-cuda.tar.gz
sha256sum ostt-<VERSION>-cuda13.tar.gz
sha256sum ostt-<VERSION>-vulkan.tar.gz
```

## 8. Update AUR Packages

Update each sibling AUR repository.

The three binary packages also ship shell completion files (`ostt.bash`,
`_ostt`, `ostt.fish`) as separate sources. They are not generated at build
time, so regenerate them from the new release binary every release; otherwise
the packages ship completions from an older version. The files are identical in
all three packages:

Run this from `../ostt`:

```bash
tmp=/tmp/opencode/aur-ostt-<VERSION>
tar -xzf "$tmp/ostt-x86_64-unknown-linux-gnu.tar.gz" -C "$tmp"
bin="$tmp/ostt-x86_64-unknown-linux-gnu/ostt"
for repo in ../aur-ostt-bin ../aur-ostt-cuda-bin ../aur-ostt-vulkan-bin; do
  "$bin" completions bash > "$repo/ostt.bash"
  "$bin" completions zsh  > "$repo/_ostt"
  "$bin" completions fish > "$repo/ostt.fish"
done
```

For `../aur-ostt`:

- Set `pkgver=<VERSION>` in `PKGBUILD`
- Set `sha256sums` to the source archive checksum

For `../aur-ostt-bin`:

- Set `pkgver=<VERSION>` in `PKGBUILD`
- Set `sha256sums_x86_64` to the CPU x86_64 archive checksum
- Set `sha256sums_aarch64` to the CPU aarch64 archive checksum
- Update the `sha256sums` entries for the regenerated completion files

For `../aur-ostt-cuda-bin`:

- Set `pkgver=<VERSION>` in `PKGBUILD`
- Set the first `sha256sums` entry to the **cuda13** archive checksum
- Update the `sha256sums` entries for the regenerated completion files

Arch has no CUDA 12 in its official repositories, so Maxwell, Pascal, and Volta
users are not served by this package; point them at `ostt-vulkan-bin`.

For `../aur-ostt-vulkan-bin`:

- Set `pkgver=<VERSION>` in `PKGBUILD`
- Set the first `sha256sums` entry to the Vulkan archive checksum
- Update the `sha256sums` entries for the regenerated completion files

`updpkgsums` (from `pacman-contrib`) recomputes every checksum in a PKGBUILD,
including the completion files and `LICENSE`. With
`SRCDEST="/tmp/opencode/aur-ostt-<VERSION>"` it reuses the downloads from step
7. Compare its archive checksums with step 7 before committing.

Keep `options=('!debug')` in every AUR PKGBUILD, so `yay` does not also build
and install `-debug` packages (`../aur-ostt` uses `('!lto' '!debug')`).

Regenerate `.SRCINFO` in each AUR repository:

```bash
makepkg --printsrcinfo > .SRCINFO
```

## 9. Verify AUR Packages

Run source verification in each AUR repository, using the temporary source cache:

```bash
SRCDEST="/tmp/opencode/aur-ostt-<VERSION>" makepkg --verifysource
```

For `../aur-ostt-bin`, also verify the aarch64 archive explicitly on an x86_64 machine:

```bash
CARCH=aarch64 SRCDEST="/tmp/opencode/aur-ostt-<VERSION>" makepkg --verifysource
```

Inspect each AUR diff before committing:

```bash
git status --short --branch
git diff -- PKGBUILD .SRCINFO
```

## 10. Commit And Push AUR Packages

Commit in each AUR repository:

```bash
git add PKGBUILD .SRCINFO
git commit -m "Update to <VERSION>"
```

In the binary package repositories, also add the regenerated completions:

```bash
git add PKGBUILD .SRCINFO ostt.bash _ostt ostt.fish
```

Push `../aur-ostt` to AUR:

```bash
git push origin master
```

Push the three binary package repositories to AUR and their GitHub mirrors:

```bash
git push origin master
git push github master
```

Do this for:

- `../aur-ostt-bin`
- `../aur-ostt-cuda-bin`
- `../aur-ostt-vulkan-bin`

## 11. Update The Omarchy Package Recipes

Omarchy installs OSTT from its own package repository, `omacom/omarchy-pkgs`,
not from the AUR. Its recipes for `ostt-bin`, `ostt-cuda-bin` and
`ostt-vulkan-bin` live in `pkgbuilds/<package>/PKGBUILD`. They generate
completions at build time, so only the version and the archive checksums
change. Use the checksums from step 7.

While the recipes are still open pull requests (`ostt-bin` #1986,
`ostt-vulkan-bin` #4256, `ostt-cuda-bin` #4257, each on a branch
`add-<package>` in `fork`), update each branch:

```bash
cd ../omarchy-pkgs
git checkout add-ostt-bin
# set pkgver=<VERSION> and the sha256sums in pkgbuilds/ostt-bin/PKGBUILD
git add pkgbuilds/ostt-bin/PKGBUILD
git commit -m "ostt-bin: update to <VERSION>"
git push fork add-ostt-bin
```

Repeat for `ostt-cuda-bin` and `ostt-vulkan-bin`, then update the version in
each pull request's description if it names one. Build leftovers in
`pkgbuilds/ostt-*` make the repository's checks fail; remove them with
`git clean -fdXq pkgbuilds/ostt-*` first.

Once the recipes are merged, update them on a new branch from `origin/main`
and open one pull request for the three packages.

## 12. Confirm Final State

Confirm the main release:

```bash
cd ../ostt
git status --short --branch
gh release view v<VERSION> --json url,name,tagName,publishedAt
```

Confirm the website repo is clean:

```bash
cd ../ostt-web
git status --short --branch
```

Confirm the live install manifest serves the new version:

```bash
curl -fsSL https://ostt.ai/latest.json | grep '"version"'
```

Confirm every AUR repository is clean and pushed:

```bash
cd ../aur-ostt && git status --short --branch
cd ../aur-ostt-bin && git status --short --branch
cd ../aur-ostt-cuda-bin && git status --short --branch
cd ../aur-ostt-vulkan-bin && git status --short --branch
```

The AUR web UI and RPC metadata can lag behind Git pushes. If the package page still shows the old version immediately after pushing, verify the AUR Git remote first:

```bash
git fetch origin master
git rev-parse HEAD
git rev-parse origin/master
```

If `HEAD` and `origin/master` match the new release commit, wait for AUR metadata to refresh before making any extra commits.

Confirm the Omarchy package recipes name the new version:

```bash
cd ../omarchy-pkgs
for p in ostt-bin ostt-cuda-bin ostt-vulkan-bin; do
  git show "fork/add-$p:pkgbuilds/$p/PKGBUILD" | grep '^pkgver'
done
```

After the recipes are merged, check `origin/main` instead.
