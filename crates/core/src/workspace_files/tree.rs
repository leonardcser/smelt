//! The part of a project the index covers: what the file rules and Git leave
//! of its tree. Scans and the watcher share it, so they agree.

use super::relative_slash_path;
use ignore::overrides::{Override, OverrideBuilder};
use ignore::WalkBuilder;
use smelt_tools::file_rules::FileRules;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct Tree {
    root: PathBuf,
    rules: Arc<FileRules>,
    /// Skip what Git ignores, unless a rule shows it. The files there are not
    /// indexed, and a tracked file inside an ignored directory changes the
    /// git index, which is watched.
    git_ignore: bool,
    /// What the rules show, which wins over Git's ignore rules.
    shown: Override,
}

impl Tree {
    pub(super) fn new(root: &Path, rules: &Arc<FileRules>, git_ignore: bool) -> Self {
        let mut shown = OverrideBuilder::new(root);
        if git_ignore {
            for glob in rules.shown_globs() {
                shown.add(&glob).expect("file rules hold valid globs");
            }
        }
        Self {
            root: root.to_path_buf(),
            rules: Arc::clone(rules),
            git_ignore,
            shown: shown.build().expect("file rules hold valid globs"),
        }
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    pub(super) fn git_ignore(&self) -> bool {
        self.git_ignore
    }

    /// Whether the rules let a walk look at `path`.
    pub(super) fn admits(&self, path: &Path, is_dir: bool) -> bool {
        relative_slash_path(&self.root, path).is_none_or(|path| self.rules.admits(&path, is_dir))
    }

    fn walk(&self, start: &Path) -> WalkBuilder {
        let mut builder = WalkBuilder::new(start);
        builder
            .standard_filters(false)
            .hidden(false)
            .follow_links(false);
        if self.git_ignore {
            builder
                .git_ignore(true)
                .git_exclude(true)
                .git_global(true)
                .parents(true)
                .require_git(false)
                .overrides(self.shown.clone());
        }
        builder
    }

    /// `start` and the directories below it.
    pub(super) fn dirs(&self, start: &Path) -> impl Iterator<Item = PathBuf> {
        let tree = self.clone();
        self.walk(start)
            .filter_entry(move |entry| {
                entry.file_type().is_some_and(|ty| ty.is_dir()) && tree.admits(entry.path(), true)
            })
            .build()
            .flatten()
            .map(ignore::DirEntry::into_path)
    }

    /// The files the rules show, with those Git ignores, as slash paths.
    pub(super) fn shown_files(&self) -> Vec<String> {
        if !self.rules.has_show() {
            return Vec::new();
        }
        let tree = self.clone();
        self.walk(&self.root)
            .filter_entry(move |entry| {
                let is_dir = entry.file_type().is_some_and(|ty| ty.is_dir());
                tree.admits(entry.path(), is_dir)
            })
            .build()
            .flatten()
            .filter(|entry| entry.file_type().is_some_and(|ty| !ty.is_dir()))
            .filter_map(|entry| relative_slash_path(&self.root, entry.path()))
            .filter(|path| self.rules.shows(path, false))
            .collect()
    }

    /// Whether Git ignores `dir` and no rule shows it. A walk never filters
    /// its own start, so the check lists the parent.
    pub(super) fn git_ignores(&self, dir: &Path) -> bool {
        let Some(parent) = dir.parent().filter(|_| self.git_ignore) else {
            return false;
        };
        let mut builder = self.walk(parent);
        builder.max_depth(Some(1));
        !builder.build().flatten().any(|entry| entry.path() == dir)
    }

    pub(super) fn covers_dir(&self, dir: &Path) -> bool {
        dir == self.root || (self.admits(dir, true) && !self.git_ignores(dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_tools::file_rules::FileRule;

    #[test]
    fn shown_paths_are_walked_where_git_or_a_rule_leaves_them_out() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        std::fs::write(root.join(".gitignore"), "results/\n.env\nbuild/\n").unwrap();
        for path in [
            "src/main.rs",
            "src/.env",
            "results/log.txt",
            "results/.env",
            "build/out.o",
            "build/docs/index.html",
            "build/docs/node_modules/x.js",
            "node_modules/.env",
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let shown = [".env", "build/docs"].map(|p| (p.to_string(), Some(FileRule::Show)));
        let rules = Arc::new(FileRules::generated().with(shown).unwrap());
        let tree = Tree::new(&root, &rules, true);

        let mut files = tree.shown_files();
        files.sort();
        assert_eq!(files, ["build/docs/index.html", "src/.env"]);
        let mut dirs: Vec<_> = tree.dirs(&root).collect();
        dirs.sort();
        assert_eq!(
            dirs,
            ["", "build", "build/docs", "src"].map(|dir| if dir.is_empty() {
                root.clone()
            } else {
                root.join(dir)
            })
        );
        assert!(tree.covers_dir(&root.join("build/docs")));
        assert!(!tree.covers_dir(&root.join("results")));
    }
}
