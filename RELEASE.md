# Release

Releases are built and published from immutable tags. Committed Cargo versions
remain development versions; the release workflow derives the agent version
from the tag and materializes it only in each runner checkout. The workflow
never edits `main`, creates commits, pushes generated changes, or moves tags.

## Rules

- Do not prepare or commit an agent version bump. CI owns release versioning.
- Agent releases use SemVer tags such as `v0.5.0-alpha.13` or `v0.6.0`.
  Tags with prerelease suffixes produce GitHub prereleases.
- Tag the merged commit from a clean, up-to-date `main`. Tag smelt last.
  Each tag workflow validates its own checkout before publishing
  without waiting for `main` CI or nightly checks.
- Never move, force-push, delete, or reuse a release tag.
- If publishing fails after a version becomes externally visible, prepare a new
  version and create a new tag.

## Versioning and breaking changes

Until 1.0:

- A release with a breaking change bumps the minor version (`0.9.x` to
  `0.10.0`). Other releases bump the patch version.
- The Lua API, internal APIs and other interfaces break without compatibility
  code. Mark the commit as breaking (`type(scope)!: ...`) and say in the
  changelog what users must change.
- Saved sessions are the exception. A release resumes every session the
  previous minor release saved: `0.10` resumes sessions from `0.9`. Code that
  reads or upgrades the older format is compatibility debt (see `AGENTS.md`),
  removed in the next minor release (`0.11`). Users who skip a minor release
  lose those sessions.
- Schema and format versions only grow; never reuse an earlier number.

## Release notes

Keep the generated title and date. Replace `summary: TODO` with one line of
highlights for the index. Use these `##` headings in order, skipping empty
sections. A patch release may need only **Fixes**.

1. **Breaking changes** - What must users do differently? Put backup steps
   first. Name the old behavior or API and show its replacement.
2. **New** - What can users do now that they couldn't do before?
3. **Improvements** - What works better or faster?
4. **Fixes** - What went wrong, and what happens now?

In long sections, group bullets under `###` topics such as Workspaces, Lua API
or Rust SDK. Keep all migrations under **Breaking changes**, including those
for developers. Cover each change once.

- Lead with the effect on users. Write one change per bullet, usually in one
  sentence. Include the command, shortcut or setting needed to try it.
- Merge related commits, omit internal work and keep meaningful details.
  Check the full commit range against the current behavior before publishing.
- Link to guides for longer examples. Keep each bullet useful without links
  or images, since GitHub and `/changelog` use the same text without them.

## Agent binary

1. Choose the next normal SemVer version. Do not edit Cargo manifests or
   lockfiles for the agent release.
2. Write the changelog. Run

   ```bash
   scripts/changelog.py draft <X.Y.Z>
   ```

   It drafts `docs/docs/changelog/<X.Y.Z>.md` from commits since the last stable
   tag. `!` or a `BREAKING CHANGE:` footer takes priority over the commit type.
   Otherwise `feat`, `perf` and `fix` seed New, Improvements and Fixes.
   [Curate the notes](#release-notes), moving entries as needed, then run
   `scripts/changelog.py sync` to refresh the index, sidebar and offline
   `/changelog` notes. Merge the changes to `main`. The
   release workflow publishes the page as the GitHub release notes, stripping
   media and relative links, and fails when it is missing or still has the draft
   summary. Pre-release tags need no page.

   In the same change, refresh the models.dev snapshot that the binary uses
   until the live catalog loads:

   ```bash
   cargo xtask update-model-catalog
   ```

3. After merging, publish any changed [library crates](#library-crates) to
   crates.io, dependencies first. Wait for each publish workflow to succeed
   before pushing the next tag, including the smelt release tag.
4. Create and push the immutable smelt tag:

   ```bash
   git switch main
   git pull --ff-only
   test -z "$(git status --porcelain)"
   git tag v<X.Y.Z>
   git push origin v<X.Y.Z>
   ```

The release workflow verifies
the immutable source commit, and runs `cargo xtask prepare-release <version>` in
each ephemeral build checkout. That command updates non-independent package
versions, internal path dependency requirements and the workspace lockfile
without committing or pushing them. CI then checks the materialized package versions,
builds all artifacts from the tagged source, smoke-tests the native Linux binary
identity, and publishes SHA-256 checksums.

### Linux x86-64 startup optimization

Only the x86-64 Linux release uses profile-guided optimization. To reproduce
it on a native Ubuntu host with `python3-pexpect` and `musl-tools`:

```bash
rustup target add x86_64-unknown-linux-musl
rustup component add llvm-tools-preview
bash scripts/build-pgo.sh
```

The first build records a headless file read against a loopback model and an
interactive launch in a temporary home. The second uses those execution counts
and first-use order to optimize code and group startup functions. Profiles are
regenerated for each build. Ordinary `dist` builds skip training.

### Agent artifact verification

After the workflow completes:

1. Confirm the GitHub release tag and `BUILD_INFO` commit equal the intended
   source commit.
2. Verify the checksum file:

   ```bash
   sha256sum --check SHA256SUMS
   ```

3. Extract the archive for the local platform and verify the binary:

   ```bash
   ./smelt --version
   ```

The reported version must equal the immutable release tag.

## Builds of `main`

Every commit of `main` that passes CI is built like a release, without a tag. `publish-main.yml` adds the
archives to the prerelease `unstable`, for `smelt upgrade --channel unstable`, and removes all but the last
three builds. It always builds the newest commit that passed, so it can skip some while another one builds.
There is nothing to do by hand.

Builds are ordered by the number of commits up to them (`git rev-list --count`), which each published binary embeds and
`SHA256SUMS` lists. Source builds do not embed it, since they may come from any branch. Never rewrite `main`:
installed builds would not see newer ones until it is as long as before.

The action `.github/actions/publish-main` does the same for smelt-mux, which updates with `smelt-upgrade` too.

## Library crates

The independently versioned crates are declared in
`[workspace.metadata.smelt.release]` in the root `Cargo.toml`. This is the
canonical allowlist used by CI and the publication workflows.

1. Update the selected crate version, its workspace dependency requirement in
   the root `Cargo.toml`, and `Cargo.lock` in a normal pull request.
2. Merge the version bump, then tag and push the versioned commit. The workflow
   runs formatting, Clippy, tests and a publish dry run before publishing:

   ```bash
   git switch main
   git pull --ff-only
   test -z "$(git status --porcelain)"
   git tag <crate>-v<X.Y.Z>
   git push origin <crate>-v<X.Y.Z>
   ```

When publishing multiple crates, publish dependencies before dependents.
Currently that means `smelt-style` before `smelt-ansi`, and both `smelt-style`
and `smelt-ansi` before `smelt-term`. Wait for each publish run to finish
before pushing the next tag.
