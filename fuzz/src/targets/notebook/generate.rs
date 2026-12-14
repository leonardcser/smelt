use crate::arb::compose;
use arbitrary::Unstructured;

const NOTEBOOK_TEXT: &[&str] = &[
    "print('x')\n",
    "# Title\n",
    "x",
    "\n",
    "\r\n",
    "\t",
    "e\u{301}",
    "中文",
    "\u{1b}[31mred\u{1b}[0m",
    "\u{1b}]8;;x\u{7}",
    "\u{1b}",
    "\u{1b}[",
];

pub(super) fn cell_text(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    compose(u, NOTEBOOK_TEXT, 6)
}

pub(super) fn optional_cell_text(u: &mut Unstructured<'_>) -> arbitrary::Result<Option<String>> {
    Ok(if u.arbitrary()? {
        Some(cell_text(u)?)
    } else {
        None
    })
}

pub(super) fn cell_lines(u: &mut Unstructured<'_>) -> arbitrary::Result<Vec<String>> {
    (0..u.int_in_range(0..=4)?).map(|_| cell_text(u)).collect()
}

fn choose_optional(
    u: &mut Unstructured<'_>,
    choices: &[&str],
) -> arbitrary::Result<Option<String>> {
    Ok(if u.ratio(1, 5)? {
        None
    } else {
        Some(u.choose(choices)?.to_string())
    })
}

pub(super) fn cell_type(u: &mut Unstructured<'_>) -> arbitrary::Result<Option<String>> {
    choose_optional(u, &["code", "markdown", "raw", "", "sql"])
}

/// Ids that collide with each other and with generated cell ids.
pub(super) fn cell_id(u: &mut Unstructured<'_>) -> arbitrary::Result<Option<String>> {
    choose_optional(
        u,
        &[
            "a",
            "b",
            "a b",
            "",
            "0000000000000001",
            "0000000000000002",
            "0000000000000003",
        ],
    )
}

pub(super) fn edit_mode(u: &mut Unstructured<'_>) -> arbitrary::Result<Option<String>> {
    choose_optional(u, &["replace", "insert", "delete", "", "move"])
}
