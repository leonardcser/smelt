//! Embed build identity into the smelt binary.
//!
//! Emits `cargo:rustc-env=KEY=VAL` lines so the binary can report:
//!   - SMELT_BUILD_SHA       short git commit, or "unknown"
//!   - SMELT_BUILD_ORDER     commits up to this one, to compare published builds,
//!     or "unknown" for a source build, whose commits need not be on `main`
//!   - SMELT_BUILD_DATE      committer ISO date, or "unknown"
//!   - SMELT_TARGET          target triple (e.g. aarch64-apple-darwin)
//!   - SMELT_BUILD_TAG       most recent reachable app version tag, or "unknown"
//!   - SMELT_BUILD_COMMITS   commits since that tag, or "0"
//!   - SMELT_BUILD_DIRTY     "1" for dirty release-profile source builds, else "0"
//!   - SMELT_BUILD_PUBLISHED "1" for a build that GitHub publishes, else "0"
//!   - SMELT_DISPLAY         canonical user-facing identity string. Single
//!     source of truth for the banner, `/version`, `/upgrade`, and `--version`.
//!     Shape: `{tag}` for a clean tagged build, `{tag}-{commits}-{sha}[-dirty]`
//!     for a dev build, `v{CARGO_PKG_VERSION}-{sha}` when no version tag is
//!     reachable (e.g. `cargo install --git`), `v{CARGO_PKG_VERSION}` when git
//!     is unavailable. Committed manifests carry the `0.0.0-dev` placeholder;
//!     release runners materialize the tag version.
//!
//! The git lookups go through `git rev-parse` / `git show` / `git describe`,
//! so they work for ordinary checkouts and worktrees alike. Release runners
//! set `SMELT_RELEASE_TAG` after materializing the matching package version;
//! this preserves the exact tag identity despite runner-local manifest edits.
//! The runners that publish builds of `main` set `SMELT_PUBLISH_MAIN`.
//! Without a version tag, the display falls back to `CARGO_PKG_VERSION` and
//! the commit.

use std::path::PathBuf;
use std::process::Command;

mod build_support;

fn main() {
    let sha = git(&["rev-parse", "--short", "HEAD"]);
    let date = git(&["show", "-s", "--format=%cI", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".into());

    let pkg_version = env!("CARGO_PKG_VERSION");
    // Dev and test builds identify the commit, not the working tree.
    let track_dirty = std::env::var("PROFILE").as_deref() != Ok("debug");
    let mut describe = vec!["describe", "--tags", "--long", "--match", "v[0-9]*"];
    if track_dirty {
        describe.push("--dirty");
    }
    let described = git(&describe);
    let release_tag = std::env::var("SMELT_RELEASE_TAG").ok();
    let identity = build_support::resolve_identity(
        described.as_deref(),
        sha.as_deref(),
        pkg_version,
        release_tag.as_deref(),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let sha = sha.unwrap_or_else(|| "unknown".into());

    let published = release_tag.is_some() || std::env::var_os("SMELT_PUBLISH_MAIN").is_some();
    let order = published
        .then(|| git(&["rev-list", "--count", "HEAD"]))
        .flatten()
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=SMELT_BUILD_ORDER={order}");
    println!("cargo:rustc-env=SMELT_BUILD_SHA={sha}");
    println!("cargo:rustc-env=SMELT_BUILD_DATE={date}");
    println!("cargo:rustc-env=SMELT_TARGET={target}");
    println!("cargo:rustc-env=SMELT_BUILD_TAG={}", identity.tag);
    println!("cargo:rustc-env=SMELT_BUILD_COMMITS={}", identity.commits);
    println!("cargo:rustc-env=SMELT_BUILD_DIRTY={}", identity.dirty);
    println!(
        "cargo:rustc-env=SMELT_BUILD_PUBLISHED={}",
        u8::from(published)
    );
    println!("cargo:rustc-env=SMELT_DISPLAY={}", identity.display);

    // Rebuild when HEAD moves. `.git/HEAD` only contains the current ref for
    // normal branch checkouts, so also watch the resolved branch ref, where the
    // commit changes, and the HEAD log, which records moves of a packed ref.
    let head_ref = git(&["rev-parse", "--symbolic-full-name", "HEAD"]);
    for pathspec in build_support::git_pathspecs(head_ref.as_deref()) {
        rerun_if_git_path(pathspec);
    }
    if track_dirty {
        rerun_if_git_path("index");
        if let Some(root) = git(&["rev-parse", "--show-toplevel"]) {
            let files = git(&["-C", &root, "ls-files"]).unwrap_or_default();
            for path in build_support::tracked_file_paths(&PathBuf::from(root), &files) {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_support.rs");
    println!("cargo:rerun-if-env-changed=SMELT_RELEASE_TAG");
    println!("cargo:rerun-if-env-changed=SMELT_PUBLISH_MAIN");
    println!("cargo:rerun-if-env-changed=TARGET");
}

/// Cargo reruns the script on every build while a watched path is missing. Git
/// keeps a ref either loose or in `packed-refs`, so one of them is often absent.
fn rerun_if_git_path(pathspec: &str) {
    if let Some(path) = git(&["rev-parse", "--git-path", pathspec]).map(PathBuf::from) {
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}
