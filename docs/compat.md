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

## `history-chain-column`

The `history.chain` column holds a hash chain over the conversation up to each
row, which identifies a history prefix without reading it. It came in a 0.8
patch release, and earlier 0.8 releases wrote history without it, so rows from
0.8 may have a NULL chain. Schema 2 adds the column where it is missing but
leaves existing rows as they are: computing every chain at once took 12 to 43
seconds on a real 140k-row database. `history::chain_before` folds the bodies of
rows without a chain, from the newest row that has one. An old session pays this
once, for about a second at 10k rows.

Remove the NULL fallback in `chain_before` together with a migration that
backfills every chain, once support for 0.8 databases ends.

## `schema-0.8-upgrade`

`db::upgrade` in `crates/store` brings a session database to schema 3 from
schema 1, which 0.8 releases write, and from schema 2, which development builds
after 0.8.1 wrote. Schema 2 adds `history.chain`; schema 3 gives
`session_values` and `side_rows` a rowid and adds `sessions.preview`.

Remove `upgrade`, its tests and `has_column` in 0.10, and raise
`OLDEST_UPGRADABLE_VERSION` to `SCHEMA_VERSION`.

## `delivery-notes`

Background processes, monitors and other agents once joined the conversation
as two note kinds: `process_status` and `agent_message`, with events
`background_process_completed`, `message_received` and `background_agent_ended`.
One `delivery` note now carries all of them. Sessions saved before keep the old
names in their history rows and transcript records. Serde aliases on
`HistoryNote`, `DeliveryEvent` and `Block`, and kind mappings in the store,
read them as deliveries.

Remove the aliases and mappings once sessions written before deliveries no
longer need to load.

## `tool-outcome-single-attachment`

A tool result once held at most one model-facing attachment in `attachment`.
It now holds a list in `attachments`. Sessions saved before keep the
`attachment` field in stored tool outcomes. `RawToolOutcome` in
`crates/protocol/src/message.rs` reads it as a one-item list.

Remove the field once sessions written before attachment lists no longer need
to load.

## `transcript-summary-column`

The `transcript.summary` column held the compact record a sparse transcript
kept in memory. The transcript now loads whole records for one window, so
nothing reads the column and new rows store an empty document. Dropping it
rewrites the whole transcript table on the first start after an upgrade: 17
seconds on a real 2.3 GB database, while other smelt processes time out on
the write lock and processes still running the earlier release fail to save.
The column stays until a schema change rewrites the table anyway.

Remove the column, its empty write in `insert_record` and the copy in `fork`
with the next schema version that migrates the transcript table.
