# Python language support in notebook code cells

Branch: `notebook-python-lsp`. Based on `main` at `8c24a87f5b`, which has the notebook
Copilot, Jupyter keys and execute group changes.

Status: see "What was checked" below.

Code cells get completions (including the ones that add an import), hover, function
parameters while typing a call, go to definition and highlights of the symbol under the cursor. All of them work across cells:
a function defined in one cell is known in the others.

## Why it is needed

Each cell is an editor of its own, and its buffer has no file. Suzuri only tells language
servers about files, so the Python server never heard of the cells. Giving each cell to
the server separately would not help, because every cell would be a separate program.

## How it works

The code cells are joined, in order, into one hidden Python document. The project's
language servers open it as `<notebook>.ipynb.<number>.py`, beside the notebook. It is
never written to disk.

Each cell takes up whole lines in that document and no line changes length, so moving
between a cell and the document only means adding or subtracting a number of rows. Each
cell's editor gets a provider that translates requests and answers this way.

## What changed

| File | Change |
| --- | --- |
| `crates/repl/src/notebook/notebook_ui/language_server.rs` | New file with all the logic and its tests. |
| `crates/repl/src/notebook/notebook_ui.rs` | `mod language_server`, the `cells_document` field, and one `init_language_server` call in `new`. |
| `crates/editor/src/editor.rs` | New method `Addon::open_definition`, which does nothing by default. |
| `crates/editor/src/editor.rs`, `signature_help.rs` | New method `SemanticsProvider::signature_help`, so that a cell, which has no project, can ask for a function's parameters. |
| `crates/editor/src/element.rs` | `layout_signature_help` may place the popup anywhere in the window for a cell. Inside a one-line cell it would cover the completions list. |
| `assets/settings/default.json` | `auto_signature_help` is on by default, for `.py` files and all other languages too. |
| `crates/editor/src/navigation.rs` | `navigate_to_hover_links` offers the first definition to the editor's addons before opening it. Without this, a definition in another cell opens in a new tab. |
| `assets/keymaps/default-*.json` | Enter accepts a suggestion and Escape closes the list, in all three files. |
| `crates/repl/src/notebook/notebook_ui/cell_commands.rs` | Three functions made `pub(super)`, for a test in `language_server.rs`, and a test of those two keys. |
| `crates/repl/Cargo.toml`, `Cargo.lock` | The `lsp` dependency. |

## Details that are easy to break

- **The text sent to the server keeps every line's length.** Lines that only IPython
  understands (`%magic`, `!command`, `?help`) are commented out by replacing characters,
  never by adding any. Cells such as `%%bash` become blank lines.
- **The hidden document's file has a made-up entry id.** Without one, the project cannot
  find the open document by its path, and tries to load a file that does not exist when a
  definition is in another cell.
- **Each cell's translated text is kept, with the version of the cell it came from.** Every
  request brings the document up to date first, and this lets it skip unchanged cells. Code
  that changes which cells are in the document, or their order, must set `cells_changed`.
- **The hidden document is read-only.** This stops it counting as an unsaved file.
- **Problems reported for the hidden document are cleared as they arrive.** Otherwise the
  project's problem list shows a file that does not exist.
- **Changes to the cells are noticed through `cx.observe_self`.** Code that adds, removes
  or moves cells must call `cx.notify()`, which all of it does now.
- **A definition can be in a hidden cell or a collapsed section** (see
  `notebook-headings.md`). `open_definition` calls `sync_sections` to open it, and always
  scrolls, because the list does not know the height of a hidden cell.
- **The two suggestion keys must come after the `NotebookEditor > Editor` block** in each
  keymap. That block binds Enter and Escape for cells, and the later binding wins.
- **The Python environment belongs to the whole project.** Suzuri picks one when a Python
  file is first shown, which never happens for a notebook. The notebook therefore picks
  the kernel's environment, but only if nothing else has picked one. It never replaces a
  choice made elsewhere.

## Limits

- Python only, and local projects only (not SSH, WSL or containers).
- Not offered in cells: error underlines, rename, find all references and inlay hints.
- "Go back" does not return to the previous cell after a jump between cells.
- When a name is defined in several cells, the jump goes to the last one above the cursor,
  even if the cells were run in another order.
- `x = !command` and `x = %magic` are not hidden from the server.
- If the project already uses a different environment from the kernel, completions come
  from the project's one. Change it with the toolchain selector.

## What was checked

On 2026-12-25:

- The new tests (`language_server.rs`), all 129 `repl` tests and all 1279
  `editor` tests pass. Clippy is clean for `repl` and `editor`.
- The installed basedpyright was given a made-up `.ipynb.42.py` path outside the app. It
  returned definitions, hover text, completions and automatic imports.
- Ullas confirmed in the running app that the language server answers in cells. They found
  that Enter did not accept a suggestion, which is fixed.
- Choosing the kernel's environment has no automated test.

To try it by hand, open `fork-notes/notebook-python-lsp-sample` as a folder in the app,
then `sample.ipynb`. It covers a definition in another cell, a definition in another file,
a `%magic` line and a `%%bash` cell.

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this change keeps it. To put it on a fresh copy of
Suzuri instead, find the commits and cherry-pick them, oldest first:

```sh
git log --oneline --reverse --first-parent --no-merges 8c24a87f5b..notebook-python-lsp
git cherry-pick <first commit> <next commit>
```

On a conflict, use the table above to see what each file needs. If a provider trait in
`editor` has gained or lost a method, only `language_server.rs` needs to follow. Then run:

```sh
cargo test -p repl --lib suzuri_
```

If Suzuri or Zed adds its own language support for notebooks, drop this change and take
theirs.
