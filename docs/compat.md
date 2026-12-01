# Compatibility debt

Compatibility code we intend to remove while smelt is alpha is marked with
`COMPAT(<id>)` and documented here.

## `libfuzzer-shell-argv`

`fuzz/vendor/libfuzzer-sys` contains the published 0.4.13 crate, patched so
`Command::toString()` quotes literal arguments and output-redirection paths for
POSIX shells. Upstream's unquoted launcher breaks fork campaigns and corpus merges
when checkout, build or data paths contain spaces or shell metacharacters. The
build script also tracks headers, and upstream command tests match the quoting.
Windows execution is unchanged; Fuchsia already executes argv directly.

Production and the isolated integration fixture depend on this same local package.
The ordinary fixture parity test checks their canonical source paths and resolved
lockfile versions. The opt-in real integration lane exercises fork, merge, triage,
and shell argument/redirection round trips.

Remove the vendored package and this marker when a published upstream release
preserves literal POSIX argv and output paths and passes that integration lane.
Switch both dependencies together using Cargo, update both lockfiles, and retain
a resolved-runtime parity check. See `fuzz/README.md` for source provenance and
update instructions.

## `schema-0.8-upgrade`

`crates/store/src/upgrade.rs` brings a session database to schema 3 from
schema 1, which 0.8 releases write, and from schema 2, which development builds
after 0.8.1 wrote. It gives `session_values` and `side_rows` a rowid, adds
`sessions.preview`, drops the unused `transcript.summary`, and rewrites every
row still in an older form: history rows without a chain, `process_status` and
`agent_message` notes and their transcript records, and tool results with a
single `attachment`. It reads those rows through serde aliases in
`crates/protocol` that carry the same id. On a real 2.3 GB database it took
24 s once, at startup.

Remove `upgrade.rs`, its call in `db.rs` and the aliases in 0.10, and raise
`OLDEST_UPGRADABLE_VERSION` to `SCHEMA_VERSION`.
