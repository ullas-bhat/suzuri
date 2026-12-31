# Escape closes a suggestion before leaving the cell

Branches: `notebook-escape`, based on the fork's `main` at `0ce86cede7`, and
`notebook-escape-delay`, based on `bc7aac236e`. The code is two commits, oldest first:
"Keep the notebook cell when Escape dismisses a suggestion" and "Stop a dismissed Copilot
suggestion from coming back".

## What it does

While editing a notebook cell, Escape closes whatever is showing in the cell and you stay
in the cell. When nothing is showing, Escape leaves the cell, as before. This covers Copilot
suggestions, hovers, the parameters shown while typing a call, and the right-click menu.
The completions list, the quick fixes menu and the rename box already worked this way.

A snippet counts too: while Tab still jumps between its placeholders, the first Escape ends
the snippet. Escape does the same in ordinary files.

## Why it was needed

In a cell, the keymaps bind Escape to `notebook::EnterCommandMode`, so the editor's own
Escape handling, which closes popups one press at a time, never ran. Leaving the cell took
the focus away, and that is what made the suggestion disappear.

It also disappeared late. An editor that loses the focus clears its suggestion only after
the frame is drawn, and does not ask for a new frame, so the suggestion stayed on screen
until something else redrew the window.

A second delay applied to ordinary files too. While you type along with a suggestion,
Copilot is already asked for a newer one. Its answer could arrive just after Escape and
show the suggestion again. Escape now drops that request as well.

## What changed

| File | Change |
| --- | --- |
| `crates/repl/src/notebook/notebook_ui/cell_commands.rs` | `dismiss_cell_popups`, which asks the cell's editor to close what is showing, and a test with a fake Copilot. |
| `crates/repl/src/notebook/notebook_ui.rs` | One hunk marked `SUZURI:` in `handle_enter_command_mode`, which stops there if something was closed. |
| `crates/repl/src/notebook/notebook_ui/cell_history.rs` | `selected_cell_editor` is `pub(super)`. |
| `crates/repl/src/notebook/notebook_ui/language_server.rs` | The test of a call's parameters also checks Escape. |
| `crates/copilot/src/copilot_edit_prediction_delegate.rs` | One hunk marked `SUZURI:` in `discard`, which drops the pending request, and its test `suzuri_dismissed_suggestion_does_not_return`. |
| `crates/repl/Cargo.toml`, `Cargo.lock` | `edit_prediction_types`, for the test only. |

The keymaps did not change. A binding for each popup would have to be repeated in three
files, and some popups, such as hovers, have no key context to bind to.

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this commit keeps the change. For a fresh copy:

```sh
git log --oneline --grep "Escape dismisses a suggestion" --grep "suggestion from coming back" notebook-escape-delay
git cherry-pick <first commit> <second commit>
```

It needs the notebook changes in `notebook-copilot.md`, `notebook-keybindings.md` and
`notebook-python-lsp.md`. Then run:

```sh
cargo test -p repl -p markdown --lib --features gpui_platform/runtime_shaders notebook
cargo test -p copilot -p markdown --lib --features gpui_platform/runtime_shaders copilot
```
