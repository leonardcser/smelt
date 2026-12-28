//! Which build of smelt runs.

use std::sync::OnceLock;

/// Package version committed in manifests. Release runners replace it with the
/// tag version, so any other value marks a release build.
pub const SOURCE_VERSION: &str = "0.0.0-dev";

/// Identity of this binary. Its build script knows it, and the binary tells it
/// with [`install`].
#[derive(Clone, Copy, Debug)]
pub struct BuildInfo {
    /// Version of the package, for comparisons.
    pub version: &'static str,
    /// Short commit.
    pub sha: Option<&'static str>,
    /// Commits up to this one, if the build is published. Those builds are all
    /// from `main`, so the greater of two is newer. A source build may come from
    /// any branch, where the number says nothing.
    pub order: Option<u32>,
    /// When the commit was made.
    pub date: Option<&'static str>,
    pub target: Option<&'static str>,
    /// Latest version tag that the commit contains.
    pub tag: Option<&'static str>,
    /// Commits since the tag.
    pub commits: u32,
    pub dirty: bool,
    /// Whether GitHub built it for others to install, as a release or from
    /// `main`. It may replace itself.
    pub published: bool,
    /// The name that users see.
    pub display: &'static str,
}

impl BuildInfo {
    /// A build that nobody identified, as in tests.
    const UNKNOWN: Self = Self {
        version: SOURCE_VERSION,
        sha: None,
        order: None,
        date: None,
        target: None,
        tag: None,
        commits: 0,
        dirty: false,
        published: false,
        display: "v0.0.0-dev",
    };

    /// Whether the release pipeline built it.
    pub fn is_release(&self) -> bool {
        self.version != SOURCE_VERSION
    }

    /// The release it is, or the last one that a source build contains.
    pub fn release_version(&self) -> &'static str {
        if self.is_release() {
            self.version
        } else {
            self.tag.unwrap_or(SOURCE_VERSION).trim_start_matches('v')
        }
    }
}

static CURRENT: OnceLock<BuildInfo> = OnceLock::new();

/// Tells which build this process runs. The first call wins.
pub fn install(build: BuildInfo) {
    let _ = CURRENT.set(build);
}

pub fn current() -> &'static BuildInfo {
    CURRENT.get().unwrap_or(&BuildInfo::UNKNOWN)
}
