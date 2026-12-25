# Copilot autocomplete in notebook code cells

Branch: `notebook-copilot`. Based on Suzuri 0.9.0 (`be7fddaf78`).
The code is the single commit titled "Request edit predictions in notebook code cells".

Status: applied, not yet compiled or tested. The machine lacks CMake, which
`wasmtime-c-api-impl` needs to build.

## Why it is needed

A notebook cell is an `Editor` created without a project, because its buffer is not a
project file and must not get the project's diffs, breakpoints or language servers.
Suzuri attaches Copilot only to editors that have a project, so cells never got it.
The change gives a cell a project that is used for predictions and nothing else.

## What changed

| File | Change |
| --- | --- |
| `crates/editor/src/editor.rs` | New `Editor` field `edit_prediction_project`, `None` by default. |
| `crates/editor/src/edit_prediction.rs` | `set_edit_prediction_project`, and `edit_prediction_project()`, which returns the editor's own project or else the new field. |
| `crates/zed/src/zed/edit_prediction_registry.rs` | `assign_edit_prediction_provider` calls `edit_prediction_project()` instead of `project()` for Copilot and for Zed's own predictions. One new test. |
| `crates/repl/src/notebook/cell.rs` | `Cell::load` and `CodeCell::new` take the project. A code cell stores it, or turns predictions off when given `None`. |
| `crates/repl/src/notebook/notebook_ui.rs` | `NotebookEditor::edit_prediction_project` returns `None` when `disable_ai` or `edit_predictions.disabled_globs` excludes the notebook. Used when a notebook opens and when a code cell is added. Two new tests. |
| `crates/repl/src/notebook/notebook_ui/disk_sync.rs` | `load_cell` passes the project, so cells reloaded from disk keep Copilot. |

## Two details that are easy to break

- The project must be set inside the closure that builds the cell's editor. The provider
  is assigned as soon as that editor exists, so setting it later is too late.
- Any new code that creates a code cell must pass `edit_prediction_project`, or that
  cell silently has no Copilot.

## Limits

- Copilot sees one cell at a time, not the cells before it.
- Markdown cells get no suggestions.
- `disable_ai` and `disabled_globs` are read when a cell is created. Reopen the notebook
  after changing them.

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this commit keeps the change. To put it on a fresh
copy of Suzuri instead, find the commit and cherry-pick it:

```sh
git log --oneline --grep "Request edit predictions in notebook code cells" notebook-copilot
git cherry-pick <commit>
```

On a conflict, use the table above to see what each file needs. Then run:

```sh
cargo test -p repl suzuri_
cargo test -p zed suzuri_copilot_is_assigned_to_notebook_cells
```

If Suzuri or Zed adds its own notebook predictions, drop this change and take theirs.
