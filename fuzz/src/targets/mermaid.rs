//! Check that the terminal measures diagram rows as the layout engine did.

mod generate;

use arbitrary::Arbitrary;
use generate::mermaid_source;
use serde::{Deserialize, Serialize};
use smelt_text::cell_width;

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    #[arbitrary(with = mermaid_source)]
    source: String,
    width: u8,
}

pub fn run(input: Input) {
    let source = &input.source;
    let width = usize::from(input.width);
    let Ok(diagram) = smelt_mermaid::render(source, width) else {
        return;
    };
    assert!(
        diagram.width() <= width,
        "diagram is {} columns wide, more than {width}:\n{diagram}",
        diagram.width()
    );
    for row in diagram.rows() {
        for span in row {
            assert!(
                !span.text.chars().any(char::is_control),
                "diagram span has a control character: {:?}",
                span.text
            );
        }
        let laid_out: usize = row.iter().map(|s| cell_width::text_width(&s.text)).sum();
        let text: String = row.iter().map(|s| s.text.as_str()).collect();
        let shown = cell_width::text_width(&text);
        assert_eq!(
            shown, laid_out,
            "diagram row takes {shown} terminal cells but its spans {laid_out}: {text:?}"
        );
        for cluster in cell_width::graphemes(&text) {
            assert_eq!(
                cell_width::graphemes(&format!("a{cluster}a")).count(),
                3,
                "diagram cluster {cluster:?} joins its neighbors in {text:?}"
            );
            assert!(
                !cluster.chars().skip(1).any(is_diagram_glyph),
                "diagram cluster {cluster:?} absorbs a drawn glyph in {text:?}"
            );
        }
    }
}

/// Box-drawing, block and shape characters Mermaid draws borders, lines,
/// bars and arrowheads with. The canvas places them one per cell, so no
/// label cluster may absorb one; a label may still start a cluster with one.
fn is_diagram_glyph(c: char) -> bool {
    matches!(c, '\u{2500}'..='\u{25ff}')
}
