# Short headings at their proper size

Branch: `short-headings`. Based on the fork's `main` at `821f91ce67`.

A heading that was the whole text of a notebook cell or note, with no line break after it,
was drawn as plain text with its `#` showing when it was short: `#` with fewer than 8
characters, `##` with fewer than 7, `###` with fewer than 6, and so on. Every such line is
under ten bytes in all. The bug is not from the fork: Suzuri's live preview has it too.

## Cause

The Markdown grammar (`tree-sitter-md`) requires a line break after a heading. When the
text ends without one, tree-sitter either assumes the missing line break or skips the
heading's text as an error, whichever it scores as cheaper. Under ten bytes, skipping is
cheaper, so the whole syntax tree is an error and live preview finds no heading in it.

Notebook cells show it most, because a cell's last line has no line break and a cell often
holds only a heading.

## What changed

| File | Change |
| --- | --- |
| `crates/markdown_live_preview/src/markdown_live_preview.rs` | When the block tree's root is an error, `extract_markers` uses the trees from the new `parse_unterminated_heading`, which parses a copy of the text with a line break added. The text itself is never changed. |
| `crates/markdown_live_preview/Cargo.toml` | `tree-sitter-md` is now a normal dependency instead of a test-only one. |
| `crates/markdown_live_preview/src/tests.rs` | One new test. |

## Details that are easy to break

- Only a tree whose root is an error is parsed again. Longer texts never get there, so
  they cost nothing extra.
- The inline tree is parsed again too. Without it, bold, code and math inside a short
  heading would not be drawn.
- In the new trees, a node that covers the added line break ends one byte past the text.

## Tests

`test_short_heading_without_a_line_break_is_styled`. On a Mac without Xcode, the shader
feature has to be turned on through a crate that has it:

```sh
cargo test -p markdown_live_preview -p remote_server --lib --features gpui_platform/runtime_shaders heading
```

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this commit keeps the change. For a fresh copy:

```sh
git log --oneline --grep "Draw short headings at their proper size"
git cherry-pick <commit>
```

If the grammar is ever fixed to accept a heading at the end of the text, the test passes
without `parse_unterminated_heading`, and all of this can go.
