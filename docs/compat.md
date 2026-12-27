# Compatibility debt

Compatibility code we intend to remove while smelt is alpha is marked with
`COMPAT(<id>)` and documented here.

## `usage-schema-3`

Schema 4 adds attribution to the usage ledger. Upgrade schema 3 in place so
users keep their saved sessions and totals. Remove the schema 3 upgrade and
its test one minor release after schema 4 ships, when the previous minor
already writes schema 4.

## `transcript-columns`

`0.12` stored search text, row estimates and tool names for each transcript
record. Nothing uses them now, but `0.12` sessions that still run share the
database, so new rows fill the columns with empty values. Drop them and the
`transcript_roles` index when a later schema has to rebuild the table.

## `image-label-text`

A saved user message lists where its text shows each image. `0.11` saved only
the label texts, so their places are found again on load. Its prompt source did
not name each image either, so a repeated image takes the label of the first.
Remove both one minor release after the new form ships.

## `plugins-dir`

`init.lua` is the only Lua entry point of a config directory and of `.smelt/`.
Earlier versions also ran every `plugins/*.lua` on their own. When a
`plugins/` folder still holds Lua files, smelt warns that they no longer load
and points to `lua/` and `require`.

Remove the warning once users have had a few releases to move their plugins.

## `summary-prefix-v1`

The text that introduces a compaction summary in model history tells the model
to continue the task. Summaries saved before still start with the earlier
prefix, so it is recognized too. Remove it one minor release after the new
prefix ships.

## `zensical-nav`

The website reads the menu of its docs from `docs/nav.toml`. Releases up to
`0.11` keep theirs in `docs/zensical.toml`. Remove that fallback once the
website no longer publishes their docs.

## `status-attachable`

A session's status tells in `attachable` whether another terminal can show it.
A session that still runs a smelt from before that was possible does not say,
and smelt asks to restart it. Make the field a plain `bool` and remove the
`outdated` error one minor release after `attachable` ships.

## `feed-page`

An update brings the entries that a UI asked for in `page`, which tells how many come before them. A
session of `0.12` calls it `earlier` and does not tell. It also only has pages of what comes before
an entry, so a UI goes to another place in its transcript, or to a search match, page by page.
Remove the alias and `goes_to_places`, and make the page say why it has no entries, one minor
release after `0.13` ships.

## `act-session`

A UI names the session with each action it sends. A session of `0.12` takes no action
without it. Drop the field one minor release after `0.13` ships.

## `turn-queues`

A session tells in the `turn` part of its updates which input would wait in the queue, so a UI shows a
message where it lands before the session answers. A session of `0.12` does not tell, so the UI takes
it that everything waits while the session works. Make `queues` a plain value one minor release after
`0.13` ships.
