---
name: fuzz-triage
description: 'Use when the user asks to start, continue, run, or triage Smelt fuzzing. Drives the full fuzz suite continuously: status, minimization, coverage-guided fork allocation, background runs, crash triage, fixes, regression seeds, commits, and relaunch.'
---

# Smelt fuzz triage loop

Use this skill for requests like "start fuzzing", "run the fuzzers", "continue
fuzzing", "triage fuzzing", or any instruction to drive the Smelt fuzz suite
unattended.

The operating model: launch fuzzers in the background, stop responding, wait
for a background-process exit notification, fix exactly one crash, commit it,
relaunch the crashed target, and repeat until the user gives different
instructions.

Do not ask the user what to run. Do not poll, sleep, or schedule wakeups. A
fuzzer exit notification is the wake signal.

`fuzz/README.md` is the source of truth for targets and commands. Read it at the
start of each session; keep this skill about the operating loop.

## Startup

1. **CPU budget.** `getconf _NPROCESSORS_ONLN` is the total fork budget unless
   the user gave another. Reserve one core only if the machine is struggling.
2. **State.** Run `cargo xtask fuzz status`. It lists running campaigns, and per
   target the corpus, committed seeds, artifacts (`N new` means not yet
   triaged), and covered lines with the change since the previous coverage
   snapshot.
3. **Untriaged artifacts first.** Triage and fix every `new` artifact before
   starting campaigns. Do not bury old crashes under new runs.
4. **Coverage signal.** Run `cargo xtask fuzz coverage` when the latest snapshot
   is older than the last few fixes or missing. This is fuzz-corpus coverage,
   not the workspace coverage gate.
5. **Minimization.** Add `--cmin` to a launch only when the corpus is large or
   stale, preflight failed, or coverage plateaued while the corpus kept growing.

## Fork allocation

Give every target at least one fork when possible. Put extra forks on targets
whose covered lines grew since the previous snapshot, on targets with no
snapshot yet, and on app-driving targets (`smelt_loop`, `lua_loop`,
`transcript_*`, `engine_events`), which execute slowly. Give saturated targets
(no growth over two snapshots) one fork. With fewer cores than targets, run the
most valuable subset and rotate the rest after the next fix.

## Launch

Launch each target with the background mode of the shell tool, all in parallel
tool calls, never with `&`:

```sh
mkdir -p /tmp/fuzz-loop
cargo xtask fuzz run <target> --fork <N> > /tmp/fuzz-loop/<target>.log 2>&1
```

Then stop. Do not read logs for progress and do not schedule a wakeup.

## On exit

A campaign exits only on a crash, timeout, OOM, failed corpus preflight,
cancellation, or a tooling failure. Handle one failing target per cycle:

1. Read the end of `/tmp/fuzz-loop/<target>.log`. It names the artifact under
   the shared data directory (`cargo xtask fuzz status` prints that root).
2. A tooling or setup failure is not a product bug: fix it and relaunch; no seed.
3. Otherwise triage:

   ```sh
   cargo xtask fuzz triage <target> <artifact>
   ```

   This writes `<artifact>.json` (decoded) and `<artifact>.min.json` (shrunk with
   the same failure fingerprint) and prints the fingerprint. Debug with
   `fuzz_tool replay <target> <case.json>` (see `fuzz/README.md`); `smelt_loop`
   also has `replay --trace` and `play`. If triage says the input does not fail in-process, the
   failure needs the sanitizer build or depends on timing: replay the raw
   artifact with the fuzz binary it prints. Timeouts cannot be shrunk in-process;
   investigate the decoded JSON.

## Fixing

Diagnose first, fix once.

- Form a concrete root-cause hypothesis before editing.
- Do not suppress the panic, widen invariants, add broad tolerance, or paper over
  the symptom. If the oracle is wrong, fix the oracle and say why.
- Follow `AGENTS.md`: UTF-8 boundaries go through `smelt_text` helpers, attached
  text through `AttachedTextMut`.

## Regression seed

Copy the minimized input to `fuzz/seeds/<target>/<bug-slug>.json` and add
`_about` (what the input does) and `_fix` (what the fix changed) fields. The seed
must fail before the fix and pass after it. Then delete the artifact and its
`.json` and `.min.json` files.

## Verify and commit

Run the checks for the changed files from `AGENTS.md` (and `AGENTS.local.md`
when present). Fuzz-side checks:

```sh
cargo test --release --manifest-path fuzz/Cargo.toml --lib
cargo fmt --manifest-path fuzz/Cargo.toml -- --check
cargo clippy --locked --manifest-path fuzz/Cargo.toml --all-targets --features scenario-tools -- -D warnings
```

One focused commit in the repository's conventional style, such as
`fix(tui): clamp visual anchor after paste`. No co-author lines. Never push,
force-push, or rebase onto a remote unless the user asks.

## Relaunch

Relaunch only the target that crashed, with its previous fork count, then stop
and wait for the next exit notification. Keep healthy campaigns running.
