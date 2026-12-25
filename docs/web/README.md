# smelt's website

The homepage, the benchmarks and the docs of every release at
<https://smeltagent.dev>. It is a static [Astro](https://astro.build) site:
every page is HTML after the build, and only the interactive parts of the
homepage run Svelte in the browser.

```bash
bun install
bun run dev      # reloads on every edit, on port 4321
bun run build    # writes dist/, with the search index
bun run preview  # serves dist/; search works only here
bun run links    # checks every link in dist/
bun run lint     # formatting and types
bun run format
```

## Where things are

| Path                    | Holds                                                                |
| ----------------------- | -------------------------------------------------------------------- |
| `../docs/`              | The docs, in Markdown, and their recordings in `assets/`             |
| `../nav.toml`           | The menu of the docs                                                 |
| `src/pages/`            | One file per kind of page                                            |
| `src/home/`             | The homepage. `copy.ts` has its words, `code/` its samples           |
| `src/benchmarks/`       | The charts. `agents.ts` has the numbers                              |
| `src/docs/`             | Reads the versions, the menu and the Markdown                        |
| `src/styles/look.css`   | The colors, each with a light and a dark value, and the shared parts |
| `src/scripts/`          | What runs in the browser without Svelte                              |
| `src/scripts/replay.js` | The player of the [recordings](../shots/README.md)                   |
| `public/`               | Files served as they are, such as `install.sh`                       |

## Versions

The site renders `main` from the working tree and every release from `v0.6.0`
on from its tag, all with the code that is here. So a change of layout reaches
every version, and what `src/docs/markdown.ts` reads must stay enough for the
oldest one. Files of a tag are kept in `.versions/`; delete it after moving a
tag.

`/latest/` is the newest release. Old addresses without a version lead there.
The homepage, `/benchmarks/`, `/about/`, `/how-smelt-works/` and `/changelog/` exist
once, outside the versions. The changelog comes from `main`, without the notes of a
release that has no tag yet.

## Markdown

On top of CommonMark, tables and bare links, pages can use:

- `=== "Title"` for tabs, `!!! warning "Title"` for a note and
  `??? note "Title"` for a folded one, each with its text indented by four
  spaces.
- `--8<-- "file.lua"` in a code block for a file from `docs/shots/plugins` or
  `runtime/lua/smelt/plugins`.
- `<div class="grid cards" markdown>` around a list for a grid of links.
- A `tree` code block for a folder's files, and a `blocks` one for a small
  diagram. Both also read well as plain text, because smelt reads these pages
  too.

````markdown
```tree
~/.config/smelt/
  init.lua    your config
  lua/        your plugins
```

```blocks What the diagram shows
!The one that matters: a note | Another one
A row below both
```
````

A link from `main` to a page that does not exist fails the build.

## "Make it yours" on the homepage

Three recorded sessions in which smelt changes itself. `takes` in
`src/home/copy.ts` lists them, and `src/home/sessions/` holds the recordings.
After a change to smelt's interface, record them again with `bun src/home.ts`
in [`../shots`](../shots/README.md).

## Speed

Nothing may move while a page loads. So a new image or recording needs its size
in the HTML, and the fonts are small enough to travel inside the stylesheet:

```bash
uv run scripts/fonts.py  # after a new font, weight or icon
```

It writes `src/fonts/` and `src/styles/fonts.css`.
