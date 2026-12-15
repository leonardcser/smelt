---
name: fuzz-tests
description: 'Use when asked to run, resume, or review smelt''s own randomized property tests (cargo xtask fuzz), or to fix the bugs they find.'
---

# smelt fuzz tests

This is part of smelt's test suite. Each target runs smelt code from this
repository in-process with generated inputs and checks it against a reference
model or invariant (see the table in `fuzz/README.md`). Nothing touches the
network, other software, or other systems. The results are bug reports and
readable regression seeds that are fixed in this repository.

Read `fuzz/README.md` for commands and prerequisites. Respect the requested
scope: running, reporting, fixing and committing are separate permissions.

## Run

- Use the current checkout at the intended revision. Never overwrite
  uncommitted changes.
- Check `cargo xtask fuzz status` first so sessions don't overlap.
  Report pending failures, but do not block unrelated targets on them.
- Start `cargo xtask fuzz session [--cpus N] [--duration SECONDS] [targets...]`
  with the user's limits. Let the runner allocate workers and rotate targets.
  Use `tmux` or a job manager so long sessions survive logout. Report the
  revision, job handle and log location. The job reports when it
  exits, so there is no need to poll.

## Review

Check status and the session logs when asked or when the job finishes.
Healthy workers can continue while failures are reviewed. Distinguish setup
failures from failing inputs. Run `cargo xtask fuzz triage <target> <artifact>`
on the matching revision. Group related failures by fingerprint; keep failing
inputs and diagnostic JSON when replay is inconclusive. Report findings before
editing unless fixes were requested.

## Fix when requested

Reproduce first. Fix the root cause, not the symptom. If the oracle is wrong,
explain why and correct it without weakening unrelated checks. Add a readable
`fuzz/seeds/<target>/<bug-slug>.json` with `_about` and `_fix`. Verify it fails
before and passes after the fix. Run the checks in the project instructions.
Leave the active build alone; retry affected targets on the fixed revision in
a separate session. Commit, publish or delete failing inputs only when
authorized.
