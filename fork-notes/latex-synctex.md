# Jumping between LaTeX source and its PDF

Branch: `latex-synctex`. Based on Suzuri 0.9.0 plus the notebook changes
(`15c60a8cbf`), which it does not depend on.
The code is one commit, "Jump between LaTeX source and the previewed PDF".

Building needs CMake. Without full Xcode, building the app also needs
`--features gpui_platform/runtime_shaders`.

## What it does

- **Source to PDF:** with the cursor in a `.tex` file, press Cmd-Shift-V (Ctrl-Shift-V on
  Linux and Windows), or right-click and choose "Show in PDF". Or Cmd-click (Ctrl-click)
  a line, anywhere that is not a link, file path or reference. The PDF scrolls to that
  line and highlights it for a moment. If the PDF is closed, it opens in a split.
- **PDF to source:** Cmd-click (Ctrl-click) a spot in the PDF. The `.tex` file opens at the
  matching line, beside the PDF. Links in the PDF still open as links.

Both work when a paper is split over several files with `\input` or `\include`.

## How it works

TeX, given `-synctex=1`, writes `<name>.synctex.gz` beside the PDF. This file maps source
lines to page positions. Suzuri runs the `synctex` program that comes with TeX Live to
read it: `synctex view` for a line, `synctex edit` for a click.

## What changed

| File | Change |
| --- | --- |
| `crates/typeset_preview/src/synctex.rs` | New. Runs `synctex`, reads its answers, finds the right PDF for a source file, and opens the right pane. Holds most of the feature and its tests. |
| `crates/typeset_preview/src/typeset_preview.rs` | `latex_invocation` passes `-synctex=1`. `compile_document` makes latexmk run again when the PDF has no SyncTeX file. `open_pdf_in_new_split` is split out of `open_pdf_in_split`. `init` registers the new module. |
| `crates/typeset_preview/Cargo.toml` | Depends on `pdf_viewer` and `zed_actions`, plus test dependencies. |
| `crates/pdf_viewer/src/source_sync.rs` | New. `show_area` scrolls to part of a page and highlights it. A Cmd-click emits `PdfViewEvent::SourceRequested`. |
| `crates/pdf_viewer/src/pdf_viewer.rs` | The new event, one field, and calls into `source_sync.rs` from `render`, `reload_document` and `render_page_element`. Two new tests. |
| `crates/pdf_viewer/src/selection.rs` | One line each in `handle_mouse_down` and `handle_mouse_up`. |
| `crates/pdf_viewer/src/search.rs` | `reveal_page_area` is split out of `reveal_search_match`, so both features scroll the same way. |
| `crates/zed_actions/src/lib.rs` | The `ShowInPdf` action. It is here because the editor's right-click menu needs it, and the editor cannot depend on `typeset_preview`. |
| `crates/editor/src/mouse_context_menu.rs` | The "Show in PDF" menu entry. |
| `crates/editor/src/hover_links.rs` | `reveal_clicked_links` runs `ShowInPdf` when a Cmd-click found nothing to open. |
| `assets/keymaps/default-*.json` | The shortcut, for `.tex` and `.latex` files only. |

Changes in Zed's own files carry a `SUZURI:` comment.

## Details that are easy to break

- latexmk does not rerun just because an option changed. A PDF compiled before this
  feature would never get its SyncTeX file, so `compile_document` clears latexmk's saved
  state when that file is missing.
- `synctex` exits with status 0 even when it finds nothing. Only its output tells.
- `synctex` compares paths as text and TeX records the real path. For projects opened
  through a symbolic link, `find_in_pdf` tries both paths and `parse_edit` converts back.
- The viewer can only scroll to a page it has already drawn, so `show_area` stores the
  request and `render` carries it out.

- A Cmd-click past the end of a line does not move the cursor by itself, so the hook in
  `reveal_clicked_links` moves it before running `ShowInPdf`.

## Limits

- LaTeX only. Typst and Quarto previews do not write a SyncTeX file.
- A custom compile command (`latex_engine` set to an external command) needs
  `-synctex=1`, or that tool's equivalent, added by hand.
- With a LaTeX language server, a Cmd-click on a definition itself, such as a `\label`,
  shows the PDF. Zed would have listed the references; "Find All References" still does.
- Jumps are accurate to a line or paragraph, not a word.
- Positions come from the last compile. After an edit they can be off until the PDF
  updates. Saving an `\input` file does not recompile the main document (Suzuri already
  worked this way), so save the main file to update the PDF.
- If the managed TeX Live that Suzuri downloads lacks `synctex`, the first jump installs
  it with `tlmgr`. That path has not been tested.
- Each compile leaves one more file, `<name>.synctex.gz`, beside the PDF.

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this commit keeps the change. To put it on a fresh
copy of Suzuri instead, cherry-pick it:

```sh
git log --oneline --grep "Jump between LaTeX source" latex-synctex
git cherry-pick <commit>
```

On a conflict, use the table above to see what each file needs. Then run:

```sh
cargo test -p typeset_preview --lib
cargo test -p pdf_viewer -p remote_server --lib --features gpui_platform/runtime_shaders -- --test-threads=1
```

The second command names `remote_server` only so that the feature flag is accepted. One
`remote_server` test, `test_remote_telemetry_event_forwarding`, fails there without this
change's involvement: it waits for a telemetry event, and Suzuri turns telemetry off.
Tests run one at a time because two older remote-PDF tests share a folder and can fail
when run side by side. The tests that compile a real paper pass without checking anything
when TeX is not installed.

If Suzuri adds its own SyncTeX support, drop this change and take theirs.
