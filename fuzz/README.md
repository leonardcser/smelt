# smelt fuzz

These are smelt's randomized property tests. Each target runs smelt code from
this repository in-process with generated inputs and checks it against an
oracle, not just "does not panic". Targets never touch the network or other
software. Failures become readable regression seeds that are fixed here.

| target              | what it fuzzes                                                          | oracle                                                                                                          |
| ------------------- | ----------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| `smelt_loop`        | TUI event loop: keys, mouse, resize, engine events, tools, Lua reloads  | per-op state oracles (prompt model, permissions, tool ids, costs) and leak checks                               |
| `lua_loop`          | Lua `smelt.*` API, keymaps and reloads                                  | recipes must succeed, registered handles resolve and run, runtime released                                      |
| `transcript_render` | transcript-producing engine events and their rendering                  | structured markdown, ANSI and diff payloads + render invariants                                                 |
| `transcript_ops`    | transcript scrolling, cursor motion, mouse and Vim selection, copy      | semantic scroll trace oracles; selection keeps its text, copies what it highlights, `gv` and operator agreement |
| `engine_events`     | the TUI applying engine lifecycle events and canonical history          | independent active-turn and canonical-history model                                                             |
| `edit_ops`          | editor core: buffer edits, vim keys, mouse, resize                      | text content model, undo round trip, grapheme-aligned cursor and selection                                      |
| `engine_turns`      | the real engine turn loop on scripted transport and virtual time        | tool pairing, turn lifecycle, steering, request-prefix stability                                                |
| `provider_body`     | request bodies of all three wire formats and their configuration        | schema invariants + cache-prefix stability across history changes                                               |
| `provider_stream`   | the production streaming parser of all three wire formats               | logical response round trip, chunk-split invariance, cross-format equivalence                                   |
| `claude_code`       | native agent sessions over simulated stream-json pipes and virtual time | turn lifecycle, prompt and note delivery, history, control replies and background tasks                         |
| `store_state`       | two store handles, retained snapshots, batches and foreign SQLite locks | durable history, catalog, ownership, contention, forks and integrity                                            |
| `parsers`           | Markdown, inline spans, diffs, file refs, prompt display                | chunking invariance, width bounds, diff regeneration, boundary-aligned ranges                                   |
| `mermaid`           | diagram layout and rendering                                            | terminal widths and grapheme boundaries match the canvas                                                        |
| `html`              | page text, Markdown conversion, search results and links                | whitespace normalization, link resolution and uniqueness                                                        |
| `notebook`          | notebook edits and previews                                             | file round trip, target cell isolation and unchanged files on error                                             |
| `ansi_parser`       | ANSI parser, state scan, wrapping and emission                          | span invariants, state-scan differential, wrap bounds, `vt100` differential                                     |
| `term_input`        | terminal input decoder: keys, mouse, paste, probe replies               | read-split invariance, encoded events decode back to themselves                                                 |
| `grid_invariants`   | terminal grid painting, snapshots, compositor and diff output           | wide-cell invariants, snapshot round trip, terminal output replayed in `vt100` equals the grid                  |
| `text_ops`          | `smelt_text` char, grapheme and cell helpers                            | exact reference model                                                                                           |
| `attached_ops`      | `AttachedTextMut` text with attachment markers                          | per-char reference model                                                                                        |

## How a target is built

Each target is one module in `fuzz/src/targets/` with a serde-serializable
`Input` and a `run(input)` function, listed in `TARGETS` (`fuzz/src/lib.rs`).
`fuzz/fuzz_targets/<target>.rs` is only the libFuzzer entry point, which decodes
`Input` from raw bytes with `arbitrary`. Because every input also has a JSON
form, one tool decodes, replays and shrinks any target, and every regression
seed is readable JSON that survives changes to the byte encoding.

Shared generators live in `fuzz/src/arb.rs` (text with real grapheme and width
edge cases, styles, colors) and `fuzz/src/history.rs` (conversation histories).
Optional libFuzzer dictionaries live in `fuzz/dicts/<target>.dict`.

## Setup once

```sh
rustup toolchain install nightly
cargo install cargo-fuzz
rustup component add llvm-tools-preview --toolchain nightly   # for coverage
```

## Workflow

```sh
cargo xtask fuzz status                     # sessions, corpora, seeds, artifacts, coverage growth
cargo xtask fuzz session                  # rotate all targets until stopped
cargo xtask fuzz session --cpus 4 --duration 43200  # 12 hours after the build
cargo xtask fuzz session transcript_ops lua_loop   # selected targets only
cargo xtask fuzz run smelt_loop --fork 8    # fuzz until the first failure or Ctrl-C
cargo xtask fuzz triage smelt_loop <artifact>
cargo xtask fuzz coverage [target...]       # snapshot covered lines per target
cargo xtask fuzz verify [target...]         # build targets, then replay their seeds
```

### Sessions

`session` builds the selected targets once (all by default). It uses half
of the available CPUs rounded up unless `--cpus N` sets a different total
fork budget. This limits fuzz workers, not build jobs or memory usage.
`--duration SECONDS` starts after the build and includes corpus replay.
Without a duration the command runs until interrupted or all targets fail.

Each target replays its corpus before its first turn. libFuzzer replays it
again at the start of every turn, so a turn lasts five minutes or ten times
that replay, whichever is longer. Slow targets with large corpora still spend
most of a turn fuzzing. Short sessions use shorter turns. Healthy targets
then return to the end of the queue. Spare forks are shared among the
remaining targets. A preflight or fuzz failure parks that target for the
rest of this invocation. Other targets keep running. The session exits
nonzero if any target failed. A short budget may expire before all targets
run. Ctrl-C or SIGTERM stops the supervisor and its worker processes.

Use `status` to check active jobs and pending artifacts.
The data root contains `sessions/<run>/session.txt` with the starting HEAD
and configuration, failure logs in that directory, and raw inputs in
`artifacts/<target>/`. Review failures during the run or after it ends. A new
invocation reuses the corpus and retries previously failed targets.

For overnight runs start the command in `tmux` or a job manager so it
survives logout. Keep the checkout and build directory stable while the
session runs, and use a separate checkout for fixes.

### Single targets and triage

`run` builds the target with AddressSanitizer, replays the whole corpus once
without forking (fork mode would silently skip inputs that now crash), then
fuzzes with `-fork=N` and stops at the first crash, timeout or OOM. An input
that runs longer than 30 seconds fails as a timeout and is saved. It passes
`fuzz/dicts/<target>.dict` when present. `--cmin` minimizes the corpus first,
`--sanitizer none` trades checks for speed, and trailing `-flag=value` options
accept numeric tuning options (for example `-max_total_time=3600`, `-seed=42`
and `-use_value_profile=1`). The wrapper controls modes, exit codes and paths.

`triage` decodes the artifact to `<artifact>.json`, replays it in-process to get
its failure fingerprint (panic location plus message with numbers normalized),
then shrinks it structurally. It publishes `<artifact>.min.json` only after a
fresh process confirms the same fingerprint. If in-process replay cannot
reproduce a failure (for example, one that needs a sanitizer), triage keeps the
decoded JSON and prints the command to replay the raw artifact.

After fixing the bug, commit the minimized input as
`fuzz/seeds/<target>/<bug-slug>.json` with `_about` (what the input does) and
`_fix` (what the fix changed) fields. The seed must fail before the fix and pass
after it. Then delete the artifact files.

## Regression seeds

```sh
cargo test --profile seeds --manifest-path fuzz/Cargo.toml --lib
SMELT_FUZZ_TARGETS=text_ops,lua_loop cargo test --profile seeds --manifest-path fuzz/Cargo.toml --lib
```

The fuzz crate's tests replay every seed in-process on stable Rust, continue past
failures, and list every failing seed with its fingerprint. CI runs them on every
change. The same tests check that `TARGETS`, `fuzz/fuzz_targets/` and the seed
directories agree.

For `smelt_loop`, `engine_turns` and `claude_code`, tests also replay saved
scenarios in filename order and then in reverse order in the same process.
They compare UI state after each operation and the final render, or normalized
engine events, and report the first differing step. This checks replay stability,
not whether two sessions generate the same inputs.

A `transcript_ops` seed can require an outcome from its last operation.
`"expect": {"Agreement": "iw"}` requires `yiw` and `viw` to copy the same text.
`"expect": "Reselected"` requires `gv` to restore a Visual selection. A skipped
operation or a different motion fails the expectation.

## `fuzz_tool`

```sh
cargo run --release --manifest-path fuzz/Cargo.toml --features scenario-tools --bin fuzz_tool -- <command>
```

| command                                 | what                                                           |
| --------------------------------------- | -------------------------------------------------------------- |
| `list`                                  | every target name                                              |
| `decode <target> <artifact>`            | raw libFuzzer bytes to pretty JSON                             |
| `replay <target> <case.json>`           | run in-process; on failure the last line is `fingerprint: ...` |
| `replay smelt_loop <case.json> --trace` | also print prompt and transcript state after each op           |
| `shrink <target> <in.json> <out.json>`  | structural shrink that keeps the fingerprint                   |
| `play <case.json>`                      | step through a `smelt_loop` scenario visually                  |

## Where data lives

Corpora, artifacts and coverage history are shared by every worktree of a clone,
under `$XDG_CACHE_HOME/smelt/fuzz/<repository>-<hash>/` (or `SMELT_FUZZ_HOME`).
Each session gets a private `TMPDIR`, preferably on `/dev/shm`, holding
per-input scratch files and libFuzzer's fork and merge directories. For paths
that libFuzzer cannot pass through a shell literally, the wrapper creates
private symlinks there. The directory is removed when the session ends.
Coverage reports retain summaries and logs, not raw profiling data.
Builds go to `<cargo target dir>/smelt-fuzz/<mode>/`, one directory per
sanitizer and one for coverage.

## CI

- Every change: fuzz crate formatting and clippy, and the in-process seed replay.
- Nightly: build every target under AddressSanitizer, then fuzz each for a minute.
