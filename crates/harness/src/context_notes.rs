use std::path::Path;

pub(crate) fn workspace_note(cwd: &Path, core: &smelt_core::SessionCore) -> String {
    let mut text = cwd_note(cwd, core.projects.active());
    for project in core.projects.iter().skip(1) {
        text.push_str(&format!(
            "\nAttached project: {}",
            project.active_root.display()
        ));
        let instructions = smelt_core::instructions::project_paths(project);
        if !instructions.is_empty() {
            let files: Vec<_> = instructions
                .iter()
                .map(|path| path.display().to_string())
                .collect();
            text.push_str(&format!(
                ". Read its instructions before working there: {}",
                files.join(", ")
            ));
        }
    }
    for (path, access) in core.permissions.directories() {
        text.push_str(&format!(
            "\nAdditional access ({}): {}",
            access.as_str(),
            path.display()
        ));
    }
    text
}

/// Format the workspace note from already discovered Git data.
pub(crate) fn cwd_note(cwd: &Path, project: &smelt_worktree::ProjectContext) -> String {
    if project.managed_worktree {
        let base_path = project
            .default_base_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "not currently checked out".to_string());
        return format!(
            "Current working directory: {cwd}. This is a smelt-managed worktree: branch {branch}, worktree path {path}, default base {base}, base checkout {base_path}.",
            cwd = cwd.display(),
            branch = if project.branch.is_empty() { "HEAD" } else { &project.branch },
            path = project.active_root.display(),
            base = project.default_base,
        );
    }
    format!("Current working directory: {}.", cwd.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cwd_note_for_regular_directory() {
        let dir = tempfile::tempdir().unwrap();
        let project = smelt_worktree::project_context(dir.path(), Some(dir.path()));
        assert_eq!(
            cwd_note(dir.path(), &project),
            format!("Current working directory: {}.", dir.path().display())
        );
    }
}
