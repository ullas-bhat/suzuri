# Mac Dark Pro themes

Branch: `mac-dark-pro-themes`, from `main` at `a5c0c4052b`.

Bundles two dark themes, **Mac Dark Pro** and **Mac Dark Pro Max**, ported from the VS Code
extension `vinaycodes-io.mac-dark-pro-theme` 1.2.0. The extension is MIT licensed, so it
may be redistributed as long as its notice ships with it.

## Change

| File | Change |
| --- | --- |
| `assets/themes/mac-dark-pro/mac-dark-pro.json` | New: both themes |
| `assets/themes/mac-dark-pro/LICENSE` | New: source and MIT notice |
| `assets/themes/LICENSES` | The same notice, appended; the app's licence page is generated from this file |

No Rust code changes: `load_bundled_themes` picks up every `.json` under `assets/themes/`.
That loader uses strict JSON, so the theme file cannot hold comments. The choices that
need explaining are here instead.

## How the colours were mapped

- The two VS Code themes have identical interface and terminal colours. They differ only
  in syntax colours, and so do the two ports, apart from `hint`, which follows each
  theme's comment grey.
- Mac Dark Pro starts from the port Ullas was already using in `~/.config/suzuri/themes/`,
  with two rules added from the VS Code theme: `tag.component` (React components are blue,
  not the red of HTML tags) and `type.class.inheritance` (base classes in Python).
- `crates/theme_importer` was not used. Its token list is fixed and lacks names this port
  needs, such as `variable.parameter`, `function.builtin` and `type.interface`.
- VS Code has finer, per-language rules than Suzuri. Where they disagree, the general rule
  or the Python one wins.
- `keyword.operator` in Max is the pink of keywords, not the pale blue of operators: the
  grammars use it for words (`and`, `not`, `in`), which the VS Code theme colours pink in
  Python. Symbols such as `+` use `operator`.

## Reapplying after an update

Copy `assets/themes/mac-dark-pro/` back and append its notice to `assets/themes/LICENSES`.
If Suzuri renames theme keys, compare with `assets/themes/one/one.json`.

A theme in `~/.config/suzuri/themes/` replaces a bundled one with the same name. Remove
`mac-dark-pro.json` and `mac-dark-pro-max.json` from there once a build includes these
themes, or later changes to the bundled ones will not show.

## Checked

- 30 interface and terminal colours match the VS Code theme exactly, and every syntax
  colour in each port occurs in its VS Code original.
- Every key is one that Suzuri's theme format defines.
- Not checked: a build with the themes bundled.
