# Classic Jupyter keys in notebooks

Branch: `notebook-keybindings`. Based on the fork's `main` at `e53aa52448`
(Suzuri 0.9.0 plus Copilot in notebook cells).
The code is two commits, oldest first: "Add classic Jupyter keys to notebooks" and "Test the
default notebook keys" (tests only).

## The keys

They work in command mode: press Escape to leave a cell, Enter to edit it. If a Copilot
suggestion or a popup is showing, the first Escape only closes that; see
`notebook-escape.md`.

| Key | Does | New? |
| --- | --- | --- |
| A, B | Insert a code cell above or below | New commands |
| X, C | Cut or copy the cell | New commands |
| V, Shift-V | Paste the cell below or above | New commands |
| M, Y | Turn the cell into Markdown or code | New commands |
| D D | Delete the cell | Existed on macOS and Linux |
| Z, Shift-Z | Undo or redo a change to the cells | Keys only |
| J, K | Select the next or previous cell | Keys only |
| I I | Interrupt the kernel | Keys only |
| 0 0 | Restart the kernel, without asking first | Keys only |
| Ctrl-Enter | Run the cell; also works while editing it | Keys only |
| Alt-Enter | Run the cell and insert one below; also works while editing | New command |

With Vim mode on, A and I in command mode still mean "edit this cell", because Suzuri's
Vim keymap loads later.

## What changed

| File | Change |
| --- | --- |
| `crates/repl/src/notebook/notebook_ui/cell_commands.rs` | New file with all of the logic, the new actions and their tests. |
| `crates/repl/src/notebook/notebook_ui.rs` | Three small hunks marked `SUZURI:`. They declare the module, register its actions in `render`, and switch to command mode when the notebook itself has the focus. |
| `crates/repl/src/notebook/notebook_ui/disk_sync.rs` | `load_cell` is `pub(super)`, so that the new file can use it. |
| `assets/keymaps/default-macos.json`, `default-linux.json`, `default-windows.json` | One block marked `SUZURI:` after the `NotebookEditor > Editor` block, the same in all three. |

## Details that are easy to break

- The letter keys need `!Editor` in their keymap context. Without it, typing in the
  kernel picker's search box runs notebook commands.
- New cells are built with `load_cell`, which connects a cell's run button and focus to
  the notebook. A cell made another way looks right and does nothing.
- A cell that changes type gets a new id. Undo and the unsaved-changes check compare the
  order of ids, so with the old id neither would notice the change.

## Limits

- Only one cell is selected at a time, so cut, copy and delete act on one cell.
- Not included: R (raw cell), 1 to 6 (heading levels), O (toggle output), L (line
  numbers) and Shift-M (merge).
- Turning a code cell into Markdown drops its output, as Jupyter does. Undo restores it.

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this commit keeps the change. For a fresh copy:

```sh
git log --oneline --grep "classic Jupyter keys to" --grep "default notebook keys" notebook-keybindings
git cherry-pick <first commit> <second commit>
```

It needs `disk_sync::load_cell` and `cell_history::begin_cells_change`, which are
Suzuri's own. On a conflict, use the table above, then run:

```sh
cargo test -p repl --lib notebook
```
