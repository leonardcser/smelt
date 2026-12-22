//! What a person watching the terminal sees: when frames arrive, how evenly
//! text appears, how soon a key shows, and whether rows flash.

use std::time::{Duration, Instant};

use super::pty::{Output, COLS, ROWS};

const FRAME_END: &[u8] = b"\x1b[?2026l";
/// A row that goes blank and returns within this time reads as a flash.
const FLASH: Duration = Duration::from_millis(100);

/// One screen update, complete when its synchronized update ended.
pub struct Frame {
    pub at: Instant,
    pub rows: Vec<String>,
    pub bytes: usize,
}

/// An emulator of the terminal that smelt runs in.
pub fn terminal() -> vt100::Parser {
    vt100::Parser::new(
        ROWS.try_into().expect("terminal rows"),
        COLS.try_into().expect("terminal columns"),
        0,
    )
}

/// The frames `output` drew, replayed through a terminal emulator.
pub fn frames(output: &[Output]) -> Vec<Frame> {
    let mut parser = terminal();
    let mut frames = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    for chunk in output {
        pending.extend_from_slice(&chunk.bytes);
        while let Some(end) = super::find(&pending, FRAME_END) {
            let end = end + FRAME_END.len();
            parser.process(&pending[..end]);
            frames.push(Frame {
                at: chunk.at,
                rows: parser.screen().rows(0, COLS).collect(),
                bytes: end,
            });
            pending.drain(..end);
        }
    }
    frames
}

/// Milliseconds between frames that follow each other.
pub fn intervals(frames: &[Frame]) -> Vec<f64> {
    frames
        .windows(2)
        .map(|pair| ms(pair[1].at - pair[0].at))
        .collect()
}

/// The highest word number shown so far, for each frame that shows any.
pub fn progress(frames: &[Frame]) -> Vec<(Instant, usize)> {
    let mut shown = 0;
    frames
        .iter()
        .filter_map(|frame| {
            let highest = frame
                .rows
                .iter()
                .filter_map(|row| highest_number(row))
                .max()?;
            shown = shown.max(highest);
            Some((frame.at, shown))
        })
        .collect()
}

/// The highest whole six-digit number in `row`.
fn highest_number(row: &str) -> Option<usize> {
    row.split(|c: char| !c.is_ascii_digit())
        .filter(|digits| digits.len() == 6)
        .filter_map(|digits| digits.parse().ok())
        .max()
}

/// When each word of a reply numbered from `first` showed, and how many
/// milliseconds after the server sent it.
pub fn text_lag(
    progress: &[(Instant, usize)],
    first: usize,
    sent: &[Instant],
) -> Vec<(Instant, f64)> {
    let mut lags = Vec::new();
    for (at, shown) in progress {
        while let Some(sent) = sent.get(lags.len()) {
            if first + lags.len() > *shown {
                break;
            }
            lags.push((*at, ms(at.saturating_duration_since(*sent))));
        }
    }
    lags
}

/// Milliseconds between frames that show new words.
pub fn text_gaps(progress: &[(Instant, usize)]) -> Vec<f64> {
    let mut gaps = Vec::new();
    let mut last = match progress.first() {
        Some(first) => *first,
        None => return gaps,
    };
    for next in progress {
        if next.1 > last.1 {
            gaps.push(ms(next.0 - last.0));
            last = *next;
        }
    }
    gaps
}

/// How unevenly text appears: the standard deviation of the words shown per
/// 200 ms, as a percentage of their mean. Steady typing is near 0.
pub fn unevenness(progress: &[(Instant, usize)]) -> Option<f64> {
    let (first, last) = (progress.first()?.0, progress.last()?.0);
    let window = Duration::from_millis(200);
    let mut shown = Vec::new();
    let (mut at, mut index, mut before) = (first, 0, progress[0].1);
    while at + window <= last {
        at += window;
        while index + 1 < progress.len() && progress[index + 1].0 <= at {
            index += 1;
        }
        shown.push((progress[index].1 - before) as f64);
        before = progress[index].1;
    }
    let mean = shown.iter().sum::<f64>() / shown.len().max(1) as f64;
    if mean == 0.0 {
        return None;
    }
    let variance = shown
        .iter()
        .map(|words| (words - mean).powi(2))
        .sum::<f64>()
        / shown.len() as f64;
    Some(variance.sqrt() / mean * 100.0)
}

/// Rows that went blank and came back unchanged at once.
pub fn flashes(frames: &[Frame]) -> usize {
    let mut flashes = 0;
    for row in 0..usize::from(ROWS) {
        let mut blanked: Option<(Instant, &str)> = None;
        for pair in frames.windows(2) {
            let (before, after) = (pair[0].rows[row].trim(), pair[1].rows[row].trim());
            if !before.is_empty() && after.is_empty() {
                blanked = Some((pair[1].at, before));
            } else if !after.is_empty() {
                if let Some((since, text)) = blanked.take() {
                    flashes += usize::from(text == after && pair[1].at - since < FLASH);
                }
            }
        }
    }
    flashes
}

/// Milliseconds from each key to the first frame showing the text up to it.
/// `None` marks a key that never showed.
pub fn echoes(frames: &[Frame], text: &str, keys: &[Instant]) -> Vec<Option<f64>> {
    let mut from = 0;
    keys.iter()
        .enumerate()
        .map(|(index, sent)| {
            let typed = &text[..=index];
            let found = (from..frames.len()).find(|frame| {
                frames[*frame].at >= *sent
                    && frames[*frame].rows.iter().any(|row| row.contains(typed))
            })?;
            from = found;
            Some(ms(frames[found].at - *sent))
        })
        .collect()
}

pub fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(start: Instant, at_ms: u64, rows: &[&str]) -> Frame {
        let mut screen = vec![String::new(); usize::from(ROWS)];
        for (row, text) in screen.iter_mut().zip(rows) {
            (*text).clone_into(row);
        }
        Frame {
            at: start + Duration::from_millis(at_ms),
            rows: screen,
            bytes: 0,
        }
    }

    #[test]
    fn frames_end_with_their_synchronized_update_across_reads() {
        let at = Instant::now();
        let later = at + Duration::from_millis(5);
        let output = [
            Output {
                at,
                bytes: b"\x1b[?2026h\x1b[1;1Hone\x1b[?20".to_vec(),
            },
            Output {
                at: later,
                bytes: b"26l\x1b[?2026h\x1b[2;1Htwo".to_vec(),
            },
        ];
        let frames = frames(&output);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].at, later);
        assert_eq!(frames[0].rows[0].trim(), "one");
        assert_eq!(frames[0].rows[1].trim(), "");
    }

    #[test]
    fn a_blank_row_flashes_only_when_the_same_text_returns_at_once() {
        let start = Instant::now();
        let flash = [("a", 0), ("", 16), ("a", 32)];
        let scroll = [("a", 0), ("", 16), ("b", 32)];
        let slow = [("a", 0), ("", 16), ("a", 400)];
        for (rows, expected) in [(flash, 1), (scroll, 0), (slow, 0)] {
            let frames: Vec<_> = rows
                .iter()
                .map(|(text, at)| frame(start, *at, &[text]))
                .collect();
            assert_eq!(flashes(&frames), expected);
        }
    }

    #[test]
    fn unevenness_separates_steady_text_from_bursts() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let steady: Vec<_> = (0..40).map(|i| (at(i * 50), i as usize * 4)).collect();
        let bursts: Vec<_> = (0..40)
            .map(|i| (at(i * 50), i as usize / 10 * 40))
            .collect();
        assert!(unevenness(&steady).unwrap() < 5.0);
        assert!(unevenness(&bursts).unwrap() > 100.0);
    }

    #[test]
    fn echo_waits_for_the_frame_that_shows_the_key() {
        let start = Instant::now();
        let frames = [
            frame(start, 0, &["> "]),
            frame(start, 20, &["> a"]),
            frame(start, 50, &["> ab"]),
        ];
        let keys = [
            start + Duration::from_millis(5),
            start + Duration::from_millis(30),
        ];
        assert_eq!(echoes(&frames, "ab", &keys), [Some(15.0), Some(20.0)]);
        assert_eq!(echoes(&frames[..2], "ab", &keys)[1], None);
    }
}
