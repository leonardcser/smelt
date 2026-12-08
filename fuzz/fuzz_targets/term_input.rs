#![no_main]

//! Terminal input decoder fuzz target. Builds byte streams from escape-sequence
//! fragments (CSI keys, SGR and X10 mouse, kitty keyboard, bracketed paste,
//! probe replies) mixed with raw bytes, then checks that:
//!   - decoding never panics,
//!   - splitting the stream into arbitrary reads yields the same events as one
//!     read, before and after the escape timeout,
//!   - an unterminated sequence never holds more than a bounded number of bytes.

use arbitrary::{Arbitrary, Unstructured};
use libfuzzer_sys::fuzz_target;
use tui::InputDecoder;

/// Longest pending sequence the decoder may hold. Real terminal sequences are
/// far shorter; anything longer is garbage that must be dropped, not buffered.
const MAX_PENDING: usize = 256;

const FRAGMENTS: &[&[u8]] = &[
    b"\x1b",
    b"\x1b[",
    b"\x1b[<",
    b"\x1b[M",
    b"\x1b[[",
    b"\x1bO",
    b"\x1b]",
    b"\x1b_",
    b"\x1b\\",
    b"\x1b[200~",
    b"\x1b[201~",
    b"\x1b_Gi=16777214;OK\x1b\\",
    b"\x1b[6;16;8t",
    b"\x1b[?62;c",
    b"\x07",
    b";",
    b":",
    b"?",
    b"0",
    b"1",
    b"5",
    b"13",
    b"65535",
    b"M",
    b"m",
    b"~",
    b"u",
    b"A",
    b"Z",
    b"\r",
    b"\t",
    b"\x7f",
    "é".as_bytes(),
    "界".as_bytes(),
    "🦀".as_bytes(),
];

#[derive(Debug)]
struct FuzzInput {
    stream: Vec<u8>,
    cuts: Vec<usize>,
}

impl<'a> Arbitrary<'a> for FuzzInput {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let mut stream = Vec::new();
        let pieces = u.int_in_range(0..=512)?;
        for _ in 0..pieces {
            if u.is_empty() {
                break;
            }
            match u.int_in_range(0..=7)? {
                0 => stream.push(u.arbitrary()?),
                // Long runs of one byte grow unterminated sequences.
                1 => {
                    let byte = *u.choose(b"0;a\x1b")?;
                    let len = u.int_in_range(1..=1024)?;
                    stream.extend(std::iter::repeat_n(byte, len));
                }
                _ => stream.extend_from_slice(u.choose(FRAGMENTS)?),
            }
        }
        let mut cuts = Vec::new();
        while !u.is_empty() && cuts.len() < 64 {
            cuts.push(u.int_in_range(0..=stream.len())?);
        }
        cuts.sort_unstable();
        cuts.dedup();
        Ok(Self { stream, cuts })
    }
}

fn decode_in_reads(
    stream: &[u8],
    cuts: &[usize],
) -> (Vec<impl PartialEq + std::fmt::Debug>, usize) {
    let mut decoder = InputDecoder::default();
    let mut events = Vec::new();
    let mut start = 0;
    let mut peak = 0;
    for &end in cuts.iter().chain(std::iter::once(&stream.len())) {
        events.extend(decoder.feed(&stream[start..end]));
        peak = peak.max(decoder.pending_len());
        start = end;
    }
    events.extend(decoder.flush_timeout());
    events.extend(decoder.feed(b"a"));
    (events, peak)
}

fuzz_target!(|data: &[u8]| {
    let Ok(input) = FuzzInput::arbitrary(&mut Unstructured::new(data)) else {
        return;
    };
    let (whole, whole_peak) = decode_in_reads(&input.stream, &[]);
    let (split, split_peak) = decode_in_reads(&input.stream, &input.cuts);
    assert_eq!(whole, split, "events depend on how reads split the stream");
    assert!(
        whole_peak.max(split_peak) <= MAX_PENDING,
        "decoder held {} pending bytes",
        whole_peak.max(split_peak)
    );
});
