//! Which files a search looks at: patterns that skip files and folders, or
//! show ones that something else leaves out.

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// Version-control folders, and smelt's worktrees.
const VCS: &[&str] = &[".git/", ".jj/", ".hg/", ".svn/", ".sl/", ".worktrees/"];

/// Dependencies, build output and caches.
const GENERATED: &[&str] = &[
    "node_modules/",
    "bower_components/",
    "jspm_packages/",
    "target/",
    "build/",
    "dist/",
    "out/",
    ".next/",
    ".nuxt/",
    ".svelte-kit/",
    ".angular/",
    ".astro/",
    ".parcel-cache/",
    ".turbo/",
    ".vite/",
    "coverage/",
    ".nyc_output/",
    "__pycache__/",
    ".pytest_cache/",
    ".mypy_cache/",
    ".ruff_cache/",
    ".tox/",
    ".nox/",
    ".hypothesis/",
    ".venv/",
    "venv/",
    "env/",
    ".gradle/",
    ".idea/",
    ".metadata/",
    ".settings/",
    ".classpath",
    ".project",
    ".stack-work/",
    "_build/",
    "deps/",
    "CMakeFiles/",
    "cmake-build-debug/",
    "cmake-build-release/",
    "DerivedData/",
    "Pods/",
    "bazel-*/",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileRule {
    /// Look at the path, even where Git ignores it.
    Show,
    /// Leave the path out, with everything beneath it.
    Skip,
}

/// A set of rules, by pattern. A pattern without a slash matches a name in
/// any folder. One with a slash starts at the root of the search, unless it
/// starts with `**/`. A trailing slash matches folders only. `*` and `?`
/// stay within one name.
#[derive(Clone, Debug, Default)]
pub struct FileRules {
    rules: BTreeMap<String, FileRule>,
    matcher: Matcher,
}

impl PartialEq for FileRules {
    fn eq(&self, other: &Self) -> bool {
        self.rules == other.rules
    }
}

#[derive(Clone, Debug, Default)]
struct Matcher {
    names: HashMap<String, Entry>,
    name_globs: Globs,
    paths: Globs,
    /// The folders above the paths that show something.
    above_shown: GlobSet,
}

#[derive(Clone, Debug, Default)]
struct Globs {
    set: GlobSet,
    entries: Vec<Entry>,
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    rule: FileRule,
    folders_only: bool,
    /// Matches in any folder, not only from the root.
    anywhere: bool,
    /// At the same depth the longer pattern wins.
    len: usize,
}

/// A pattern taken apart.
struct Parsed<'a> {
    glob: &'a str,
    folders_only: bool,
    is_name: bool,
    anywhere: bool,
}

impl<'a> Parsed<'a> {
    fn new(pattern: &'a str) -> Self {
        let glob = pattern.trim_end_matches('/');
        let is_name = !glob.contains('/');
        Self {
            glob: glob.strip_prefix('/').unwrap_or(glob),
            folders_only: glob.len() < pattern.len(),
            is_name,
            anywhere: is_name || glob.starts_with("**/"),
        }
    }

    /// The folders above the path, as globs from the root.
    fn parents(&self) -> impl Iterator<Item = &'a str> {
        let glob = self.glob;
        let anchored = !self.anywhere;
        glob.match_indices('/')
            .filter(move |_| anchored)
            .map(move |(at, _)| &glob[..at])
    }
}

fn compile(pattern: &str, glob: &str) -> Result<Glob, String> {
    GlobBuilder::new(glob)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .map_err(|error| format!("invalid pattern `{pattern}`: {error}"))
}

impl FileRules {
    fn skipping<'a>(patterns: impl IntoIterator<Item = &'a str>) -> Self {
        let edits = patterns
            .into_iter()
            .map(|pattern| (pattern.to_string(), Some(FileRule::Skip)));
        Self::default()
            .with(edits)
            .expect("bundled patterns are valid")
    }

    /// Skip version-control folders.
    pub fn version_control() -> Self {
        Self::skipping(VCS.iter().copied())
    }

    /// Skip version-control folders, dependencies, build output and caches.
    pub fn generated() -> Self {
        Self::skipping(VCS.iter().chain(GENERATED).copied())
    }

    /// These rules with `edits` merged in; `None` removes a pattern. `build`
    /// and `build/` name the same rule, so the last one set replaces it.
    pub fn with(
        &self,
        edits: impl IntoIterator<Item = (String, Option<FileRule>)>,
    ) -> Result<Self, String> {
        let mut rules = self.rules.clone();
        for (pattern, rule) in edits {
            let key = pattern.trim_end_matches('/');
            if key.is_empty() || key.starts_with(['~', '!']) || key.split('/').any(|p| p == "..") {
                return Err(format!(
                    "invalid pattern `{pattern}`: use a name, or a path below the project"
                ));
            }
            rules.retain(|other, _| other.trim_end_matches('/') != key);
            if let Some(rule) = rule {
                rules.insert(pattern, rule);
            }
        }
        let matcher = Matcher::new(&rules)?;
        Ok(Self { rules, matcher })
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, FileRule)> {
        self.rules
            .iter()
            .map(|(pattern, rule)| (pattern.as_str(), *rule))
    }

    /// What the rules say about `path`, a slash path below the root. The
    /// closest match wins: a rule for a folder covers what is inside it.
    /// Inside a skipped folder only a path from the root can show something,
    /// so showing `*.md` does not open `node_modules`.
    pub fn verdict(&self, path: &str, is_dir: bool) -> Option<FileRule> {
        let mut verdict = None;
        let ends = path.match_indices('/').map(|(at, _)| at);
        let mut start = 0;
        for end in ends.chain([path.len()]) {
            let folder = end < path.len() || is_dir;
            if let Some(entry) = self
                .matcher
                .closest(&path[..end], &path[start..end], folder)
            {
                let reopens = entry.rule == FileRule::Show && verdict == Some(FileRule::Skip);
                if !(reopens && entry.anywhere) {
                    verdict = Some(entry.rule);
                }
            }
            start = end + 1;
        }
        verdict
    }

    pub fn skips(&self, path: &str, is_dir: bool) -> bool {
        self.verdict(path, is_dir) == Some(FileRule::Skip)
    }

    pub fn shows(&self, path: &str, is_dir: bool) -> bool {
        self.verdict(path, is_dir) == Some(FileRule::Show)
    }

    /// Whether a walk looks at `path`: what is not skipped, and the skipped
    /// folders that lead to something shown.
    pub fn admits(&self, path: &str, is_dir: bool) -> bool {
        !self.skips(path, is_dir) || (is_dir && self.matcher.above_shown.is_match(path))
    }

    pub fn has_show(&self) -> bool {
        self.rules.values().any(|rule| *rule == FileRule::Show)
    }

    /// What the rules show and the folders that lead there, as gitignore
    /// globs: a walk that includes them finds what Git ignores.
    pub fn shown_globs(&self) -> Vec<String> {
        let mut globs = Vec::new();
        for (pattern, rule) in &self.rules {
            if *rule != FileRule::Show {
                continue;
            }
            let parsed = Parsed::new(pattern);
            globs.extend(parsed.parents().map(|parent| format!("/{parent}/")));
            let start = match (parsed.anywhere, parsed.is_name) {
                (true, true) => "**/",
                (true, false) => "",
                (false, _) => "/",
            };
            let end = if parsed.folders_only { "/" } else { "" };
            globs.push(format!("{start}{}{end}", parsed.glob));
            globs.push(format!("{start}{}/**", parsed.glob));
        }
        globs
    }

    /// Arguments that make `rg` leave out what the rules skip. Paths start at
    /// the directory it runs in.
    pub fn rg_args(&self) -> impl Iterator<Item = String> + '_ {
        self.skipped().map(|pattern| format!("--glob=!{pattern}"))
    }

    /// Arguments that make `grep` leave out the names the rules skip. It
    /// cannot match paths.
    pub fn grep_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for parsed in self.skipped().map(Parsed::new).filter(|p| p.is_name) {
            args.push(format!("--exclude-dir={}", parsed.glob));
            if !parsed.folders_only {
                args.push(format!("--exclude={}", parsed.glob));
            }
        }
        args
    }

    fn skipped(&self) -> impl Iterator<Item = &str> {
        self.iter()
            .filter(|(_, rule)| *rule == FileRule::Skip)
            .map(|(pattern, _)| pattern)
    }

    /// The rules without those that match `path` or a folder above it.
    fn without_matching(&self, path: &str) -> Self {
        let mut rules = self.rules.clone();
        rules.retain(|pattern, rule| {
            let only = BTreeMap::from([(pattern.clone(), *rule)]);
            let matcher = Matcher::new(&only).expect("the pattern compiled before");
            let rule = Self {
                rules: only,
                matcher,
            };
            rule.verdict(path, true).is_none()
        });
        let matcher = Matcher::new(&rules).expect("the patterns compiled before");
        Self { rules, matcher }
    }
}

impl Matcher {
    fn new(rules: &BTreeMap<String, FileRule>) -> Result<Self, String> {
        let mut names = HashMap::new();
        let mut name_globs = (GlobSetBuilder::new(), Vec::new());
        let mut paths = (GlobSetBuilder::new(), Vec::new());
        let mut above_shown = GlobSetBuilder::new();
        for (pattern, rule) in rules {
            let parsed = Parsed::new(pattern);
            let entry = Entry {
                rule: *rule,
                folders_only: parsed.folders_only,
                anywhere: parsed.anywhere,
                len: parsed.glob.len(),
            };
            if *rule == FileRule::Show {
                for parent in parsed.parents() {
                    above_shown.add(compile(pattern, parent)?);
                }
            }
            if parsed.is_name && !parsed.glob.contains(['*', '?', '[', '{', '\\']) {
                names.insert(parsed.glob.to_string(), entry);
                continue;
            }
            let (set, entries) = if parsed.is_name {
                &mut name_globs
            } else {
                &mut paths
            };
            set.add(compile(pattern, parsed.glob)?);
            entries.push(entry);
        }
        let build = |set: GlobSetBuilder| set.build().map_err(|error| error.to_string());
        Ok(Self {
            names,
            name_globs: Globs {
                set: build(name_globs.0)?,
                entries: name_globs.1,
            },
            paths: Globs {
                set: build(paths.0)?,
                entries: paths.1,
            },
            above_shown: build(above_shown)?,
        })
    }

    /// The longest rule that matches exactly this path, not a parent.
    fn closest(&self, path: &str, name: &str, folder: bool) -> Option<Entry> {
        let applies = |entry: &Entry| folder || !entry.folders_only;
        let name_rule = self.names.get(name).copied().filter(applies);
        [(&self.name_globs, name), (&self.paths, path)]
            .into_iter()
            .filter(|(globs, _)| !globs.entries.is_empty())
            .flat_map(|(globs, text)| {
                let matches = globs.set.matches(text).into_iter();
                matches.map(|index| globs.entries[index])
            })
            .filter(applies)
            .chain(name_rule)
            .max_by_key(|entry| entry.len)
    }
}

/// Rules for the paths of one search. Path patterns start at `root`; outside
/// it, names still match.
#[derive(Clone, Debug, Default)]
pub struct RootedRules {
    root: PathBuf,
    rules: Arc<FileRules>,
}

impl RootedRules {
    pub fn new(root: impl Into<PathBuf>, rules: Arc<FileRules>) -> Self {
        Self {
            root: root.into(),
            rules,
        }
    }

    /// The rules left for a search that starts at `path`: naming a skipped
    /// place searches it.
    pub fn starting_at(&self, path: &Path) -> Self {
        let rules = match self.relative(path) {
            Some(path) if self.rules.verdict(&path, true).is_some() => {
                Arc::new(self.rules.without_matching(&path))
            }
            _ => Arc::clone(&self.rules),
        };
        Self {
            root: self.root.clone(),
            rules,
        }
    }

    pub fn admits(&self, path: &Path, is_dir: bool) -> bool {
        self.relative(path)
            .is_none_or(|path| self.rules.admits(&path, is_dir))
    }

    pub fn rules(&self) -> &FileRules {
        &self.rules
    }

    /// `path` as the rules see it; `None` for the root itself.
    fn relative(&self, path: &Path) -> Option<String> {
        let path = path.strip_prefix(&self.root).unwrap_or(path);
        let names: Vec<_> = path
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_string_lossy()),
                _ => None,
            })
            .collect();
        (!names.is_empty()).then(|| names.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FileRule::{Show, Skip};

    fn rules(edits: &[(&str, Option<FileRule>)]) -> FileRules {
        FileRules::generated()
            .with(edits.iter().map(|(p, rule)| (p.to_string(), *rule)))
            .unwrap()
    }

    #[test]
    fn names_match_in_any_folder_and_paths_from_the_root() {
        let rules = rules(&[
            ("*.snap", Some(Skip)),
            ("docs/site", Some(Skip)),
            ("/notes", Some(Skip)),
            ("**/gen/*.rs", Some(Skip)),
        ]);
        for path in [
            "a.snap",
            "x/y/a.snap",
            "docs/site/index.html",
            "notes/a.md",
            "x/gen/a.rs",
            "gen/a.rs",
            "web/node_modules/pkg/index.js",
            "bazel-out/a",
        ] {
            assert!(rules.skips(path, false), "{path}");
        }
        for path in [
            "x/docs/site/index.html",
            "x/notes/a.md",
            "x/gen/deep/a.rs",
            "my-target/a.rs",
            "scripts/build",
        ] {
            assert_eq!(rules.verdict(path, false), None, "{path}");
        }
        assert!(rules.skips("scripts/build", true));
    }

    #[test]
    fn closest_rule_wins_and_only_paths_reopen_a_skipped_folder() {
        let rules = rules(&[
            ("*.md", Some(Show)),
            ("build/*/docs", Some(Show)),
            ("**/dist/keep", Some(Show)),
            ("*.log", Some(Skip)),
            ("keep.log", Some(Show)),
        ]);
        assert!(rules.shows("a/readme.md", false));
        assert!(rules.skips("node_modules/pkg/readme.md", false));
        assert!(rules.skips("web/dist/keep/a.js", false));
        assert!(rules.shows("build/x/docs/index.html", false));
        assert!(rules.skips("build/x/docs/node_modules/a.js", false));
        assert!(rules.skips("build/other.html", false));
        assert!(rules.skips("a/b.log", false));
        assert!(rules.shows("a/keep.log", false));

        assert!(rules.admits("build", true));
        assert!(rules.admits("build/x", true));
        assert!(!rules.admits("build/x/other", true));
        assert!(!rules.admits("build/x", false));
        assert!(!rules.admits("dist", true));
    }

    #[test]
    fn edits_replace_or_remove_a_rule_with_or_without_its_slash() {
        let removed = rules(&[("build", None)]);
        assert_eq!(removed.verdict("build/a.rs", false), None);
        let shown = rules(&[("build", Some(Show))]);
        assert!(shown.shows("build/a.rs", false));
        assert!(shown.iter().all(|(pattern, _)| pattern != "build/"));
        for bad in ["", "/", "~/dev", "!x", "../x", "a[", "a/../b"] {
            let edit = [(bad.to_string(), Some(Skip))];
            assert!(FileRules::default().with(edit).is_err(), "{bad}");
        }
    }

    #[test]
    fn naming_a_skipped_place_searches_it() {
        let rules = RootedRules::new("/w/.worktrees/x", Arc::new(FileRules::version_control()));
        assert!(!rules.admits(Path::new("/w/.worktrees/x/.git"), true));
        assert!(rules.admits(Path::new("/w/.worktrees/x/src"), true));

        let inside = rules.starting_at(Path::new("/w/.worktrees/x/.git/hooks"));
        assert!(inside.admits(Path::new("/w/.worktrees/x/.git/hooks/pre-commit"), false));
        assert!(!inside.admits(Path::new("/w/.worktrees/x/.git/hooks/.hg"), true));

        let outside = rules.starting_at(Path::new("/w/.worktrees/y"));
        assert!(outside.admits(Path::new("/w/.worktrees/y/src"), true));
        assert!(!outside.admits(Path::new("/w/.worktrees/y/.git"), true));
    }
}
