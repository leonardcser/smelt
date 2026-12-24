//! Runs random inputs of one target in-process and keeps going past failures.
//!
//! App-driving inputs are op lists that a random byte string already decodes to
//! in full, so plain random inputs reach their bugs, and without libFuzzer's
//! instrumentation and sanitizer they run many times faster. Each failure is
//! saved once, as the raw bytes libFuzzer would save, so triage treats both the
//! same.

use crate::{capture, Replay, Target};
use serde::Serialize;
use smelt_test_support::checks;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Longest input. It matches libFuzzer's default limit.
const MAX_BYTES: usize = 4096;

/// When a run ends.
pub enum Limit {
    Duration(Duration),
    /// This many random inputs, however long they take.
    Runs(u64),
}

pub struct Options<'a> {
    pub seed: u64,
    pub limit: Limit,
    /// Where failing inputs are saved. A failure that one of those already
    /// here still shows is known, and is not saved or reported again.
    pub artifacts: &'a Path,
    /// Holds the input that is running, for the caller to keep if it takes the
    /// process down or never ends.
    pub current: &'a Path,
}

/// What a run reports while it goes on.
#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// A failure that no saved input shows on this build.
    Failure {
        fingerprint: String,
        artifact: PathBuf,
    },
    Done {
        /// Inputs that ran.
        runs: u64,
        /// Failures of the saved inputs on this build.
        known: BTreeSet<String>,
        checks: BTreeMap<&'static str, checks::Count>,
    },
}

/// Runs random inputs until `options.limit`.
pub fn explore(
    target: &Target,
    options: &Options<'_>,
    mut report: impl FnMut(Event),
) -> io::Result<()> {
    let saved = saved_crashes(options.artifacts)?;
    let mut known = BTreeSet::new();
    for path in &saved {
        known.extend(failure(target, options.current, &std::fs::read(path)?)?);
    }
    let mut seen = known.clone();
    let (started, mut runs) = (Instant::now(), 0);
    for index in 0u64.. {
        let over = match options.limit {
            Limit::Duration(duration) => started.elapsed() >= duration,
            Limit::Runs(limit) => runs >= limit,
        };
        if over {
            break;
        }
        let bytes = input(options.seed, index);
        let Some(fingerprint) = failure(target, options.current, &bytes)? else {
            runs += 1;
            continue;
        };
        runs += 1;
        if !seen.insert(fingerprint.clone()) {
            continue;
        }
        if let Some(artifact) = save(options.artifacts, &saved, &fingerprint, &bytes)? {
            report(Event::Failure {
                fingerprint,
                artifact,
            });
        }
    }
    report(Event::Done {
        runs,
        known,
        checks: checks::counts(),
    });
    Ok(())
}

/// Saves the input of a failure that none of the `saved` ones shows. Workers of
/// one target can find it at the same time, so its fingerprint names the file
/// and only the one that creates it gets the path.
fn save(
    artifacts: &Path,
    saved: &BTreeSet<PathBuf>,
    fingerprint: &str,
    bytes: &[u8],
) -> io::Result<Option<PathBuf>> {
    let hash = fnv1a64(fingerprint.as_bytes());
    // An input saved earlier no longer shows this failure, so leave its name.
    let artifact = (1..)
        .map(|number| match number {
            1 => format!("crash-{hash:016x}"),
            number => format!("crash-{hash:016x}-{number}"),
        })
        .map(|name| artifacts.join(name))
        .find(|path| !saved.contains(path))
        .expect("a free name");
    match std::fs::File::create_new(&artifact) {
        Ok(mut file) => {
            io::Write::write_all(&mut file, bytes)?;
            Ok(Some(artifact))
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(error) => Err(error),
    }
}

/// The saved inputs, without those that ran out of time or memory, since running
/// them would do so again.
fn saved_crashes(artifacts: &Path) -> io::Result<BTreeSet<PathBuf>> {
    let mut saved = BTreeSet::new();
    for entry in std::fs::read_dir(artifacts)? {
        let path = entry?.path();
        let crash = path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b"crash-"));
        if crash && path.extension().is_none() {
            saved.insert(path);
        }
    }
    Ok(saved)
}

/// The fingerprint `bytes` fail with. Bytes that do not decode pass, as they
/// do under libFuzzer.
fn failure(target: &Target, current: &Path, bytes: &[u8]) -> io::Result<Option<String>> {
    let Ok(value) = (target.decode)(bytes) else {
        return Ok(None);
    };
    std::fs::write(current, bytes)?;
    Ok(match target.replay(value) {
        Replay::Failed(fingerprint) => Some(fingerprint),
        Replay::Passed => None,
        Replay::Invalid(error) => Some(format!("{}: {error}", capture::INVALID_INPUT)),
    })
}

/// Input `index` of `seed`: random bytes, as often short as long.
fn input(seed: u64, index: u64) -> Vec<u8> {
    let mut random = SplitMix(seed ^ index.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let longest = MAX_BYTES >> (random.next() % 7);
    let len = 1 + random.next() as usize % longest;
    random.bytes(len)
}

/// The splitmix64 generator.
pub struct SplitMix(pub u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAILS_ON_ODD_LENGTHS: Target = Target {
        name: "example",
        decode: |bytes| Ok(serde_json::json!(bytes.len())),
        run_json: |value| {
            let len = value.as_u64().unwrap();
            assert!(len % 2 == 0, "odd length {len}");
            Ok(())
        },
    };

    #[test]
    fn each_failure_is_saved_once_and_known_while_its_input_shows_it() {
        let _guard = crate::serial_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path().join("artifacts");
        std::fs::create_dir(&artifacts).unwrap();
        let run = || {
            let mut events = Vec::new();
            let options = Options {
                seed: 1,
                limit: Limit::Runs(50),
                artifacts: &artifacts,
                current: &dir.path().join("current"),
            };
            capture::set_quiet(true);
            explore(&FAILS_ON_ODD_LENGTHS, &options, |event| events.push(event)).unwrap();
            capture::set_quiet(false);
            events
        };

        let events = run();
        let [Event::Failure {
            fingerprint,
            artifact,
        }, Event::Done { runs, known, .. }] = events.as_slice()
        else {
            panic!("expected one failure, got {events:?}");
        };
        assert!(fingerprint.ends_with("odd length #"), "{fingerprint}");
        assert_eq!(std::fs::read(artifact).unwrap().len() % 2, 1);
        assert!(*runs == 50 && known.is_empty());

        let events = run();
        let [Event::Done { known, .. }] = events.as_slice() else {
            panic!("expected no new failure, got {events:?}");
        };
        assert_eq!(known.iter().collect::<Vec<_>>(), [fingerprint]);

        // A saved input that passes now does not stand for the failure.
        std::fs::write(artifact, "even").unwrap();
        let events = run();
        let [Event::Failure {
            fingerprint: again,
            artifact: other,
        }, Event::Done { .. }] = events.as_slice()
        else {
            panic!("expected the failure again, got {events:?}");
        };
        assert_eq!(again, fingerprint);
        assert_ne!(other, artifact);
        assert_eq!(std::fs::read(artifact).unwrap(), b"even");
    }
}
