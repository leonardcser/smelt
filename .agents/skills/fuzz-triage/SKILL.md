---
name: fuzz-triage
description: 'Use when asked to run, resume, review, or triage smelt fuzz campaigns locally or on a user-specified host.'
---

# smelt fuzz campaigns

Read `fuzz/README.md` for commands and prerequisites. Respect the requested
scope: running, reporting, fixing and committing are separate permissions.

## Run

- Default to the current checkout. For an explicitly requested remote host,
  use SSH and the same commands in a confirmed checkout at the intended
  revision. Follow each host's project instructions. Never assume paths or
  overwrite a dirty checkout.
- Check `cargo xtask fuzz status` there. Avoid overlapping existing runs.
  Report pending failures, but do not block unrelated targets on triage.
- Start `cargo xtask fuzz campaign [--cpus N] [--duration SECONDS] [targets...]`
  with the user's limits. Let the runner allocate workers and rotate targets.
  Use a persistent terminal or job manager for unattended runs. Report the
  host, revision, job handle and log location. Do not poll.

## Review

Check status and the campaign logs when asked or on job completion. Healthy
workers can continue while failures are reviewed. Distinguish setup failures
from failing inputs. Run `cargo xtask fuzz triage <target> <artifact>` on
the matching revision. Group related failures by fingerprint;
keep raw inputs and diagnostic JSON when replay is inconclusive. For remote
runs bring back only the relevant cases and logs. Report findings before
editing unless fixes were requested.

## Fix when requested

Reproduce first. Fix the root cause, not the symptom. If the oracle is wrong,
explain why and correct it without weakening unrelated checks. Add a readable
`fuzz/seeds/<target>/<bug-slug>.json` with `_about` and `_fix`. Verify it fails
before and passes after the fix. Run the checks in the project instructions.
Leave the active build alone; retry affected targets on the fixed revision in
a separate run. Commit, publish or delete artifacts only when authorized.
