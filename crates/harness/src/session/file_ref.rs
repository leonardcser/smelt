use std::path::{Path, PathBuf};

use smelt_tools::workspace::{EntryKind, Workspace};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtFileRef {
    pub end: usize,
    pub token: String,
}

pub fn parse_at_file_refs(text: &str) -> Vec<AtFileRef> {
    let mut graphemes = smelt_buffer::cell_width::grapheme_indices(text).peekable();
    let mut refs = Vec::new();
    let mut previous_is_boundary = true;

    while let Some((_, grapheme)) = graphemes.next() {
        let is_whitespace = grapheme.chars().all(char::is_whitespace);
        if !grapheme.starts_with('@') || !previous_is_boundary {
            previous_is_boundary = is_whitespace;
            continue;
        }

        let Some((token_start, first)) = graphemes.next() else {
            break;
        };
        if first.starts_with('"') {
            let path_start = token_start + first.len();
            let mut closing = None;
            for (start, grapheme) in graphemes.by_ref() {
                if grapheme.contains('"') {
                    closing = Some((start, grapheme));
                    break;
                }
            }
            let Some((path_end, closing)) = closing else {
                break;
            };
            if path_end > path_start {
                refs.push(AtFileRef {
                    end: path_end + closing.len(),
                    token: text[path_start..path_end].to_string(),
                });
            }
            previous_is_boundary = false;
        } else if first.chars().all(char::is_whitespace) {
            previous_is_boundary = true;
        } else {
            let path_start = token_start;
            let mut path_end = text.len();
            while let Some(&(start, grapheme)) = graphemes.peek() {
                if grapheme.chars().all(char::is_whitespace) {
                    path_end = start;
                    break;
                }
                graphemes.next();
            }
            refs.push(AtFileRef {
                end: path_end,
                token: text[path_start..path_end].to_string(),
            });
            previous_is_boundary = false;
        }
    }
    refs
}

pub(super) fn resolve_at_path(
    workspace: &dyn Workspace,
    cwd: &str,
    token: &str,
) -> Option<PathBuf> {
    if token.contains("://") || token.is_empty() {
        return None;
    }
    let path = Path::new(token);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        Path::new(cwd).join(path)
    };
    if workspace
        .metadata(&absolute)
        .is_ok_and(|metadata| metadata.kind == EntryKind::File)
    {
        Some(absolute)
    } else {
        None
    }
}

pub(super) struct ExpandedFileRefs {
    pub text: String,
    pub observations: Vec<(String, smelt_tools::fs::FileState)>,
}

/// Read and render references without publishing observations to a shared cache.
pub(super) fn prepare_at_file_refs(
    workspace: &dyn Workspace,
    text: &str,
    cwd: &str,
) -> ExpandedFileRefs {
    let refs = parse_at_file_refs(text);
    let mut observations = Vec::new();
    if refs.is_empty() {
        return ExpandedFileRefs {
            text: text.to_string(),
            observations,
        };
    }

    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for r in refs {
        out.push_str(&text[last..r.end]);
        last = r.end;

        let Some(path) = resolve_at_path(workspace, cwd, &r.token) else {
            out.push_str(&render_attached_file_error(&r.token, "file not found"));
            continue;
        };
        let path_str = path.to_string_lossy().into_owned();
        let read = workspace
            .read(&path, None)
            .and_then(|read| Ok((read.revision, read.into_text()?)));
        let (revision, raw) = match read {
            Ok(read) => read,
            Err(err) => {
                out.push_str(&render_attached_file_error(&path_str, &err.to_string()));
                continue;
            }
        };
        observations.push((
            path_str.clone(),
            smelt_tools::fs::FileState {
                content: raw.clone(),
                revision,
                read_range: Some((1, usize::MAX)),
            },
        ));
        match render_attached_file(&path, &raw) {
            Ok(rendered) => out.push_str(&rendered),
            Err(err) => out.push_str(&render_attached_file_error(&path_str, &err)),
        }
    }
    out.push_str(&text[last..]);
    ExpandedFileRefs {
        text: out,
        observations,
    }
}

fn render_attached_file(path: &Path, raw: &str) -> Result<String, String> {
    let display = path.display().to_string();
    let path_attr = xml_escape(&display);
    let call = render_synthetic_read_call(&display);
    if smelt_tools::notebook::is_notebook_path(&display) {
        let body = smelt_tools::notebook::render_notebook_text_from_raw(raw, 1, usize::MAX)?;
        Ok(format!(
            "\n\n{call}\n\n<attached_file path=\"{path_attr}\" tool=\"read_file\" already_read=\"true\" source=\"user_attachment\">\n{body}\n</attached_file>"
        ))
    } else {
        let body = smelt_tools::fs::render_text_window(raw, 1, usize::MAX)
            .unwrap_or_else(|| "offset beyond end of file".into());
        Ok(format!(
            "\n\n{call}\n\n<attached_file path=\"{path_attr}\" tool=\"read_file\" already_read=\"true\" source=\"user_attachment\">\n{body}\n</attached_file>"
        ))
    }
}

fn render_synthetic_read_call(path: &str) -> String {
    let args = serde_json::json!({
        "file_path": path,
        "offset": 1,
    });
    format!("Called the read_file tool with the following input: {args}")
}

fn render_attached_file_error(path: &str, err: &str) -> String {
    let path = xml_escape(path);
    let err = xml_escape(err);
    format!("\n\n<attached_file_error path=\"{path}\">\n{err}\n</attached_file_error>")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_tools::fs::FileStateCache;
    use smelt_tools::workspace::LocalWorkspace;

    #[test]
    fn parses_plain_and_quoted_tokens() {
        assert_eq!(
            parse_at_file_refs("read @src/main.rs and @\"path with space.txt\"")
                .into_iter()
                .map(|r| r.token)
                .collect::<Vec<_>>(),
            vec!["src/main.rs", "path with space.txt"]
        );
    }

    #[test]
    fn requires_token_boundary() {
        assert!(parse_at_file_refs("email me@example.com").is_empty());
        assert!(parse_at_file_refs("just @").is_empty());
    }

    #[test]
    fn parses_unicode_paths() {
        assert_eq!(
            parse_at_file_refs("read @資料/メモ.txt")
                .into_iter()
                .map(|r| r.token)
                .collect::<Vec<_>>(),
            vec!["資料/メモ.txt"]
        );
    }

    #[test]
    fn file_ref_tokens_and_endpoints_never_split_graphemes() {
        let quoted = parse_at_file_refs("read @\"\u{301}missing\u{600}\" next")
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(quoted.token, "missing");

        let plain = parse_at_file_refs("read @missing\u{600}  next")
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(plain.token, "missing\u{600} ");

        for (text, reference) in [
            ("read @\"\u{301}missing\u{600}\" next", quoted),
            ("read @missing\u{600}  next", plain),
        ] {
            assert_eq!(
                smelt_buffer::text::snap_grapheme(text, reference.end),
                reference.end
            );
        }
        assert!(parse_at_file_refs("read  \u{301}@missing").is_empty());
        assert_eq!(
            parse_at_file_refs("read @\u{301}missing")[0].token,
            "missing"
        );
    }

    fn observe(cache: &FileStateCache, observations: Vec<(String, smelt_tools::fs::FileState)>) {
        for (path, state) in observations {
            cache.set(&path, state);
        }
    }

    #[test]
    fn expansion_marks_attachment_as_read_file_output() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("note.txt");
        std::fs::write(&file, "hello\nworld").unwrap();
        let cache = FileStateCache::new();

        let ExpandedFileRefs {
            text: expanded,
            observations,
        } = prepare_at_file_refs(
            &LocalWorkspace::new(),
            "summarize @note.txt",
            &tmp.path().to_string_lossy(),
        );
        observe(&cache, observations);
        let path = file.to_string_lossy();

        assert!(expanded.contains("Called the read_file tool with the following input:"));
        let json_path = serde_json::to_string(path.as_ref()).unwrap();
        assert!(expanded.contains(&format!(r#""file_path":{json_path}"#)));
        assert!(expanded.contains(&format!(
            "<attached_file path=\"{path}\" tool=\"read_file\" already_read=\"true\" source=\"user_attachment\">"
        )));
        assert!(expanded.contains("\nhello"));
        assert!(cache.has(&path));
    }

    #[test]
    fn expanded_attachment_satisfies_edit_staleness_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("note.txt");
        std::fs::write(&file, "hello\nworld").unwrap();
        let cache = FileStateCache::new();

        let workspace = LocalWorkspace::new();
        let expanded =
            prepare_at_file_refs(&workspace, "edit @note.txt", &tmp.path().to_string_lossy());
        observe(&cache, expanded.observations);
        let path = file.to_string_lossy();

        smelt_tools::fs::checked_edit_file(&workspace, &path, "hello", "hi", false, &cache, None)
            .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hi\nworld");
    }
}
