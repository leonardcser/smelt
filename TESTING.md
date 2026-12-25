# Testing

Test user-visible behavior and real failure modes at the lowest faithful layer.
Use small, deterministic fixtures. Reproduce bugs through the real workflow when
practical; keep the smallest regression. Do not duplicate contracts across layers.

## Checks

Tests need `cargo-nextest`. Pipe Cargo output through `tail -120` with
`set -o pipefail`.

While iterating, test only one target you touched. Several agents often share
one machine, and a full run slows every other run on it.

```bash
cargo nextest run -p smelt-core --lib -E 'test(/<pattern>/)'
```

Test `smelt-tui` and `smelt-agent` together with these features, so they reuse
the workspace build. Swap `--lib` for `--test startup`, `--test storybook_main`
or `--bin smelt`. Run the storybook when changing `transcript_scene`, tool
renderers, or the permission or transcript UI.

```bash
cargo nextest run -p smelt-tui -p smelt-agent \
  --features smelt-tui/harness,smelt-tui/transcript-fixture,tokio/test-util \
  --lib -E 'test(/<pattern>/)'
```

Before you land, run these and the tests for the behavior you changed, including
tests in crates that depend on it. Say which tests you ran.

```bash
rumdl fmt --check
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --features smelt-tui/transcript-bench,smelt-fuzz/scenario-tools -- -D warnings
```

CI runs every check on each pull request and push to `main`. After you land,
watch that run and fix what it finds. Nightly CI also requires 80% line coverage.

Each run writes per-test durations to `target/nextest/default/junit.xml`.
`.config/nextest.toml` starts the slowest tests first; update its list when a
test there gets fast or a new one takes seconds.

## Ownership

- Unit/component tests: parsing, state, buffers and rendering primitives.
- App regressions: topical `app/harness_tests` modules, not harness internals.
- Storybook: appearance and interactions; review snapshot diffs before accepting.
- Subprocess tests: CLI and real terminal behavior, with an independent parser.
- Protocol tests: `smelt-llm`; engine tests cover orchestration/persistence.
- Fuzz seeds: `fuzz/seeds/<target>/<bug-slug>.json`, replayed by
  `cargo nextest run -p smelt-fuzz`; see the [fuzz guide](fuzz/README.md).

## Async tests

Wait for the specific completion or state the test needs. Do not sleep to give
another thread a head start. To test cancellation or ordering, hold the worker
with a gate and assert what happens before releasing it. Use the app clock for
app deadlines; use real time only as a watchdog for work that never completes.

- Wait with `smelt_test_support::wait`. Its watchdog is far longer than work
  takes on a loaded machine; do not pick a shorter one per test.
- Do not assert that something was fast. Hold the slow part with a gate and
  assert that the rest finishes without it.
- Do not wait for a state that the app may leave on its own, such as a spinner.
  Hold what ends it, or wait for the lasting result.
- What the user does goes to other threads: a turn, a rewind, a Lua callback or
  a file load is not done when the key press returns.

### Flaky tests

A flaky test has a cause: a race in the test, or one in the product. Find it
before changing the test, and do not raise a timeout or add a retry instead.

Repeating a test rarely shows a race. Slowing one side of it usually does
(Linux only):

```bash
scripts/slow_threads/run.sh workers -p smelt-agent --test startup -E 'test(<name>)'
scripts/slow_threads/run.sh test -p smelt-agent --test startup -E 'test(<name>)'
```

`workers` delays background threads, `test` the thread of the test itself.
`SLOW_THREADS_US` sets the longest delay, 15000 by default. Nightly CI runs all
tests both ways. To check a fix, run the test this way with `--stress-count 20`.

## Website

After a change to `docs/web` or `docs/docs`, run in `docs/web`:

```bash
bun run lint && bun run build && bun run links
```

## Performance

Keep deterministic resource bounds in normal tests. Keep distinct timing workloads
as explicit optimized benchmarks, not commit/push hooks or shared-CI latency gates.
Retain timeout/deadlock checks; remove settled experiments and duplicate metrics.

See [benchmark commands and resource acceptance](docs/benchmarks.md),
[cross-agent comparisons](https://github.com/leonardcser/harness-resource-bench), and
[documentation recordings](docs/shots/README.md).
