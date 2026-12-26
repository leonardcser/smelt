//! Differential fuzzing of path permissions. `PathRules::need` decides whether
//! a call may touch a path, and `PathRules::sandbox` builds what a command can
//! really reach. A command names no paths up front, so the sandbox must open
//! exactly what `need` or a session approval grants.
//!
//! Rules, approvals and granted directories pick paths of a small tree on
//! disk, so they often meet, nest and override each other.

use arbitrary::Arbitrary;
use serde::{Deserialize, Serialize};
use smelt_core::permissions::{
    temp_dirs, Access, DirectoryAccess, Intent, Layer, PathRule, PathRules, Permissions, Rule,
    WorkspaceRoots,
};
use smelt_sandbox::Reach;
use smelt_test_support::checks;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// The paths of the tree. A directory comes before what it holds.
const TREE: &[(&str, bool)] = &[
    ("ws", true),
    ("ws/a", true),
    ("ws/a/.env", false),
    ("ws/a/b", true),
    ("ws/a/b/.env", false),
    ("ws/a/b/f", false),
    ("ws/b", true),
    ("ws/b/f", false),
    ("ws/.env", false),
    ("home", true),
    ("home/a", true),
    ("home/a/b", true),
    ("home/a/b/f", false),
    ("home/a/.env", false),
    ("home/f", false),
];

/// Links into the tree, for rules and approvals that name a path through one.
const LINKS: &[(&str, &str)] = &[("ws/link", "home/a"), ("home/link", "ws/a/b")];

const GLOBS: &[&str] = &[
    "**/.env", "**/b", "**/b/**", "**/a/*", "*", "*/b", "a/**", "a/?", "~/*", "~/**/f", "~/a/*",
];

/// The tree, shared by every process. It is outside the temp directories,
/// which are always writable.
static ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/path-rules");
    std::fs::create_dir_all(&root).expect("create tree");
    let root = root.canonicalize().expect("canonical tree");
    assert!(
        !temp_dirs().iter().any(|temp| root.starts_with(temp)),
        "the checkout is in a temp directory, where every path is writable"
    );
    for (path, directory) in TREE {
        let path = root.join(path);
        if *directory {
            std::fs::create_dir_all(path).expect("create directory");
        } else {
            std::fs::write(path, "").expect("create file");
        }
    }
    for (link, target) in LINKS {
        match std::os::unix::fs::symlink(root.join(target), root.join(link)) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => {
                panic!("create link: {error}")
            }
            _ => {}
        }
    }
    root
});

/// Rules of one input that apply.
const MAX_RULES: usize = 8;

/// An index into the tree, then its links, wrapped to their number.
#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
struct Node(u8);

impl Node {
    fn path(self) -> PathBuf {
        let index = usize::from(self.0) % (TREE.len() + LINKS.len());
        let path = match TREE.get(index) {
            Some((path, _)) => path,
            None => LINKS[index - TREE.len()].0,
        };
        ROOT.join(path)
    }
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum Pattern {
    Path(Node),
    /// An index into `GLOBS`.
    Glob(u8),
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum RuleKind {
    Allow,
    Read,
    Ask,
    Deny,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
enum Level {
    Read,
    Write,
    Full,
}

impl Level {
    fn access(self) -> Access {
        match self {
            Self::Read => Access::Read,
            Self::Write => Access::Write,
            Self::Full => Access::Full,
        }
    }
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
struct RuleInput {
    pattern: Pattern,
    rule: RuleKind,
    /// Applies to the current mode only, which wins over a global rule.
    mode: bool,
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    rules: Vec<RuleInput>,
    /// Paths approved for the session.
    approvals: Vec<(Node, Level)>,
    /// Directories granted besides the workspace, writable or not.
    directories: Vec<(Node, bool)>,
    artifacts: Option<Node>,
    credentials: Option<Node>,
}

pub fn run(input: Input) {
    let workspace = ROOT.join("ws");
    let home = ROOT.join("home");
    let mut permissions = match input.credentials {
        Some(node) => Permissions::with_credentials(node.path()),
        None => Permissions::default(),
    };
    permissions.grant_directory(workspace.clone(), DirectoryAccess::Write);
    for (node, writable) in input.directories.iter().take(4) {
        let access = if *writable {
            DirectoryAccess::Write
        } else {
            DirectoryAccess::Read
        };
        let directory = node.path().canonicalize().expect("path in the tree");
        permissions.grant_directory(directory, access);
    }
    if let Some(node) = input.artifacts {
        permissions.set_artifacts(node.path());
    }
    for (node, level) in input.approvals.iter().take(4) {
        permissions.allow_path(&node.path(), level.access());
    }
    let explicit = input
        .rules
        .iter()
        .take(MAX_RULES)
        .map(|rule| parse(rule, &workspace, &home))
        .collect();
    let rules = permissions.rules(&WorkspaceRoots::default(), explicit);
    let globs: Vec<RuleKind> = input
        .rules
        .iter()
        .take(MAX_RULES)
        .filter(|rule| matches!(rule.pattern, Pattern::Glob(_)))
        .map(|rule| rule.rule)
        .collect();
    for access in [Access::Read, Access::Write, Access::Full] {
        check(&permissions, &rules, access, &globs);
    }
}

fn parse(input: &RuleInput, workspace: &Path, home: &Path) -> PathRule {
    let pattern = match input.pattern {
        Pattern::Path(node) => node.path().to_string_lossy().into_owned(),
        Pattern::Glob(index) => GLOBS[usize::from(index) % GLOBS.len()].to_string(),
    };
    let rule = match input.rule {
        RuleKind::Allow => Rule::Allow,
        RuleKind::Read => Rule::Read,
        RuleKind::Ask => Rule::Ask,
        RuleKind::Deny => Rule::Deny,
    };
    let layer = if input.mode {
        Layer::Mode
    } else {
        Layer::Global
    };
    PathRule::parse(&pattern, rule, layer, workspace, home).expect("valid pattern")
}

fn check(permissions: &Permissions, rules: &PathRules, access: Access, globs: &[RuleKind]) {
    let sandbox = rules.sandbox(access);
    for (name, _) in TREE {
        let path = ROOT.join(name);
        // The sandbox searches only the workspace and granted directories for
        // the files that globs match.
        if !globs.is_empty()
            && !permissions
                .directories()
                .keys()
                .any(|dir| path.starts_with(dir))
        {
            continue;
        }
        let reach = sandbox
            .as_ref()
            .map_or(Reach::Write, |policy| policy.reach(&path));
        let grants = |intent, level| match rules.need(&path, intent) {
            None => false,
            Some(need) => need <= access || permissions.allowed_path(&path, level),
        };
        // The tree is outside the temp directories, the only ones that a
        // command at `read` may write.
        let granted = if !grants(Intent::Read, Access::Read) {
            Reach::Hidden
        } else if access > Access::Read && grants(Intent::Write, Access::Write) {
            Reach::Write
        } else {
            Reach::Read
        };
        let context = || format!("{name} at {access:?}: {:?}", rules.rule(&path));
        assert!(
            reach <= granted,
            "a sandboxed command can do more with a path than it has permission for\n{}: {reach:?} instead of {granted:?}",
            context()
        );
        // The sandbox looks only for files that a glob restricts, so one that
        // a glob opens inside a restricted directory can stay closed. A glob
        // that hides a link hides its target too.
        let opens = globs.iter().any(|rule| match rule {
            RuleKind::Allow => true,
            RuleKind::Read | RuleKind::Ask => access == Access::Full,
            RuleKind::Deny => false,
        });
        let linked = || {
            LINKS
                .iter()
                .any(|(_, target)| path.starts_with(ROOT.join(target)))
        };
        let exact = !opens && (globs.is_empty() || !linked());
        assert!(
            !checks::applies("the sandbox opens all that is granted", exact) || reach == granted,
            "a sandboxed command can do less with a path than it has permission for\n{}: {reach:?} instead of {granted:?}",
            context()
        );
    }
}
