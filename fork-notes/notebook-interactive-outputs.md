# Interactive outputs in notebooks

Branch: `notebook-interactive-outputs`. Based on `main` at `e53aa52448`, which is Suzuri
0.9.0 plus the notebook Copilot change.

Plotly figures, and HTML or JavaScript outputs that need a browser, run inside the
notebook cell. macOS only: elsewhere outputs look as they did before.

## How it works

Each such output is a small web page in its own `WKWebView`. Suzuri's interface toolkit
(GPUI) places it in the cell through its `NativeView` API, so it scrolls and clips with
the notebook, and menus open over it. No new third-party dependency is used.

## What changed

| File | Change |
| --- | --- |
| `crates/web_output/` | New crate with all of the logic. `web_output.rs` is the output's element and its life cycle, `page.rs` builds the page and finds its files, `page.js` and `page.css` run in every page, `live_view_macos.rs` is the web view, `live_view_unsupported.rs` stands in for it elsewhere. |
| `crates/repl/src/outputs/web.rs` | New. Decides which outputs get a web view. |
| `crates/repl/src/notebook/notebook_ui/web_outputs.rs` | New. Tells outputs the notebook's directory, its Python, and whether the project is trusted. |
| `crates/repl/src/outputs.rs` | A new `Output::Web` variant, its match arms, and a check at the top of `Output::new`. |
| `crates/repl/src/notebook/cell.rs` | `CodeCell::output_views`. |
| `crates/repl/src/notebook/notebook_ui.rs` | One call in `render_cell`, and the `mod web_outputs` line. |
| `Cargo.toml`, `crates/repl/Cargo.toml` | The new crate. |

Every change inside one of Suzuri's own files is marked with a `SUZURI:` comment.

## Behavior worth knowing

- **Which outputs.** Plotly's JSON always. HTML only if it has a tag from `WEB_TAGS` in
  `page.rs`, such as `<script>`, `<svg>` or `<iframe>`, so pandas tables stay native.
  JavaScript if the output has no other format Suzuri can draw.
- **plotly.js** comes from the `plotly` package in the notebook's Python environment, so
  its version matches the figure. Without one, it is loaded from Plotly's CDN.
- **Files beside the notebook** can be used by relative address, for example
  `<script src="plot.js">` or `fetch("data.json")`. Files outside its folder cannot.
- **Trust.** Saved outputs run code when shown. In a project that is not trusted, each
  one shows a "Show Output" button first.
- **Scrolling** over an output scrolls the notebook. Only a part of the page that scrolls
  by itself, such as a box with its own scrollbar, or a script that handles the scroll,
  such as a map that zooms, keeps it. A box that reaches its end lets the notebook
  scroll on.
- **Colors.** `page.css` defines JupyterLab's color variables (`--jp-...`) from Suzuri's
  theme. xarray and other libraries use them, and without them drew light rows under
  light text in a dark theme. dask's drawings are always black, so a rule recolors them.
- **Web views are closed** when more than 12 are open, the one longest out of sight
  first. It loads again when scrolled back to, so zoom and slider positions are lost.
- **Saving an image** from Plotly's toolbar opens a save dialog.

## Limits

- Each output is a page of its own. JavaScript loaded by one cell is not available to
  another, so put the library in the output that uses it.
- Outputs that talk to Python from the page do not work: ipywidgets and `FigureWidget`.
- A packaged app may block `http://` pages in an `<iframe>`, such as a local Dash app,
  because macOS requires `https` unless `Info.plist` says otherwise. Not tested.

## How it was tested

- Ullas ran a test build on 2026-12-25 with sample notebooks and confirmed it works.
- Scrolling over an output did not work in that build, which Ullas noticed later the same
  day. GPUI gives nothing behind a native view the scrolls over it, including those the
  page hands back, so `scroll_position` in `web_output.rs` now sends them just outside
  the output's left edge. This was checked in a running app by sending trackpad events
  to an xarray dataset, Plotly figures and a page with a scrolling box in it.
- Automated tests: `cargo test -p web_output -p repl`. They cover choosing the format,
  building the page, and keeping pages inside the notebook's folder. They cannot open a
  web view, so check that part in the app.

To build and run the app without full Xcode, from the root of the checkout:

```sh
cargo build -p zed --bin zed --features gpui_platform/runtime_shaders
./target/debug/zed --user-data-dir /tmp/suzuri-test path/to/notebooks
```

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this change keeps it. To put it on a fresh copy
instead, find the commits and cherry-pick them, oldest first:

```sh
git log --oneline --reverse main -- crates/web_output fork-notes/notebook-interactive-outputs.md
```

The new files apply cleanly. If one of Suzuri's own files conflicts, search this version
for `SUZURI:` comments that mention a web view or `web_outputs`, and put those lines back.

What the change depends on, and an update could break:

- `gpui::NativeView`, which puts the web view in the window. It is new in GPUI.
- Room to the left of an output that belongs to the notebook, for scrolling over it.
- `Output::new` in `outputs.rs`, which every output passes through.
- `render_cell` in `notebook_ui.rs`, which must run before a code cell is drawn.

If Suzuri or Zed adds its own interactive outputs, drop this change and take theirs.
