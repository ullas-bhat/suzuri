# Wide tables in notebooks

Branch: `notebook-wide-tables`. Based on `main` at `cf283f1587`.

A dataframe with many columns used to be squeezed into the width of the notebook. Its
columns now keep the width of their content, and the table scrolls sideways.

## How it works

pandas and polars send a dataframe as HTML. Suzuri turns that into Markdown and draws it
with the `markdown` crate, whose table columns shrink, wrapping their text, until the
table fits. A new style option, `table_viewport`, turns the shrinking off and puts the
table in a box that scrolls both ways. Only notebook and REPL outputs set it, so notes,
the agent panel and Markdown previews are as before.

The box is two elements: a frame that stays in place and holds the scrollbars, and inside
it the part that scrolls. With the scrollbars in the part that scrolls, as in the first
version of this change, they move away with the table. They are added to the frame at the
end of the table, because what is added later is drawn on top, and the shaded rows would
hide them.

The lines and the scrollbars take their colors from the theme's text color. Some themes,
Mac Dark Pro among them, have border and scrollbar colors that can't be told from the
background.

## What changed

| File | Change |
| --- | --- |
| `crates/markdown/src/scrolling_table.rs` | New. `TableViewport`, the frame and the part that scrolls. |
| `crates/markdown/src/markdown.rs` | The option `table_viewport` and its default, `table_scroll_handles`, a block in `MarkdownTag::Table` that uses the new file, the scrollbars and one more `pop_div` at the table's end, the alignment, lines and maximum width in `MarkdownTag::TableCell`, and a test. |
| `crates/repl/src/outputs/markdown.rs` | Sets the option. `is_dataframe` tells a table from other Markdown. |
| `crates/repl/src/outputs/html.rs` | Skips the second separator row of a table with two header rows, and a test. |
| `crates/repl/src/outputs.rs` | `Output::is_dataframe`. |
| `crates/repl/src/notebook/cell.rs` | Sets the maximum width on each output instead of on all of them, and not on dataframes. Two tests. |

Every change is marked with a `SUZURI:` comment, or is a test named `suzuri_...`.

## Behavior worth knowing

- A column is as wide as its content, up to about 60 characters. Longer text wraps.
- A dataframe can use the whole width of the cell. Other outputs stop at
  `repl.max_columns` (128 characters).
- A table is at most `repl.max_lines` (32) lines tall, and scrolls beyond that. At its top
  or bottom, the notebook scrolls on.
- The table scrolls sideways with a trackpad, Shift and a mouse wheel, or its scrollbar.
- Column names line up with their values, with a thicker line below them.
- polars has a second header row with the column types. It is drawn as the first row.
- Tables in Markdown outputs (`IPython.display.Markdown`) behave the same way.
- HTML that needs a web view, such as an xarray dataset, is not drawn this way. See
  `notebook-interactive-outputs.md`.

## How it was tested

```sh
cargo test -p repl
cargo test -p markdown --lib
```

Without full Xcode, the second needs `"runtime_shaders"` added for the run to the features
of `gpui_platform` under `dev-dependencies` in `crates/markdown/Cargo.toml`.

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this change keeps it. To put it on a fresh copy
instead, cherry-pick the commits that `git log --oneline --reverse main --
fork-notes/notebook-wide-tables.md` lists, oldest first.

The likely conflict is in `markdown.rs`, if Zed changes how it draws tables. The block
there ends in `continue` so that Zed's own lines below it stay untouched. If Zed adds an
option that keeps columns from shrinking, set that in `outputs/markdown.rs` and drop ours.
