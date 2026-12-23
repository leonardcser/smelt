# Benchmarks

`cargo xtask bench` runs every performance workload. Run it without arguments
for the list of suites, or with `--help` after a suite for its options.

```bash
cargo xtask bench all --out base.jsonl            # every in-process suite
cargo xtask bench all --out new.jsonl --only diff,search
cargo xtask bench compare base.jsonl new.jsonl
cargo xtask bench live --binary target/dist/smelt # the whole program
```

Two kinds of workload answer different questions:

- **In-process suites** time the work inside a frame, a key or a query. They
  build isolated fixtures and call the code that production calls, without the
  test harness's layout checks.
- **`live`** runs a smelt binary in a real terminal, and headless, against a
  local model. It measures what users notice: CPU while idle, waiting and
  streaming, how evenly text appears, how soon a key or a file shows, memory,
  startup and quit. It runs any binary, so it also compares releases.

Start with `live` to find what matters, then use an in-process suite to work on
it. A faster suite that does not move `live` is rarely worth more code.

## Getting reliable numbers

- Use an idle machine with a fixed clock. `--jobs N` runs workloads at once,
  each pinned to two cores of its own from core 2 up; keep `N` below half the
  cores minus one.
- Repeat a run and compare it with itself first. That difference is the noise.
  `compare` knows only the noise inside each run: other work on the machine
  during one of them shows up as a change.
- `compare` reports a change only when the 99% interval of the median excludes
  zero and the change is at least 3%. Metrics with fewer than five samples are
  listed as unclear; run them again instead of reading them.
- `compare` reads medians. When samples form two groups, as `held_jk` in `diff`
  does, the median can jump between them; read the mean and the samples too.
- Compare binaries built the same way. Linux x86-64 releases use
  profile-guided optimization, so an ordinary `dist` build of the same source
  is larger and starts slower.
- Suites build with the `bench-cpu` profile: release code with line tables, so
  `perf` and `samply` explain the code that was timed.
- Never measure a live sessions root. Copy one with SQLite's online backup API.
- Put `TMPDIR` under `~/tmp` for fixtures of 50 MiB and larger, so they do not
  fill `/tmp`.

To measure on a machine without a toolchain, build a bundle and copy it:

```bash
cargo xtask bench bundle ~/tmp/bundle
rsync -a ~/tmp/bundle/ HOST:bundle/
ssh HOST 'cd bundle && SMELT_BENCH_BUNDLE=$PWD ./xtask bench all --out new.jsonl --jobs 5'
```

`diff_interaction_benchmark` and `file_finder_benchmark` read smelt's own Rust
files from the checkout that built them, so copy `crates/` to the same path too.
Build on HOST instead when it has a toolchain.

Do not copy files into the directory of a binary while `live` measures it: smelt
watches that directory for upgrades.

## Results

Workloads report through `smelt_test_support::bench::record`. Each metric prints
one line and, with `--out` or `SMELT_BENCH_OUT=FILE`, appends one JSON line with
its statistics and samples. Lower is better for every metric. `bench all` starts
the file with the commit, machine, kernel and load.

`process/<test>` holds the peak memory and CPU of a whole workload with its
fixtures. Compare those only with the same workload.

`smelt --bench` and the suites' perf rows come from `smelt_perf` spans. A span's
`total` includes the spans inside it; `self` leaves them out, so only `self` adds
up. Counts, totals and maxima cover every sample, percentiles the latest 1,024.

## Live

```bash
cargo xtask bench live --binary PATH [--label NAME] [--seconds N] [--jobs N] [--spans] [SCENARIO...]
```

`--spans` also prints where smelt spent its time over the whole run, from its own
spans.

To compare two builds, copy both binaries the same way at the same time. How a
copy sits in the page cache moves headless CPU by 5% and peak memory by 10%. A
second copy of one build shows how much of a difference is noise.

| Metric                               | Meaning                                                             |
| ------------------------------------ | ------------------------------------------------------------------- |
| `cpu`                                | CPU milliseconds per second of wall time, over every thread         |
| `wakeups`                            | Times any thread was scheduled, per second                          |
| `frames`, `frame_interval`           | Terminal frames and the time between them                           |
| `frame_bytes`, `terminal_bytes`      | What the terminal has to parse                                      |
| `text_lag`                           | From the model sending a word to the word on screen                 |
| `text_gap`                           | Longest waits between frames that show new text                     |
| `text_unevenness`, `sent_unevenness` | Variation of words per 200 ms on screen, and as the model sent them |
| `row_flashes`                        | Rows that changed and changed back within three frames              |
| `key_echo`, `wheel_to_frame`         | From input to the frame that shows it                               |
| `text`, `color`                      | From opening a file to its text, and to its syntax colors           |
| `memory_heap`, `memory_file`         | Private and file-backed proportional memory                         |

A smooth stream has `text_unevenness` well below `sent_unevenness` with a low
`text_lag`: smelt hides the bursts of the model without holding text back.

The `editor-*` and `viewer-scroll` scenarios open generated Rust files with
`/open` and `/edit`: a small one of 500 lines, and one of 80,000 lines just below
the 2 MiB editing limit.

The `program-*` scenarios run programs on a page of their own with `/shell`. Most
print a file as fast as smelt reads it, which `run` and `run_per_mib` time to the
exit status on screen, and then scroll the output that is left. `program-endless`
and `program-browse` also time `browse`, from the key to the output as text, and
`resume`, from the key back to the program.

## Transcript suites

`cargo xtask bench transcript` runs one suite with `--suite NAME`. The default
runs layout, navigation, and tall-write fixtures; the flags below add suites.

```bash
cargo xtask bench transcript --suite layout --runs 5
cargo xtask bench transcript --suite stream --stream-workload bash --runs 5
cargo xtask bench transcript --suite ui
cargo xtask bench transcript --suite resume-dialog
cargo xtask bench transcript --suite history-search --runs 5
```

`ui` measures idle, typing, streaming and scrolling frames, plus opening a
30- or 10,000-item picker, moving to the next item, wrapping to the last item
and typing the first filter key, with allocations per frame. `SMELT_UI_BENCH_SAMPLES`
defaults to 1000 frames, capped at 100 for each picker operation.

`history-search` measures Ctrl-R to the first visible result and each key in
`rare`, including a match beyond the initial 500 rows. The first run builds the
search index; later runs reopen it. `SMELT_HISTORY_BENCH_ENTRIES` sets the
number of newer prompts (default 10000).

`resume-dialog` measures Enter on `/resume` to the visible list, reopening it,
and Enter on the selected session to the rendered transcript tail after the
session switch. `SMELT_RESUME_BENCH_SESSIONS` sets the total session count
(default 1024), `SMELT_RESUME_BENCH_LOCAL` the number in this workspace
(default 1), and `SMELT_RESUME_BENCH_PREVIEW_BYTES` the selected conversation's
size (default 5 MiB). Fixture creation is outside the timings.

## Layout, navigation, and scroll pills

```bash
cargo xtask bench transcript --runs 5
cargo xtask bench transcript --runs 10 --workloads mixed_10mib
cargo xtask bench transcript --runs 1 --workloads mixed_50mib --skip-nav
cargo xtask bench transcript --runs 5 --workloads markdown_4mib,tool_output_4mib
```

Reports per-workload projection and cache timings, structural counters (layout
compilation, exact height measurement, visible materialization), and unless
`--skip-nav`, app-level timings for `/` search, Ctrl-D, Ctrl-U, `gg`, `G`, and
real mouse clicks on the previous-user and bottom scroll pills over a
4,000-turn, 28,117-row fixture.

The pill and navigation paths reject full-session reads, full block-buffer
renders, complete height-index rebuilds, more than 128 exactified nodes, and more
than 1,024 materialized rows.

## Session-size scaling

```bash
cargo xtask bench transcript --scaling
cargo xtask bench transcript --scaling --scaling-blocks 2000,32000 --runs 48
cargo xtask bench transcript --scaling --scaling-unsaved
```

Sweeps transcript block count (default `2000,8000,32000`) and reports the median
cost of interactions that should not depend on session size, plus the fitted
exponent between the smallest and largest session (about 0 is constant, about 1
is linear). The session is saved every 256 blocks, so durable blocks outside the
record window leave memory as they do in the app; it also reports on-disk bytes
and each save duration. `--scaling-unsaved` never saves, which keeps every block
in memory. `keys` takes the same options.
`SMELT_TRANSCRIPT_SCALING_PERF=1` prints the top perf spans per operation.

Operations: `prompt_key`, `idle_frame`, `gg_then_G`, `ctrl_d`, `fold_mid`,
`resize_width`, `search_key` (one incremental search keystroke), `append_block`,
`inspector_session_toggle` and `inspector_timing_toggle` (open and close the
F3 and F12 inspector tabs), `inspector_session_tick` and
`inspector_timing_tick` (one timer repaint with the tab open), `stream_delta`,
and `spinner_frame`.

Expected: every operation under 1 ms at 32,000 blocks with an exponent of 0.25 or
less. Unsaved `search_key` is the one linear term (one scan over the
blocks in memory per keystroke, about 3 ms at 32,000 blocks).

## Tall expanded `write_file` and diffs

```bash
cargo xtask bench transcript --runs 5 --tall-write-only --tall-write-lines 20000
cargo xtask bench transcript --runs 5 --tall-diff-only --tall-diff-lines 20000
```

Expands a completed `write_file` with a real Enter and scrolls 12 wheel frames at
the top, middle, and 90 percent depth. Deep scrolls must cost the same as
shallow ones: each frame rejects full renders and index rebuilds, more than 3,072
materialized rows, 128 or more replayed prefix source lines, and more than 256
highlighted source lines.

## Streaming

```bash
cargo xtask bench transcript --runs 5 --stream-only \
  --stream-workload bash --stream-scheduled --stream-history 5 \
  --stream-chunks 512 --stream-bytes 65536

cargo xtask bench transcript --runs 1 --stream-only \
  --stream-workload explore-group --stream-scheduled \
  --stream-parallel-tools 8 --stream-chunks 16 --stream-bytes 1048576

# Autonomous frames after a sparse 5 MiB tail stops streaming.
cargo xtask bench transcript --runs 1 --stream-only \
  --stream-workload text --stream-scheduled --stream-resumed-bytes 5242880 \
  --stream-resumed-position tail --stream-chunks 1 --stream-bytes 1 \
  --stream-idle-frames 100

# Large records at persisted extent boundaries.
cargo xtask bench transcript --runs 1 --stream-only \
  --stream-workload text --stream-scheduled --stream-resumed-bytes 1 \
  --stream-resumed-position tail --stream-boundary-record-bytes 524288 \
  --stream-chunks 1 --stream-bytes 1 --stream-idle-frames 20

# Navigation while streaming into a large prior transcript.
cargo xtask bench transcript --runs 5 --stream-only --stream-scroll \
  --stream-workload text --stream-history 10000 \
  --stream-chunks 512 --stream-bytes 16384
```

Workloads: `text`, `bash` (provider tool output), `mixed` (reasoning, text, and
bash in one turn), `exec` (local `!command`), `write-draft` (incremental JSON
draft preview), and `explore-group` (parallel grouped tools). The default mode
redraws after every event as an upper bound; `--stream-scheduled` uses the
production frame scheduler and `--stream-scroll` adds urgent navigation.

Reports dispatch and frame tails, request-to-flush p99, allocations, and perf
rows. Scale response bytes to find work proportional to accumulated output,
chunk count to find per-event amplification, and history to find global scans.

Gates:

- input-to-frame below 16.7 ms p95 and 33 ms p99 while streaming;
- streaming work independent of prior transcript block count;
- a 64 KiB response in 2,048 chunks allocates under 16 MiB in the warmed hot path;
- ordinary streaming frames capped at 60 per second, with first output, final
  output, and interaction frames urgent.

## Submit, persistence, and provider history

```bash
cargo xtask bench transcript --runs 3 --skip-nav \
  --workloads tiny_blocks_1mib --save-request-history 10000

TMPDIR=~/tmp cargo xtask bench transcript --runs 20 \
  --save-request-only --save-request-operations submit_enter \
  --save-request-history 1024 --save-request-heterogeneous

# Replay a copied sessions root through the normal resume and Enter paths.
TMPDIR=~/tmp cargo xtask bench transcript --runs 20 \
  --save-request-fixture ~/tmp/session-fixtures/sessions \
  --save-request-session-id <session-id> \
  --save-request-operations submit_enter

TMPDIR=~/tmp cargo xtask bench transcript --runs 1 --skip-nav \
  --workloads tiny_blocks_1mib --save-request-history 2000 \
  --save-request-item-bytes 8192
```

Measures `submit_enter` (Enter through durable persistence and `StartTurn`),
`submit_first_render`, no-op save, request and history appends, turn completion,
rewind, checkpointed and uncheckpointed provider history loading, and
`engine_request_materialization`. Each sample splits queue wait, `submit_turn`,
commit, `agent:begin_turn`, and project-context preparation, with allocation and
retained-byte counts. Fixture copy and resume are outside the measured interval.

Enter must stay proportional to the appended suffix, not the history length.
Provider request construction is inherently linear in uncheckpointed active
history. Compare peak RSS only across separate invocations, since it is a
process high-water mark.

## Search and resume

```bash
TMPDIR=~/tmp cargo xtask bench transcript --runs 1 --skip-nav \
  --workloads tiny_blocks_1mib --search --search-bytes 52428800

TMPDIR=~/tmp cargo xtask bench transcript --runs 1 --skip-nav \
  --workloads tiny_blocks_1mib --resume --resume-bytes 52428800 --resumed-wheel

# 500 MiB stress target; warmup is disabled automatically.
TMPDIR=~/tmp cargo xtask bench transcript --runs 1 --skip-nav \
  --workloads tiny_blocks_1mib --scale-500mb
```

```bash
# Previous-user jumps (`[u`) from the tail of a resumed session.
cargo xtask bench transcript --suite user-jumps
TMPDIR=~/tmp cargo xtask bench transcript --suite user-jumps \
  --resume-bytes 52428800 --user-jump-count 100000

# Walk every prompt of a copied real session.
TMPDIR=~/tmp cargo xtask bench transcript --suite user-jumps \
  --user-jump-count 100000 --user-jump-fixture ~/tmp/session-fixtures/state \
  --user-jump-session-id <session-id>
```

`user-jumps` saves the fixture, resumes its sparse tail, and times each `[u`
from the key press until the landing settles, including record-window seeks.
Every jump must land on an earlier record (on the generated session, the
previous prompt), with no full-session reads, more than 4,096 materialized
rows, or more than two record-slice reads. Reports p50, p95, and max per jump.
Expected on the generated session: p95 under 5 ms and max under 25 ms at
50 MiB. A window seek reads whole records, so its cost grows with the size of
the blocks in the window. Real sessions with large tool output pay more to load
and lay out the window they land in; compare them on a copied fixture.

Rare, common, and absent queries are all measured. A search reads the session's
saved text in block order and stops at its limit, so a common word is fast and
an absent one costs a scan of the whole session. A measured search fails unless
it read the saved transcript and returned no more candidates than expected.

## Active transcript memory

```bash
TMPDIR=~/tmp cargo xtask bench transcript --runs 1 --skip-nav \
  --workloads tiny_blocks_1mib --active-memory --active-memory-bytes 52428800
```

Builds an active session in 256-block saves, then measures first render,
Ctrl-D, search, `n`, and a `G` then `gg` round trip across record windows.
Fails if durable blocks outside the window stay in memory, the window grows
with the session, resident blocks pass the record window's byte budget, the
render cache exceeds its budget, search skips the saved transcript, or a
settled window is read again.

Resident blocks are one record window within its 16 MiB budget however large
the session is, so retained memory should not grow between 50 MiB and 500 MiB.

## Startup and shutdown

```bash
cargo test --profile release-fast --test startup \
  interactive_lifecycle_benchmark_suite --no-run

SMELT_LIFECYCLE_BENCH_FIXTURE="$HOME/tmp/session-fixtures/state" \
SMELT_LIFECYCLE_BENCH_SESSION_ID='<session-id>' \
SMELT_LIFECYCLE_BENCH_READY_TEXT='<unique visible tail text>' \
SMELT_LIFECYCLE_BENCH_RUNS=10 \
cargo test --profile release-fast --test startup \
  interactive_lifecycle_benchmark_suite -- --ignored --nocapture
```

Launches Cargo's built executable in a PTY against a fresh copy per run and
reports launch to first frame, launch to visible tail, Ctrl-C to exit, Ctrl-C to
terminal restoration (leaving the alternate screen), and RSS. Timings include
PTY polling, with approximately 1 ms resolution. The profiler is off by default;
set `SMELT_LIFECYCLE_BENCH_PROFILE=1` to enable it for diagnostic runs, not timing
comparisons.
`SMELT_LIFECYCLE_BENCH_TARGET=/absolute/path/to/smelt` selects another binary.
`SMELT_LIFECYCLE_BENCH_FIRST_FRAME_TEXT` and
`SMELT_LIFECYCLE_BENCH_TIMEOUT_SECS` override the first-frame marker and phase
timeout. Resume must stay bounded by the loaded tail, not history length or
database size.

Without a session fixture, set `SMELT_LIFECYCLE_BENCH_READY_TEXT=local/test-model`
to measure startup. Set `SMELT_LIFECYCLE_BENCH_WARM_CACHE=1` to prime smelt's
on-disk caches before each measured launch. This does not control OS disk caches.

### Generated quit scaling

```bash
cargo test --profile release-fast --test startup \
  interactive_quit_scaling_benchmark -- --ignored --nocapture
```

Generates synthetic sessions in an isolated temporary store. It measures three
workloads separately: full logical model context, archived history with four
context items, and archived history with per-turn metadata and context snapshots.
No provider requests or live session data are used. Default sizes are 4,096,
65,536, and 262,144 records, with one warmup plus five measured runs per case.
Results report shutdown and terminal-restoration distributions plus peak RSS.
Compare medians across sizes for each workload. The snapshot workload exposes
resident timeline costs independently of model-context retention.

`SMELT_QUIT_BENCH_SIZES=4096,65536,262144` overrides the strictly increasing positive
sizes. `SMELT_LIFECYCLE_BENCH_RUNS` sets the positive measured run count. The target
binary and profiler variables above also apply. Keep profiler mode and machine
load unchanged when comparing binaries.

## Direct suites

```bash
# Sparse watcher dispatch; must reuse one metadata and one window reader.
cargo xtask bench transcript --suite sparse-watch

# Resumed sparse versus live autonomous frames.
cargo xtask bench transcript --suite sparse-idle
```

## Session storage resource acceptance

Run before landing changes to fork capture, retained archives, or metadata
persistence. These tests check allocation bounds independent of archive bytes and
record count, exact forked and source content, and title-save storage growth.
They are resource contracts, not timing benchmarks. Their larger fixtures
and process-wide allocation samples require isolated processes, so use nextest:

```bash
set -o pipefail
cargo nextest run -p smelt-tui --features harness,transcript-bench \
  --run-ignored ignored-only --test-threads 1 \
  -E 'test(transcript_benchmarks::session_storage_)' 2>&1 | tail -120
```

Smaller core/store ownership, command-size and storage-sharing contracts run in
the standard suite. Do not add these acceptance runs to commit/push hooks.

## Other performance workloads

- `cargo xtask bench diff`: indexed core access, real Git loading, virtualized
  viewer frames, and stage/unstage interaction.
- `cargo xtask bench viewer-search`: incremental viewer search with distant/absent matches.
- `cargo xtask bench paste [--sizes CSV]`: decoder-to-application harness workload
  for bracketed paste, the first frame, an unchanged frame, one key afterwards,
  and submit. Key handling and submission are measured separately from their
  following frames, so edit cost is not confused with projection/render cost.
  Reports per-stage medians from five runs after one warmup per size, with growth
  exponents between sizes. Sizes must be positive and strictly increasing;
  defaults are 65536,262144,1048576 bytes. Does not measure OS reads, polling,
  or channel delivery. The normal test suite guards the allocation cost of
  frames after edits at the end of a large, multi-line prompt. Those edits
  retain the projected prefix and reproject/reflow the changed suffix. Initial
  paste, edits near the start, very long individual lines, and width changes
  can still require work proportional to the affected text. Changed-text
  notifications still copy full prompt snapshots, but unchanged revision checks
  do not. Command registration/removal refreshes cached prompt styling. Filesystem
  references are checked in reparsed text; unchanged prefixes refresh on a full
  parse (for example, resize or explicit invalidation), not by filesystem polling.
- `cargo xtask bench edit [--sizes CSV]`: editing a large text, one keystroke at
  a time. `edit_layer_benchmark` times the shared building blocks below any app
  (text boundary helpers, motions, undo snapshots, buffer sync, window wrap
  layout, vim commands). `prompt_edit_benchmark` times key-to-frame latency in
  the prompt at the start, middle and end, for typing, deletes, undo/redo and
  vim, with bytes allocated per key and undo history size. Defaults are
  100000,1000000,5000000 bytes. `SMELT_PROMPT_BENCH_CASE` filters prompt cases
  by name and `SMELT_PROMPT_BENCH_PROFILE=1` prints their slowest
  `smelt_perf` spans.
- `cargo xtask bench files`: file finder, code search and the file editor.
  `file_editor_benchmark` opens generated Rust files at 75% depth in a 120x40
  terminal. It measures three opens and saves, and 24 inserts, movements,
  newline pastes and undos per fixture. Allocation figures cover the UI thread
  through the first frame after each insert or split. Near the 2 MiB limit it
  varies row width from 8 to 4096 bytes.
  Syntax times measure wall time after the first frame until the visible
  rows are colored. `cold peak` is the longest follow-up frame while coloring.
  Frame timings exclude terminal I/O. Saves include filesystem sync.
  `file_jumps_paint_cached_syntax_on_the_first_frame` checks foreground colors
  on real `G` and `gg` jumps in both modes. Run with `--nocapture` to see
  cold and repeat timings and the number of frames missing syntax.
- `cargo xtask bench file-search --help`: fuzzy ranking over a generated path tree.
- `cargo run --release -p xtask -- bench session-search --help`: saved transcript
  search latency and peak memory over a state directory, including a full-scan miss.
- `cargo run --release -p xtask -- bench store --help`: session store scaling with
  many and very long sessions: saves, resume, searches, fork, delete and size on
  disk. See [Session storage](session-storage.md#scaling).
- [harness-resource-bench](https://github.com/leonardcser/harness-resource-bench):
  reproducible published comparisons with other agents, not a product gate.

Timing targets here are manual acceptance criteria. Compare optimized runs on the
same idle machine with the same fixtures. Remove settled diagnostic experiments
once their lasting assertions have an owner; Git history retains the experiment.
