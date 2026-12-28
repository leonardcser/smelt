# Compatibility debt

Compatibility code we intend to remove while smelt is alpha is marked with
`COMPAT(<id>)` and documented here.

## `transcript-columns`

`0.12` stored search text, row estimates and tool names for each transcript
record. Nothing uses them now, but `0.12` sessions that still run share the
database, so new rows fill the columns with empty values. Drop them and the
`transcript_roles` index when a later schema has to rebuild the table.

## `image-label-text`

A saved user message lists where its text shows each image. `0.11` saved only
the label texts, so their places are found again on load. Its prompt source did
not name each image either, so a repeated image takes the label of the first.
`0.12` saves only changed rows, so a resumed session can still contain both
forms. Remove these readers once the previous minor rewrites those rows.

## `summary-prefix-v1`

The text that introduces a compaction summary in model history tells the model
to continue the task. Summaries saved before still start with the earlier
prefix, so it is recognized too. `0.12` leaves old history rows untouched on
save. Remove this check once the previous minor rewrites those summaries.

## `zensical-nav`

The website reads the menu of its docs from `docs/nav.toml`. Releases up to
`0.11` keep theirs in `docs/zensical.toml`. Remove that fallback once the
website no longer publishes their docs.
