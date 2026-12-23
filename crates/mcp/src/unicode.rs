//! Repairs messages that a strict JSON parser would reject over a stray half
//! character.

use std::borrow::Cow;

/// Make one JSON message valid Unicode. Invalid UTF-8 and unpaired surrogate
/// escapes (`"\ud83d"` alone, as a server that cuts strings by UTF-16 units
/// sends) become U+FFFD. A strict parser rejects either, which would drop the
/// whole message and leave its request waiting until it times out.
pub(crate) fn repair_json(json: &[u8]) -> Cow<'_, [u8]> {
    let text = String::from_utf8_lossy(json);
    let bytes = text.as_bytes();
    let lone = lone_surrogate_escapes(bytes);
    if lone.is_empty() {
        return match text {
            Cow::Borrowed(_) => Cow::Borrowed(json),
            Cow::Owned(text) => Cow::Owned(text.into_bytes()),
        };
    }
    let mut repaired = Vec::with_capacity(bytes.len());
    let mut copied = 0;
    for at in lone {
        repaired.extend_from_slice(&bytes[copied..at]);
        repaired.extend_from_slice(br"\ufffd");
        copied = at + 6;
    }
    repaired.extend_from_slice(&bytes[copied..]);
    Cow::Owned(repaired)
}

/// Byte offsets of the `\uXXXX` escapes that are half of a surrogate pair
/// without the other half.
fn lone_surrogate_escapes(bytes: &[u8]) -> Vec<usize> {
    let mut lone = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        match utf16_escape(bytes, at) {
            Some(0xD800..=0xDBFF)
                if matches!(utf16_escape(bytes, at + 6), Some(0xDC00..=0xDFFF)) =>
            {
                at += 12;
            }
            Some(0xD800..=0xDFFF) => {
                lone.push(at);
                at += 6;
            }
            Some(_) => at += 6,
            // Any other escape: skip the backslash and the character it escapes.
            None => at += 2,
        }
    }
    lone
}

/// The code unit of the `\uXXXX` escape at `at`, if there is one.
fn utf16_escape(bytes: &[u8], at: usize) -> Option<u16> {
    let escape = bytes.get(at..at + 6)?;
    if !escape.starts_with(br"\u") || !escape[2..].iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u16::from_str_radix(std::str::from_utf8(&escape[2..]).ok()?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repaired(line: &str) -> String {
        String::from_utf8(repair_json(line.as_bytes()).into_owned()).unwrap()
    }

    #[test]
    fn lone_surrogate_escapes_become_replacement_characters() {
        assert_eq!(repaired(r#"{"t":"a \ud83d b"}"#), r#"{"t":"a \ufffd b"}"#);
        assert_eq!(
            repaired(r#"{"t":"\uDE00\ud83d"}"#),
            r#"{"t":"\ufffd\ufffd"}"#
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&repaired(r#"{"t":"x \ud83d"}"#)).unwrap();
        assert_eq!(parsed["t"], "x \u{fffd}");
    }

    #[test]
    fn valid_escapes_pass_unchanged() {
        for line in [
            r#"{"t":"😀 é \n"}"#,
            r#"{"t":"\\ud83d"}"#,
            r#"{"t":"\\😀"}"#,
        ] {
            assert!(
                matches!(repair_json(line.as_bytes()), Cow::Borrowed(_)),
                "{line}"
            );
        }
    }

    #[test]
    fn invalid_utf8_becomes_replacement_characters() {
        assert_eq!(
            &*repair_json(b"{\"t\":\"a\xff\"}"),
            "{\"t\":\"a\u{fffd}\"}".as_bytes()
        );
    }
}
