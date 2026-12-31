# Suggestions without syntax colors

Branch: `notebook-suggestion-colors`. Based on the fork's `main` at `c878bfc5c8`.
The code is one commit: "Draw suggested code in grey instead of syntax colors".

## What it does

Text that Copilot suggests is always grey (the theme's `predictive` color), so it can be
told apart from the code that is really there. This applies to notebook cells and to
ordinary files, because both use the same editor code.

## Why it was needed

Suggestions are drawn in two ways:

- One that only adds text appears inside the line. It was already grey.
- One that replaces existing text appears in a box next to the line, or as a preview above
  the completions list. It had full syntax colors, and looked like code in the cell.
  Copilot's next edit suggestions are often of this kind.

The green background on added text and the red background on text to be replaced are kept.

No setting changes the colors. `"enable_next_edit_suggestions": false` under
`edit_predictions.copilot` makes the box rarer, and `"mode": "subtle"` under
`edit_predictions` hides suggestions until Alt is held.

## What changed

| File | Change |
| --- | --- |
| `crates/editor/src/edit_prediction.rs` | `suggestion_styled_text` and `suggestion_without_syntax_colors`, in one block marked `SUZURI:`, and one marked line in each of the two places that draw a suggestion: `render_edit_prediction_diff_popover` and the preview for the completions list. |
| `crates/editor/src/edit_prediction_tests.rs` | `suzuri_suggestions_in_a_box_have_no_syntax_colors`. |

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this commit keeps the change. For a fresh copy, find
the commit and cherry-pick it. It does not need any of the notebook changes.

```sh
git log --oneline --grep "Draw suggested code in grey" notebook-suggestion-colors
git cherry-pick <commit>
```

Then run:

```sh
cargo test -p editor -p markdown --lib --features gpui_platform/runtime_shaders edit_prediction
```
