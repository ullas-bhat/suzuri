# Git diffs of notebooks, cell by cell

Branch: `notebook-git-diff`. Based on `main` at `a71459899f`.

A changed `.ipynb` file used to show up in the git panel as a diff of its JSON. It now opens
as a list of the cells that changed, with the colors of their language. The JSON is one
click away.

## How it works

`notebook_diff.rs` reads both versions of the file and pairs their cells up: first by the id
that notebooks have had since format 4.5, then by how many words they share, then by equal
text elsewhere in the notebook. A pair that is out of order counts as moved.

`notebook_diff_view.rs` makes a text buffer of each changed cell, and another of its
outputs, gives each a diff against its old text, and shows them all in one of Zed's editors
for several files. The title of a section is the name of a made-up file. Side by side mode,
search, jumping between changes and the counts of changed lines are therefore Zed's own.

The view listens to the diff of the JSON, which Zed recomputes after a save, a commit or
staging. Sections that stay the same keep their buffers.

## What changed

| File | Change |
| --- | --- |
| `crates/git_ui/src/notebook_diff.rs` | New. Reads and compares notebooks. No interface code. |
| `crates/git_ui/src/notebook_diff_view.rs` | New. The tab and its toolbar. |
| `crates/git_ui/src/git_panel.rs` | `open_diff` and `open_solo_diff` open notebooks in the new tab, and a test. |
| `crates/git_ui/src/git_ui.rs` | The two modules, and the same for `open_file_diff`. |
| `crates/git_ui/src/solo_diff_view.rs` | A "Show Cells" button for notebooks. Two functions are visible to the rest of the crate. |
| `crates/zed/src/zed.rs` | Adds the toolbar to each pane. |

Changes in Zed's files are marked with a `SUZURI:` comment. Nothing in `crates/repl` changed.

## Behavior worth knowing

- Clicking a notebook in the git panel opens the cells, whatever the panel's click setting,
  unless that is set to open the file itself. The tab for all changed files still shows
  notebooks as JSON, and so do commits, branch diffs and stashes.
- Run counts, run times, the Python version, terminal colors, memory addresses and the
  earlier states of progress bars are left out. If nothing else changed, the tab says so.
- Changed tags, run groups or a changed kernel are not shown, but the toolbar mentions them.
- Outputs start collapsed. Their text is compared. An image is one line with its type, size
  and a code that changes with the image. A dataframe is compared by its plain text, so a
  change that only its HTML has, such as a color, does not show.
- The number of a removed cell is its old one. All others are the new numbers.
- The view is read-only. "Stage All" stages the whole notebook. To stage or restore single
  changes, use the JSON.
- A notebook that can't be read, such as one with merge conflicts or one from before format
  4, opens as JSON.

## How it was tested

```sh
cargo test -p git_ui --lib
```

The new tests are those in `notebook_diff.rs`, and the ones named `suzuri_...`. The view was
also drawn offscreen in a dark and a light theme.

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this change keeps it. To put it on a fresh copy
instead, cherry-pick the commits that `git log --oneline --reverse main --
fork-notes/notebook-git-diff.md` lists, oldest first.

The new files are ours, so conflicts can only be in the small marked blocks. If they no
longer compile, `solo_diff_view.rs` and `commit_view.rs` show how Zed now does the same for
ordinary files. Two things to keep:

- Collapsing outputs and moving the cursor wait until after the update that removes old
  sections (`defer_in` in `show_sections`). Otherwise the cursor is still in a removed
  section, which crashes debug builds.
- Each cell's text gets a line break at its end. Otherwise adding a line below the last one
  marks both as changed.
