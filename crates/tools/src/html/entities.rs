//! Character reference decoding: numeric references and the named
//! references real pages use (the HTML 4 set plus common HTML5 additions).

use smelt_text as text;

/// Longest name we try to match; anything longer is not one of ours.
const MAX_NAME: usize = 32;

/// Names for U+00A0..=U+00FF, in code point order. Browsers also accept
/// these without the trailing `;`.
const LATIN1: [&str; 96] = [
    "nbsp", "iexcl", "cent", "pound", "curren", "yen", "brvbar", "sect", "uml", "copy", "ordf",
    "laquo", "not", "shy", "reg", "macr", "deg", "plusmn", "sup2", "sup3", "acute", "micro",
    "para", "middot", "cedil", "sup1", "ordm", "raquo", "frac14", "frac12", "frac34", "iquest",
    "Agrave", "Aacute", "Acirc", "Atilde", "Auml", "Aring", "AElig", "Ccedil", "Egrave", "Eacute",
    "Ecirc", "Euml", "Igrave", "Iacute", "Icirc", "Iuml", "ETH", "Ntilde", "Ograve", "Oacute",
    "Ocirc", "Otilde", "Ouml", "times", "Oslash", "Ugrave", "Uacute", "Ucirc", "Uuml", "Yacute",
    "THORN", "szlig", "agrave", "aacute", "acirc", "atilde", "auml", "aring", "aelig", "ccedil",
    "egrave", "eacute", "ecirc", "euml", "igrave", "iacute", "icirc", "iuml", "eth", "ntilde",
    "ograve", "oacute", "ocirc", "otilde", "ouml", "divide", "oslash", "ugrave", "uacute", "ucirc",
    "uuml", "yacute", "thorn", "yuml",
];

/// Replace character references in `raw`. Inside attribute values a
/// reference without `;` followed by `=` or an alphanumeric stays literal,
/// so query strings like `?a=1&copy=2` survive.
pub(super) fn decode(raw: &str, in_attribute: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some((before, after)) = rest.split_once('&') {
        out.push_str(before);
        match reference(after, in_attribute) {
            Some((ch, len)) => {
                out.push(ch);
                rest = text::slice(after, len..after.len());
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Decode the reference at the start of `after` (the text following `&`).
/// Returns the character and how many bytes of `after` it consumed.
fn reference(after: &str, in_attribute: bool) -> Option<(char, usize)> {
    let bytes = after.as_bytes();
    if bytes.first() == Some(&b'#') {
        return numeric(bytes);
    }
    let run = bytes
        .iter()
        .take(MAX_NAME)
        .take_while(|b| b.is_ascii_alphanumeric())
        .count();
    if bytes.get(run) == Some(&b';') {
        if let Some(ch) = named(text::slice(after, 0..run)) {
            return Some((ch, run + 1));
        }
    }
    let longest_bare = 6;
    for len in (2..=run.min(longest_bare)).rev() {
        let Some(ch) = bare(text::slice(after, 0..len)) else {
            continue;
        };
        let continues_name = bytes
            .get(len)
            .is_some_and(|b| *b == b'=' || b.is_ascii_alphanumeric());
        if in_attribute && continues_name {
            return None;
        }
        return Some((ch, len));
    }
    None
}

fn numeric(bytes: &[u8]) -> Option<(char, usize)> {
    let (radix, start) = match bytes.get(1) {
        Some(b'x' | b'X') => (16, 2),
        _ => (10, 1),
    };
    let digits = bytes.get(start..).unwrap_or_default();
    let count = digits
        .iter()
        .take_while(|b| (**b as char).is_digit(radix))
        .count();
    if count == 0 {
        return None;
    }
    let value = digits.iter().take(count).fold(0u32, |acc, b| {
        let digit = (*b as char).to_digit(radix).unwrap_or(0);
        acc.saturating_mul(radix)
            .saturating_add(digit)
            .min(0x11_0000)
    });
    let semicolon = usize::from(digits.get(count) == Some(&b';'));
    Some((code_point(value), start + count + semicolon))
}

/// Map a numeric reference to the character browsers show for it.
fn code_point(value: u32) -> char {
    const REPLACEMENT: char = '\u{FFFD}';
    if value == 0 {
        return REPLACEMENT;
    }
    if let Some(ch) = windows_1252(value) {
        return ch;
    }
    char::from_u32(value).unwrap_or(REPLACEMENT)
}

/// C1 control references mean the Windows-1252 character at that byte.
fn windows_1252(value: u32) -> Option<char> {
    let ch = match value {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        _ => return None,
    };
    Some(ch)
}

/// References browsers decode even without the trailing `;`.
fn bare(name: &str) -> Option<char> {
    let ch = match name {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "COPY" => '\u{A9}',
        "REG" => '\u{AE}',
        _ => {
            let index = LATIN1.iter().position(|n| *n == name)?;
            return char::from_u32(0xA0 + index as u32);
        }
    };
    Some(ch)
}

fn named(name: &str) -> Option<char> {
    if let Some(ch) = bare(name) {
        return Some(ch);
    }
    let ch = match name {
        "apos" => '\'',
        "Tab" => '\t',
        "NewLine" => '\n',
        "excl" => '!',
        "num" => '#',
        "dollar" => '$',
        "percnt" => '%',
        "lpar" => '(',
        "rpar" => ')',
        "ast" => '*',
        "plus" => '+',
        "comma" => ',',
        "period" => '.',
        "sol" => '/',
        "colon" => ':',
        "semi" => ';',
        "equals" => '=',
        "quest" => '?',
        "commat" => '@',
        "lsqb" | "lbrack" => '[',
        "bsol" => '\\',
        "rsqb" | "rbrack" => ']',
        "Hat" => '^',
        "lowbar" => '_',
        "grave" => '`',
        "lcub" | "lbrace" => '{',
        "verbar" | "vert" => '|',
        "rcub" | "rbrace" => '}',
        "half" => '\u{BD}',
        "div" => '\u{F7}',
        "OElig" => '\u{152}',
        "oelig" => '\u{153}',
        "Scaron" => '\u{160}',
        "scaron" => '\u{161}',
        "Yuml" => '\u{178}',
        "fnof" => '\u{192}',
        "circ" => '\u{2C6}',
        "tilde" => '\u{2DC}',
        "Alpha" => '\u{391}',
        "Beta" => '\u{392}',
        "Gamma" => '\u{393}',
        "Delta" => '\u{394}',
        "Epsilon" => '\u{395}',
        "Zeta" => '\u{396}',
        "Eta" => '\u{397}',
        "Theta" => '\u{398}',
        "Iota" => '\u{399}',
        "Kappa" => '\u{39A}',
        "Lambda" => '\u{39B}',
        "Mu" => '\u{39C}',
        "Nu" => '\u{39D}',
        "Xi" => '\u{39E}',
        "Omicron" => '\u{39F}',
        "Pi" => '\u{3A0}',
        "Rho" => '\u{3A1}',
        "Sigma" => '\u{3A3}',
        "Tau" => '\u{3A4}',
        "Upsilon" => '\u{3A5}',
        "Phi" => '\u{3A6}',
        "Chi" => '\u{3A7}',
        "Psi" => '\u{3A8}',
        "Omega" | "ohm" => '\u{3A9}',
        "alpha" => '\u{3B1}',
        "beta" => '\u{3B2}',
        "gamma" => '\u{3B3}',
        "delta" => '\u{3B4}',
        "epsilon" | "epsi" => '\u{3B5}',
        "zeta" => '\u{3B6}',
        "eta" => '\u{3B7}',
        "theta" => '\u{3B8}',
        "iota" => '\u{3B9}',
        "kappa" => '\u{3BA}',
        "lambda" => '\u{3BB}',
        "mu" => '\u{3BC}',
        "nu" => '\u{3BD}',
        "xi" => '\u{3BE}',
        "omicron" => '\u{3BF}',
        "pi" => '\u{3C0}',
        "rho" => '\u{3C1}',
        "sigmaf" => '\u{3C2}',
        "sigma" => '\u{3C3}',
        "tau" => '\u{3C4}',
        "upsilon" => '\u{3C5}',
        "phi" => '\u{3C6}',
        "chi" => '\u{3C7}',
        "psi" => '\u{3C8}',
        "omega" => '\u{3C9}',
        "thetasym" => '\u{3D1}',
        "upsih" => '\u{3D2}',
        "piv" => '\u{3D6}',
        "ensp" => '\u{2002}',
        "emsp" => '\u{2003}',
        "numsp" => '\u{2007}',
        "puncsp" => '\u{2008}',
        "thinsp" | "ThinSpace" => '\u{2009}',
        "hairsp" => '\u{200A}',
        "ZeroWidthSpace" => '\u{200B}',
        "zwnj" => '\u{200C}',
        "zwj" => '\u{200D}',
        "lrm" => '\u{200E}',
        "rlm" => '\u{200F}',
        "hyphen" | "dash" => '\u{2010}',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "horbar" => '\u{2015}',
        "Verbar" => '\u{2016}',
        "lsquo" => '\u{2018}',
        "rsquo" | "rsquor" => '\u{2019}',
        "sbquo" | "lsquor" => '\u{201A}',
        "ldquo" => '\u{201C}',
        "rdquo" | "rdquor" => '\u{201D}',
        "bdquo" | "ldquor" => '\u{201E}',
        "dagger" => '\u{2020}',
        "Dagger" | "ddagger" => '\u{2021}',
        "bull" | "bullet" => '\u{2022}',
        "nldr" => '\u{2025}',
        "hellip" | "mldr" => '\u{2026}',
        "permil" => '\u{2030}',
        "prime" => '\u{2032}',
        "Prime" => '\u{2033}',
        "lsaquo" => '\u{2039}',
        "rsaquo" => '\u{203A}',
        "oline" => '\u{203E}',
        "frasl" => '\u{2044}',
        "NoBreak" => '\u{2060}',
        "euro" => '\u{20AC}',
        "image" => '\u{2111}',
        "ell" => '\u{2113}',
        "numero" => '\u{2116}',
        "weierp" => '\u{2118}',
        "real" => '\u{211C}',
        "trade" | "TRADE" => '\u{2122}',
        "alefsym" => '\u{2135}',
        "larr" | "leftarrow" => '\u{2190}',
        "uarr" | "uparrow" => '\u{2191}',
        "rarr" | "rightarrow" => '\u{2192}',
        "darr" | "downarrow" => '\u{2193}',
        "harr" | "leftrightarrow" => '\u{2194}',
        "crarr" => '\u{21B5}',
        "lArr" | "Leftarrow" => '\u{21D0}',
        "uArr" | "Uparrow" => '\u{21D1}',
        "rArr" | "Rightarrow" => '\u{21D2}',
        "dArr" | "Downarrow" => '\u{21D3}',
        "hArr" | "Leftrightarrow" => '\u{21D4}',
        "forall" => '\u{2200}',
        "part" => '\u{2202}',
        "exist" => '\u{2203}',
        "empty" => '\u{2205}',
        "nabla" => '\u{2207}',
        "isin" => '\u{2208}',
        "notin" => '\u{2209}',
        "ni" => '\u{220B}',
        "prod" => '\u{220F}',
        "sum" => '\u{2211}',
        "minus" => '\u{2212}',
        "mnplus" | "mp" => '\u{2213}',
        "lowast" => '\u{2217}',
        "radic" => '\u{221A}',
        "prop" => '\u{221D}',
        "infin" => '\u{221E}',
        "ang" => '\u{2220}',
        "mid" => '\u{2223}',
        "par" => '\u{2225}',
        "and" => '\u{2227}',
        "or" => '\u{2228}',
        "cap" => '\u{2229}',
        "cup" => '\u{222A}',
        "int" => '\u{222B}',
        "there4" => '\u{2234}',
        "sim" => '\u{223C}',
        "cong" => '\u{2245}',
        "asymp" | "approx" => '\u{2248}',
        "ne" => '\u{2260}',
        "equiv" => '\u{2261}',
        "le" | "leq" => '\u{2264}',
        "ge" | "geq" => '\u{2265}',
        "ll" => '\u{226A}',
        "gg" => '\u{226B}',
        "sub" | "subset" => '\u{2282}',
        "sup" | "supset" => '\u{2283}',
        "nsub" => '\u{2284}',
        "sube" => '\u{2286}',
        "supe" => '\u{2287}',
        "oplus" => '\u{2295}',
        "otimes" => '\u{2297}',
        "perp" => '\u{22A5}',
        "sdot" => '\u{22C5}',
        "lceil" => '\u{2308}',
        "rceil" => '\u{2309}',
        "lfloor" => '\u{230A}',
        "rfloor" => '\u{230B}',
        "lang" => '\u{27E8}',
        "rang" => '\u{27E9}',
        "loz" => '\u{25CA}',
        "starf" | "bigstar" => '\u{2605}',
        "star" => '\u{2606}',
        "phone" => '\u{260E}',
        "female" => '\u{2640}',
        "male" => '\u{2642}',
        "spades" => '\u{2660}',
        "clubs" => '\u{2663}',
        "hearts" => '\u{2665}',
        "diams" => '\u{2666}',
        "flat" => '\u{266D}',
        "natural" => '\u{266E}',
        "sharp" => '\u{266F}',
        "check" | "checkmark" => '\u{2713}',
        "cross" => '\u{2717}',
        _ => return None,
    };
    Some(ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_common_named_references() {
        assert_eq!(
            decode("a&nbsp;b &amp; &lt;x&gt; &quot;q&quot; &apos;", false),
            "a\u{A0}b & <x> \"q\" '"
        );
        assert_eq!(
            decode("&copy;&reg;&trade;&euro;&times;&middot;&bull;", false),
            "\u{A9}\u{AE}\u{2122}\u{20AC}\u{D7}\u{B7}\u{2022}"
        );
        assert_eq!(
            decode(
                "&mdash;&ndash;&hellip;&lsquo;&rsquo;&ldquo;&rdquo;&laquo;&raquo;",
                false
            ),
            "\u{2014}\u{2013}\u{2026}\u{2018}\u{2019}\u{201C}\u{201D}\u{AB}\u{BB}"
        );
    }

    #[test]
    fn latin1_names_map_to_their_code_points() {
        assert_eq!(decode("&iexcl;&yuml;&Eacute;&szlig;", false), "¡ÿÉß");
    }

    #[test]
    fn decodes_numeric_references() {
        assert_eq!(decode("&#65;&#x42;&#X43;&#0068;", false), "ABCD");
        assert_eq!(decode("&#128512;", false), "\u{1F600}");
        assert_eq!(decode("&#65 &#x42", false), "A B");
    }

    #[test]
    fn numeric_references_follow_browser_fixups() {
        assert_eq!(decode("&#0;", false), "\u{FFFD}");
        assert_eq!(decode("&#xD800;", false), "\u{FFFD}");
        assert_eq!(decode("&#x110000;", false), "\u{FFFD}");
        assert_eq!(decode("&#99999999999999999999;", false), "\u{FFFD}");
        assert_eq!(decode("&#150;&#x93;", false), "\u{2013}\u{201C}");
    }

    #[test]
    fn leaves_unknown_and_malformed_references_alone() {
        assert_eq!(
            decode("AT&T &bogus; &# &#x; & x &", false),
            "AT&T &bogus; &# &#x; & x &"
        );
    }

    #[test]
    fn legacy_names_decode_without_semicolon_in_text() {
        assert_eq!(
            decode("&copy 2024 &amp more &notit;", false),
            "\u{A9} 2024 & more \u{AC}it;"
        );
        assert_eq!(decode("&apos", false), "&apos");
    }

    #[test]
    fn attribute_values_keep_query_strings_literal() {
        assert_eq!(decode("?a=1&copy=2&amp;b", true), "?a=1&copy=2&b");
        assert_eq!(decode("?x&ampy", true), "?x&ampy");
        assert_eq!(decode("&amp &copy;", true), "& \u{A9}");
    }

    #[test]
    fn keeps_multibyte_text_around_references() {
        assert_eq!(decode("é&amp;漢&#x1F600;字", false), "é&漢\u{1F600}字");
    }
}
