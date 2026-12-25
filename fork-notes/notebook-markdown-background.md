# Markdown cells on the notebook's background

Branch: `notebook-markdown-background`. Based on the fork's `main` at `4d7f15aab7`.

Markdown cells used to be drawn on the editor's background, the same color as the inside of
a code cell. They now have no background of their own, so the notebook's shows through and
only code cells stand out as boxes.

## How each state looks

| Markdown cell | Look |
| --- | --- |
| At rest | The notebook's background |
| Selected | The selection color across the whole cell, and the accent line in the gutter |
| Being edited | A box with a border, in the editor's background |
| Empty | The same box, because otherwise nothing would show where the cell is |
| Hidden, or under a collapsed heading | As before: a one-line summary, or the collapsed row |

All colors come from the active theme: `background` for the notebook, `editor.background`
and `border` for the box. How strongly code cells stand out depends on how far apart the
theme puts `background` and `editor.background`.

## What changed

| File | Change |
| --- | --- |
| `crates/repl/src/notebook/cell.rs` | `MarkdownCell::render` picks the background and border, and draws the editor with `EditorElement` in a style with that background. Marked `SUZURI:`. One new test. |
| `crates/editor/src/editor.rs` | `Editor::create_style` is `pub`. Marked `SUZURI:`. |
| `crates/repl/src/notebook/notebook_ui/sections.rs` | The patch behind a heading's chevron, which hides the gutter's line, matches the new background. |

## Details that are easy to break

- An editor paints its own background over whatever is behind it. Changing only the `div`
  around it does nothing.
- Use `create_style`, not `Editor::style`. The latter returns the style the editor was last
  drawn with, so the cell would keep the old colors after a theme change.
- The box's border is always there, transparent at rest. Otherwise the text moves by a
  pixel when editing starts.

## Limits

- With live preview off, a cell at rest was already drawn without a background, by
  upstream's renderer. That is unchanged.
- A frontmatter table inside a Markdown cell still has the editor's background, because
  live preview draws it that way in notes too.

## Tests

`suzuri_markdown_cell_is_boxed_only_while_edited_or_empty` in `cell.rs`:

```sh
cargo test -p repl --lib notebook
```

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this commit keeps the change. For a fresh copy:

```sh
git log --oneline --grep "Draw Markdown cells on the notebook's background"
git cherry-pick <commit>
```
