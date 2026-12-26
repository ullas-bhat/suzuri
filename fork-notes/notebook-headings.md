# Notebook headings: outline, collapsing, running a section, hiding a cell

Branch: `notebook-headings`. Based on the fork's `main` at `e53aa52448`, which is Suzuri
0.9.0 plus the Copilot change (`notebook-copilot.md`). The Jupyter keys and execute groups
were merged in later, and this works with or without them.

A section is the cells under a Markdown heading, up to the next heading of the same or a
higher level, so it includes subheadings.

## What it does

| Feature | How to use it |
| --- | --- |
| Outline panel | Open it as for any file (`cmd-shift-b`). Click a heading to go to its cell, or use its run button. With the keyboard: up, down, enter, and escape to return to the notebook. |
| Heading search | `cmd-shift-o` (`ctrl-shift-o` on Linux and Windows). |
| Collapse and expand | The chevron beside a heading, or left and right while a cell is selected but not being edited, as in VS Code. Left from inside a section collapses that section; again collapses the one around it. |
| Run a section | The run button that shows on hover, the one beside "N cells hidden", the outline's, or `notebook: run section` in the command palette. Hidden cells run and stay hidden. |
| Hide one cell | The eye button that shows on hover at the cell's right, or `cmd-k cmd-c` (`ctrl-k ctrl-c`) while it is selected but not being edited. The cell and its outputs shrink to one line. Click the line, use the shortcut again, or edit the cell to show it. |

A collapsed heading shows how many cells it hides, and whether one is running or failed.

## What changed

New files, which hold nearly all of the logic:

| File | Contents |
| --- | --- |
| `crates/repl/src/notebook/notebook_ui/sections.rs` | Finds headings, works out sections, collapses, runs and moves them, and draws the controls. It also hides single cells, which the code calls folding to keep it apart from cells hidden by a section. The four actions and most of the tests are here. |
| `crates/repl/src/notebook/notebook_ui/heading_outline.rs` | The view shown in the outline panel and the search popup. |

Hooks in existing files, all marked `SUZURI:`:

| File | Change |
| --- | --- |
| `crates/repl/src/notebook/notebook_ui.rs` | The two modules, three fields, the listeners in `render`, and `ItemOutline` in `act_as_type`. `render` calls `sync_sections` first. `cell_list` draws nothing for a hidden cell and one line for a folded one, and adds the controls to the others. `select_next`, `select_previous`, `select_last` and `advance_in_command_mode` skip hidden cells. `move_cell_up` and `move_cell_down` move a collapsed section whole. |
| `crates/repl/src/notebook/cell.rs` | `CodeCell::has_error`. |
| `crates/repl/Cargo.toml` | `outline` and `pulldown-cmark`. |
| `crates/outline/src/outline.rs` | `ItemOutline`, a view an item can offer to the outline panel. |
| `crates/outline_panel/src/outline_panel.rs` | The panel shows the active item's `ItemOutline`, if it has one, in place of its own list, and focuses it when opened. |
| `assets/keymaps/default-{macos,linux,windows}.json` | Left, right, the heading search and hiding a cell, in the notebook's command mode. |

## Details that are easy to break

- The selected cell is never hidden. `sync_sections` expands whatever hides it, so new
  code can select any cell without checking. Code that steps through cells should use
  `visible_cell_from`, or it will expand sections as it goes.
- In `render`, `sync_sections` runs after `notebook_mode` is set, because a hidden cell
  opens when the mode is edit.
- Collapsing must not touch `cell_order` or `cell_map`. Saving, Run All and undo use them.
- The outline panel must not hold a strong handle to the notebook. That would keep a
  closed notebook's kernel running.

## Limits

- Collapsed sections and hidden cells are not saved in the notebook file. They come back
  with the tab after a restart (`notebook-session-restore.md`), but not after closing it.
- Deleting a collapsed heading deletes only the heading. Its cells stay.
- A cell with several headings collapses as one, by its highest heading. The outline
  lists each of them, and choosing one goes to the top of the cell.
- A cell hidden by itself does not show which run groups it is in.
- Headings written as HTML (`<h1>`) are not recognised.

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this work keeps it. To put it on a fresh copy,
apply the Copilot change first, then cherry-pick this branch's commits, oldest first:

```sh
git log --oneline --reverse --first-parent --no-merges e53aa52448..notebook-headings
```

On a conflict, copy the two new files over as they are and redo the hooks from the table.
Then run:

```sh
cargo test -p repl --lib notebook
cargo test -p outline -p outline_panel --lib
```

If Suzuri or Zed adds its own notebook outline or folding, prefer theirs and drop the
matching part of this.
