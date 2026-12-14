use crate::arb::{self, compose};
use arbitrary::Unstructured;
mod tokens;
use tokens::*;

/// Mix statements from one diagram grammar with raw syntax.
pub(super) fn mermaid_source(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    let kind = u.choose(MERMAID)?;
    let header = u.choose(kind.headers)?;
    let mut source = expand(u, header, kind.arrows)?;
    source.push('\n');
    for _ in 0..u.int_in_range(0..=16)? {
        source.push_str(&"  ".repeat(u.int_in_range(0..=4)?));
        if u.ratio(1, 32)? {
            source.push_str(&compose(u, MERMAID_SYNTAX, 4)?);
        } else {
            let statement = u.choose(kind.statements)?;
            source.push_str(&expand(u, statement, kind.arrows)?);
        }
        source.push('\n');
    }
    Ok(source)
}

fn expand(u: &mut Unstructured<'_>, template: &str, arrows: &[&str]) -> arbitrary::Result<String> {
    arb::expand_template(template, |hole, out| {
        match hole {
            'i' => out.push_str(u.choose(MERMAID_IDS)?),
            'l' => {
                for _ in 0..u.int_in_range(0..=3)? {
                    match u.int_in_range(0u8..=19)? {
                        0..=13 => out.push_str(u.choose(MERMAID_WORDS)?),
                        14 | 15 => out.push(' '),
                        16 | 17 => out.push(arb::char(u)?),
                        18 => out.push_str(&arb::text(u, 2)?),
                        _ => out.push_str(u.choose(MERMAID_SYNTAX)?),
                    }
                }
            }
            'a' => out.push_str(u.choose(arrows)?),
            'n' => {
                let max = if u.ratio(4, 5)? { 9 } else { u16::MAX };
                out.push_str(&u.int_in_range(0..=max)?.to_string());
            }
            _ => out.extend(['$', hole]),
        }
        Ok(())
    })
}
