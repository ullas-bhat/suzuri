# Restoring notebooks after a restart or a force quit

Branch: `notebook-session-restore`. Based on the fork's `main` at `cf283f1587`.

Suzuri already reopened ordinary files with their unsaved edits. Notebooks were left out:
their tabs were gone after a restart, and after a force quit so was everything unsaved.
Now an open notebook comes back in its place with:

- its cells as they were, including added, deleted, moved and edited ones, shown as unsaved
- its outputs, execution numbers, run groups and chosen kernel
- the selected cell, the scroll position, collapsed sections and hidden cells

The notebook's file is never written by this. Python itself does not come back: variables
are gone until the cells are run again.

## Where it is stored

In the app's own database, next to the unsaved edits of ordinary files, in two tables:
`notebook_sessions` and `notebook_session_outputs`. Nothing is put in the project folder,
so there is nothing to keep out of Git.

## What changed

| File | Change |
| --- | --- |
| `crates/repl/src/notebook/notebook_ui/session_restore.rs` | New. All of the logic, the tables and the tests. |
| `crates/repl/src/notebook/notebook_ui.rs` | Marked `SUZURI:`: the module, its `init`, the `session` field, and one call each in `new` and `render`. |
| `crates/repl/src/notebook/notebook_ui/disk_sync.rs` | `file_changed_while_closed`, which makes a restored notebook report a conflict when its file changed meanwhile. |
| `crates/repl/src/notebook/notebook_ui/sections.rs` | `closed_cells` and `close_cells`, to store and restore collapsed sections and hidden cells. |
| `crates/repl/src/notebook/cell.rs` | `outputs_revision`, and a way to get a cell without copying its outputs. |
| `crates/repl/src/kernels/native_kernel.rs` | Sets `JPY_PARENT_PID`, so that Python exits when Suzuri is force quit. It used to keep running. |
| `crates/workspace/src/workspace.rs` | One marked block in `new_local`: opening a folder together with a file in it (`suzuri folder folder/file`) now finds the folder's saved session. Before, it replaced that session and deleted its unsaved edits, for ordinary files too. |
| `crates/repl/Cargo.toml` | Depends on `db` and `suzuri_recovery`. |

## Details that are easy to break

- Changes are stored at most once a second, and at once when the window loses the focus.
  macOS gives no notice of a force quit, but opening its Force Quit window takes the focus.
  Only an app that is frozen, or killed while typing, can lose the last second or so.
- Every change to a code cell's `outputs` must raise `outputs_revision`. Otherwise the
  change is not stored.
- Outputs are stored per cell and only when they changed. A Plotly figure is megabytes,
  which typing must not write again every second.
- Quitting normally no longer asks about unsaved notebooks, as for ordinary files, because
  they come back. Closing a tab still asks. `"session": {"restore_unsaved_buffers": false}`
  turns the restoring of edits off and brings the question back.

## Limits

- The text cursor inside a cell and the undo history are not restored.
- PDF and canvas tabs still do not come back.
- `JPY_PARENT_PID` is understood by Python's ipykernel. Kernels for other languages may
  still outlive a force quit.

## Tests

```sh
cargo test -p repl --lib session_restore
```

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this commit keeps the change. For a fresh copy:

```sh
git log --oneline --grep "Restore notebooks with their unsaved changes"
git cherry-pick <commit>
```
