use super::*;
use serde_json::{json, Value};
use smelt_tools::fs::FileStateCache;
use smelt_tools::notebook;
use smelt_tools::workspace::{LocalWorkspace, Workspace};
use std::collections::HashMap;

/// Fields a replace may change in its target cell.
const REPLACED_FIELDS: [&str; 4] = ["source", "cell_type", "outputs", "execution_count"];

pub(super) fn notebook_edit(
    cells: &[NotebookCell],
    edit: &NotebookEditArgs,
    offset: usize,
    limit: usize,
) {
    let before = json!({
        "cells": cells.iter().map(cell_json).collect::<Vec<_>>(),
        "metadata": { "kernelspec": { "name": "python3" } },
        "nbformat": 4,
        "nbformat_minor": 5,
    });
    let raw = serde_json::to_string_pretty(&before).expect("notebook serializes");
    let _ = notebook::render_notebook_text_from_raw(&raw, offset, limit);
    let parsed_before = notebook::parse(&raw).expect("generated notebook parses");
    assert_eq!(parsed_before.cells.len(), cells.len(), "parse lost cells");

    let dir = tempfile::tempdir().expect("notebook fuzz dir");
    let path = dir.path().join("fuzz.ipynb");
    std::fs::write(&path, &raw).expect("write notebook");
    let path_text = path.to_str().expect("temp path is UTF-8");
    let workspace = LocalWorkspace::new();
    let files = FileStateCache::new();
    let read = workspace.read(&path, None).expect("read notebook");
    files.record_read(path_text, raw.clone(), (1, usize::MAX), read.revision);

    let mut args = HashMap::from([
        ("notebook_path".to_string(), Value::from(path_text)),
        (
            "new_source".to_string(),
            Value::from(edit.new_source.as_str()),
        ),
    ]);
    for (key, value) in [
        ("edit_mode", &edit.mode),
        ("cell_id", &edit.cell_id),
        ("cell_type", &edit.cell_type),
    ] {
        if let Some(value) = value {
            args.insert(key.to_string(), Value::from(value.as_str()));
        }
    }
    if let Some(number) = edit.cell_number {
        args.insert("cell_number".to_string(), Value::from(number));
    }

    let preview = notebook::preview_render_data(&raw, &args);
    let outcome = notebook::apply_edit(
        &args,
        &notebook::NotebookEdit {
            workspace: &workspace,
            files: &files,
            cwd: dir.path(),
            home: dir.path(),
            prepared_revision: None,
        },
    );
    let written = std::fs::read_to_string(&path).expect("read edited notebook");
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            assert_eq!(
                written, raw,
                "failed notebook edit ({error}) changed the file"
            );
            return;
        }
    };
    let _ = notebook::render_notebook_text_from_raw(&written, offset, limit);
    let after: Value = serde_json::from_str(&written).expect("edited notebook is JSON");
    let parsed_after = notebook::parse(&written).expect("edited notebook parses");
    let without_cells = |nb: &Value| {
        let mut nb = nb.clone();
        nb.as_object_mut().map(|fields| fields.remove("cells"));
        nb
    };
    assert_eq!(
        without_cells(&after),
        without_cells(&before),
        "edit changed notebook fields besides cells"
    );

    let meta = &outcome.metadata;
    let mode = meta["edit_mode"].as_str().expect("edit mode in metadata");
    let index = meta["index"].as_u64().expect("index in metadata") as usize;
    let preview = preview.expect("an edit that applied has a preview");
    assert_eq!(
        (
            preview.edit_mode.as_str(),
            preview.index,
            preview.old_source.as_str(),
            preview.new_source.as_str(),
        ),
        (
            mode,
            index,
            meta["old_source"].as_str().unwrap_or_default(),
            meta["new_source"].as_str().unwrap_or_default(),
        ),
        "preview differs from the applied edit"
    );

    let old = before["cells"].as_array().expect("cells");
    let new = after["cells"].as_array().expect("edited cells array");
    match mode {
        "replace" => {
            assert_eq!(new.len(), old.len(), "replace changed the cell count");
            for (j, (a, b)) in old.iter().zip(new).enumerate() {
                assert!(
                    j == index || a == b,
                    "replace of cell {index} changed cell {j}"
                );
            }
            assert_eq!(
                without_fields(&new[index], &REPLACED_FIELDS),
                without_fields(&old[index], &REPLACED_FIELDS),
                "replace changed fields besides source, type and outputs"
            );
            let cell = &parsed_after.cells[index];
            assert_eq!(cell.source, edit.new_source, "replaced source");
            let kind = edit
                .cell_type
                .as_deref()
                .filter(|kind| !kind.is_empty())
                .unwrap_or(parsed_before.cells[index].kind.as_str());
            assert_eq!(cell.kind.as_str(), kind, "replaced cell type");
            if kind == "code" {
                assert_eq!(
                    new[index]["outputs"],
                    json!([]),
                    "replaced code keeps outputs"
                );
                assert!(
                    new[index]["execution_count"].is_null(),
                    "replaced code keeps its count"
                );
            }
        }
        "insert" => {
            let mut rest = new.clone();
            rest.remove(index);
            assert_eq!(&rest, old, "insert changed other cells");
            let cell = &parsed_after.cells[index];
            assert_eq!(cell.source, edit.new_source, "inserted source");
            assert_eq!(
                Some(cell.kind.as_str()),
                edit.cell_type.as_deref(),
                "inserted type"
            );
            let id = cell.id.as_deref().expect("inserted cell has an id");
            assert!(
                parsed_before
                    .cells
                    .iter()
                    .all(|c| c.id.as_deref() != Some(id)),
                "inserted cell reuses id {id:?}"
            );
        }
        "delete" => {
            let mut rest = old.clone();
            rest.remove(index);
            assert_eq!(&rest, new, "delete changed other cells");
        }
        other => panic!("applied unknown edit mode {other:?}"),
    }
}

fn cell_json(cell: &NotebookCell) -> Value {
    match cell {
        NotebookCell::Cell {
            cell_type,
            id,
            source,
            execution_count,
            outputs,
        } => {
            let mut fields = serde_json::Map::new();
            fields.insert("metadata".into(), json!({}));
            if let Some(cell_type) = cell_type {
                fields.insert("cell_type".into(), json!(cell_type));
            }
            if let Some(id) = id {
                fields.insert("id".into(), json!(id));
            }
            match source {
                CellSource::Text(text) => fields.insert("source".into(), json!(text)),
                CellSource::Lines(lines) => fields.insert("source".into(), json!(lines)),
                CellSource::Number(n) => fields.insert("source".into(), json!(n)),
                CellSource::Missing => None,
            };
            fields.insert("execution_count".into(), json!(execution_count));
            if let Some(outputs) = outputs {
                let outputs: Vec<Value> = outputs.iter().map(output_json).collect();
                fields.insert("outputs".into(), Value::Array(outputs));
            }
            Value::Object(fields)
        }
        NotebookCell::Null => Value::Null,
        NotebookCell::Number(n) => json!(n),
        NotebookCell::Text(text) => json!(text),
    }
}

fn output_json(output: &CellOutput) -> Value {
    match output {
        CellOutput::Stream(text) => {
            json!({ "output_type": "stream", "name": "stdout", "text": text })
        }
        CellOutput::Result { plain, html, image } => {
            let mut data = serde_json::Map::new();
            if let Some(plain) = plain {
                data.insert("text/plain".into(), json!(plain));
            }
            if let Some(html) = html {
                data.insert("text/html".into(), json!(html));
            }
            if *image {
                data.insert("image/png".into(), json!("iVBORw0KGgo="));
            }
            json!({ "output_type": "execute_result", "data": data })
        }
        CellOutput::Error {
            name,
            value,
            traceback,
        } => json!({
            "output_type": "error",
            "ename": name,
            "evalue": value,
            "traceback": traceback,
        }),
        CellOutput::Other => json!({ "output_type": "update_display_data" }),
    }
}

/// `cell` without `fields`; a cell that is not an object stays as it is.
fn without_fields(cell: &Value, fields: &[&str]) -> Value {
    let mut cell = cell.clone();
    if let Some(map) = cell.as_object_mut() {
        for field in fields {
            map.remove(*field);
        }
    }
    cell
}
