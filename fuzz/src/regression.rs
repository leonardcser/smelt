//! Replays every committed regression seed in-process.
//!
//! Seeds live at `seeds/<target>/<slug>.json`. Set `SMELT_FUZZ_TARGETS=a,b`
//! to replay only some targets.

use crate::{Replay, JSON_ROUND_TRIPS, TARGETS};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn seeds_dir() -> PathBuf {
    crate_dir().join("seeds")
}

fn selected_targets() -> BTreeSet<String> {
    let registered: BTreeSet<String> = TARGETS.iter().map(|t| t.name.to_string()).collect();
    let Ok(filter) = std::env::var("SMELT_FUZZ_TARGETS") else {
        return registered;
    };
    let selected: BTreeSet<String> = filter
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    let unknown: Vec<_> = selected.difference(&registered).collect();
    assert!(
        unknown.is_empty(),
        "SMELT_FUZZ_TARGETS names unknown targets: {unknown:?}"
    );
    selected
}

fn seed_files(dir: &Path) -> Vec<PathBuf> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => panic!("cannot list seeds in {}: {e}", dir.display()),
    };
    let mut files: Vec<PathBuf> = entries
        .map(|entry| entry.expect("read seed directory entry").path())
        .collect();
    files.sort();
    files
}

#[test]
fn regression_seeds_pass() {
    let _guard = crate::serial_test_guard();
    let selected = selected_targets();
    let mut replayed = 0;
    let mut failures = Vec::new();
    for target in TARGETS.iter().filter(|t| selected.contains(t.name)) {
        for path in seed_files(&seeds_dir().join(target.name)) {
            let label = path.strip_prefix(crate_dir()).unwrap_or(&path).display();
            if path.extension().is_none_or(|ext| ext != "json") || !path.is_file() {
                failures.push(format!("{label}: not a JSON seed file"));
                continue;
            }
            let value = match fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
            {
                Ok(value) => value,
                Err(error) => {
                    failures.push(format!("{label}: unreadable: {error}"));
                    continue;
                }
            };
            replayed += 1;
            match target.replay(value) {
                Replay::Passed => {}
                Replay::Failed(fingerprint) => {
                    failures.push(format!("{label}: fingerprint: {fingerprint}"));
                }
                Replay::Invalid(error) => failures.push(format!("{label}: invalid input: {error}")),
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {replayed} regression seeds failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn registry_matches_entry_points_and_seed_dirs() {
    let registered: BTreeSet<&str> = TARGETS.iter().map(|t| t.name).collect();
    assert_eq!(registered.len(), TARGETS.len(), "duplicate target names");

    let entry_points: BTreeSet<String> = fs::read_dir(crate_dir().join("fuzz_targets"))
        .expect("read fuzz_targets")
        .map(|entry| entry.expect("read fuzz_targets entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .map(|path| path.file_stem().unwrap().to_string_lossy().into_owned())
        .collect();
    let registered_owned: BTreeSet<String> = registered.iter().map(|s| s.to_string()).collect();
    assert_eq!(
        entry_points, registered_owned,
        "fuzz_targets/*.rs must match the registry"
    );

    for entry in fs::read_dir(seeds_dir()).expect("read seeds") {
        let path = entry.expect("read seeds entry").path();
        if path.is_dir() {
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(
                registered.contains(name.as_ref()),
                "seeds/{name} is not a registered target"
            );
        }
    }
}

#[test]
fn decoded_inputs_survive_json_round_trip() {
    for (name, round_trip) in JSON_ROUND_TRIPS {
        let target = crate::target(name).expect("round trip for a registered target");
        let mut decoded = 0;
        for seed in 0..64u64 {
            let bytes = lcg_bytes(seed, 16 + (seed as usize * 37) % 2048);
            let Ok(value) = (target.decode)(&bytes) else {
                continue;
            };
            decoded += 1;
            let again = round_trip(&value)
                .unwrap_or_else(|e| panic!("{name} seed {seed}: decoded JSON does not parse: {e}"));
            assert_eq!(
                again, value,
                "{name} seed {seed}: JSON round trip changed the input"
            );
        }
        assert!(decoded > 0, "{name}: none of the sample inputs decoded");
    }
}

pub(crate) fn lcg_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (0..len)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect()
}
