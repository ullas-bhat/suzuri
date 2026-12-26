# Long outputs scroll inside a notebook cell

Branch: `notebook-output-height`. Based on `main` at `cf283f1587`.

A long output, such as a traceback, now has a maximum height and scrolls inside it. Before,
Suzuri drew only the last 32 lines of a text output, and the earlier ones could not be
seen without opening the output in a tab.

## How it works

Text outputs are drawn by a small terminal, which keeps 10,000 lines but draws only its
screen, the last `repl.max_lines` (32). When there are more, a notebook now draws every
line the terminal kept, in a box as tall as the screen was. Only the lines in view are
laid out, so a very long output stays fast.

GPUI scrolls an element and the ones around it at the same time. The box stops a scroll
that moved it from going on to the notebook. At either end the scroll moves nothing in
the box, so it goes on and the notebook moves.

The scrollbar is on a frame around the box, because inside it the bar would move away
with the output.

## What changed

| File | Change |
| --- | --- |
| `crates/repl/src/outputs/output_scroll.rs` | New. All of the logic: the box, which outputs get one, and drawing every line. |
| `crates/repl/src/outputs/plain.rs` | A `scroll` field, `scroll_when_long`, and a block in `render` that uses the new file for long text. |
| `crates/repl/src/outputs.rs` | The `mod` line. |
| `crates/repl/src/notebook/cell.rs` | An `output_scrolls` field on `CodeCell`, one call where outputs are drawn, and a test. |
| `crates/terminal/src/terminal.rs`, `alacritty.rs` | `with_cells_from_line`, which reads lines above the terminal's screen. |

Every change inside one of Suzuri's own files is marked with a `SUZURI:` comment.

## Behavior worth knowing

- The maximum height is the `repl.max_lines` setting, so outputs of up to 32 lines look
  exactly as before.
- Text starts at its end, as before, where a traceback says what went wrong. While a cell
  prints, the box follows the new lines unless you have scrolled up.
- An error's name stays in view above its traceback.
- Dataframes, JSON and Markdown outputs start at the top. A dataframe scrolls in a box of
  its own, described in `notebook-wide-tables.md`. Images and interactive outputs
  are not limited.
- `repl.output_max_height_lines`, off by default, is Zed's own limit on all the outputs of
  a cell together. It still works, around these boxes.
- Results shown inside ordinary code files, outside notebooks, are as before.

## How it was tested

```sh
cargo test -p repl
```

`suzuri_long_outputs_scroll_inside_the_notebook` draws a cell in a scrolling list and
checks a traceback: its height, that every line can be reached, following new lines, and
that the notebook moves only once the output is at an end.

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this change keeps it. To put it on a fresh copy
instead, cherry-pick the commits that `git log --oneline --reverse main --
fork-notes/notebook-output-scrolling.md` lists, oldest first.

Three things it depends on:

- `TerminalOutput::render` in `plain.rs` still works out the height from the lines on the
  terminal's screen. If Zed makes it draw the whole history, keep Zed's version and only
  the box.
- GPUI still runs an element's own scrolling before its `on_scroll` listener. If
  not, the test fails because the notebook moves together with the output.
- `Grid::iter_from` in the `alacritty_terminal` crate starts after the cell it is given.
