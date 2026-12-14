//! Check notebook edits against their previews, including untouched cells and files.

mod check;
mod generate;

use arbitrary::Arbitrary;
use generate::{cell_id, cell_lines, cell_text, cell_type, edit_mode, optional_cell_text};
use serde::{Deserialize, Serialize};

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    cells: Vec<NotebookCell>,
    edit: NotebookEditArgs,
    offset: u8,
    limit: Option<u8>,
}

pub fn run(input: Input) {
    check::notebook_edit(
        &input.cells,
        &input.edit,
        usize::from(input.offset),
        input.limit.map_or(usize::MAX, usize::from),
    );
}

/// One `.ipynb` cell, or a value where a cell object belongs.
#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub enum NotebookCell {
    Cell {
        #[arbitrary(with = cell_type)]
        cell_type: Option<String>,
        #[arbitrary(with = cell_id)]
        id: Option<String>,
        source: CellSource,
        execution_count: Option<i8>,
        outputs: Option<Vec<CellOutput>>,
    },
    Null,
    Number(i8),
    Text(#[arbitrary(with = cell_text)] String),
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub enum CellSource {
    Text(#[arbitrary(with = cell_text)] String),
    Lines(#[arbitrary(with = cell_lines)] Vec<String>),
    Number(i8),
    Missing,
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub enum CellOutput {
    Stream(#[arbitrary(with = cell_text)] String),
    Result {
        #[arbitrary(with = optional_cell_text)]
        plain: Option<String>,
        #[arbitrary(with = optional_cell_text)]
        html: Option<String>,
        image: bool,
    },
    Error {
        #[arbitrary(with = optional_cell_text)]
        name: Option<String>,
        #[arbitrary(with = cell_text)]
        value: String,
        #[arbitrary(with = cell_lines)]
        traceback: Vec<String>,
    },
    Other,
}

/// Arguments of a notebook edit tool call; `None` leaves an argument out.
#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct NotebookEditArgs {
    #[arbitrary(with = edit_mode)]
    mode: Option<String>,
    #[arbitrary(with = cell_id)]
    cell_id: Option<String>,
    cell_number: Option<i8>,
    #[arbitrary(with = cell_type)]
    cell_type: Option<String>,
    #[arbitrary(with = cell_text)]
    new_source: String,
}
