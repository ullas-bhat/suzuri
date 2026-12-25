//! Turns an output into the page its web view loads, and finds the files that page
//! asks for.

use crate::{OutputContext, Source};
use percent_encoding::percent_decode_str;
use std::path::{Path, PathBuf};

/// Where pages find plotly.js when the notebook's Python environment has no copy.
const PLOTLY_CDN_URL: &str = "https://cdn.plot.ly/plotly-4.4.0.min.js";
/// Kept apart from the notebook's own files, which are served beside it.
const PLOTLY_PATH: &str = "/.suzuri-output/plotly.min.js";
/// The height plotly.js gives a figure that doesn't choose one.
const DEFAULT_PLOTLY_HEIGHT: f64 = 450.;

/// Tags that the native renderer drops, and without which an output isn't itself.
const WEB_TAGS: &[&str] = &[
    "<script", "<iframe", "<svg", "<canvas", "<video", "<audio", "<input", "<button", "<select",
    "<details", "<object", "<embed",
];

/// Whether this HTML needs a web view. Tables and formatted text don't: Suzuri draws
/// those itself, in the notebook's own style.
pub fn needs_web_view(html: &str) -> bool {
    if is_plotly_loader(html) {
        return false;
    }
    let html = html.to_ascii_lowercase();
    WEB_TAGS.iter().any(|tag| html.contains(tag))
}

/// Plotly's `notebook` renderer first displays a script that loads plotly.js for the
/// outputs after it. Each output here loads its own, so that one shows nothing.
fn is_plotly_loader(html: &str) -> bool {
    html.contains("window.PlotlyConfig") && !html.contains("<div") && !html.contains("<html")
}

#[derive(Clone, Copy, PartialEq)]
pub struct Colors {
    pub background: gpui::Hsla,
    pub text: gpui::Hsla,
    pub is_light: bool,
}

impl Colors {
    pub fn to_json(self) -> serde_json::Value {
        let css = |color: gpui::Hsla| {
            let color = gpui::Rgba::from(color);
            let channel = |value: f32| (value * 255.).round() as u8;
            format!(
                "rgb({} {} {})",
                channel(color.r),
                channel(color.g),
                channel(color.b)
            )
        };
        serde_json::json!({
            "background": css(self.background),
            "text": css(self.text),
            "color-scheme": if self.is_light { "light" } else { "dark" },
        })
    }
}

/// The files behind a page's address: the page itself, plotly.js, and whatever is in
/// the notebook's directory, for outputs that refer to files beside the notebook.
pub struct Page {
    html: String,
    plotly: Option<PathBuf>,
    directory: Option<PathBuf>,
}

pub struct Response {
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl Page {
    pub fn new(source: &Source, context: &OutputContext, colors: Colors) -> Self {
        let plotly = context.python.as_deref().and_then(find_plotly);
        let plotly_url = if plotly.is_some() {
            PLOTLY_PATH
        } else {
            PLOTLY_CDN_URL
        };
        Self {
            html: document(source, plotly_url, colors),
            plotly,
            directory: context.directory.clone(),
        }
    }

    /// Answers a request for the (still percent-encoded) path of an address.
    pub fn respond(&self, path: &str) -> Option<Response> {
        if path.is_empty() || path == "/" {
            return Some(Response {
                content_type: "text/html; charset=utf-8",
                body: self.html.clone().into_bytes(),
            });
        }
        let file = if path == PLOTLY_PATH {
            self.plotly.clone()?
        } else {
            let path = percent_decode_str(path).decode_utf8().ok()?;
            let directory = self.directory.as_ref()?.canonicalize().ok()?;
            let file = directory
                .join(path.trim_start_matches('/'))
                .canonicalize()
                .ok()?;
            // Symbolic links could otherwise lead out of the notebook's directory.
            if !file.starts_with(&directory) {
                return None;
            }
            file
        };
        Some(Response {
            content_type: content_type(&file),
            body: std::fs::read(file).ok()?,
        })
    }
}

fn content_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "geojson" | "topojson" => "application/json",
        "csv" => "text/csv; charset=utf-8",
        "tsv" | "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "wasm" => "application/wasm",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

/// The copy of plotly.js that ships inside the `plotly` package of the environment
/// `python` belongs to, which is the version its figures were made for.
fn find_plotly(python: &Path) -> Option<PathBuf> {
    let library = python.parent()?.parent()?.join("lib");
    std::fs::read_dir(library)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("python"))
        .map(|entry| {
            entry
                .path()
                .join("site-packages/plotly/package_data/plotly.min.js")
        })
        .find(|path| path.is_file())
}

fn document(source: &Source, plotly_url: &str, colors: Colors) -> String {
    let (head, body) = match source {
        Source::Html(html) => (html_head(html, plotly_url), html.to_string()),
        Source::Javascript(code) => (String::new(), javascript_body(code)),
        Source::Plotly(figure) => (
            format!("<script src=\"{plotly_url}\"></script>"),
            plotly_body(figure),
        ),
    };
    let style = include_str!("page.css");
    let colors = colors.to_json();
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><style>{style}</style>\
         <script>suzuriSetColors({colors})</script>{head}</head><body>{body}</body></html>"
    )
}

/// Gives HTML that expects the page to have plotly.js already, as a Jupyter page
/// does once `init_notebook_mode` has run, what it expects.
fn html_head(html: &str, plotly_url: &str) -> String {
    let uses_plotly = html.contains("Plotly.") || html.contains("require([\"plotly\"]");
    let loads_plotly = html.contains("plotly.js v")
        || html
            .split("<script")
            .skip(1)
            .filter_map(|script| script.split('>').next())
            .any(|tag| tag.contains("src=") && tag.to_ascii_lowercase().contains("plotly"));
    if !uses_plotly || loads_plotly {
        return String::new();
    }
    let mut head = format!("<script src=\"{plotly_url}\"></script>");
    if html.contains("require([\"plotly\"]") {
        head.push_str("<script>window.require = (names, callback) => callback(Plotly)</script>");
    }
    head
}

/// Jupyter runs an output's JavaScript with `element` set to the output's own element.
fn javascript_body(code: &str) -> String {
    let code = code.replace("</script", "<\\/script");
    format!(
        "<div id=\"output\"></div><script>(function (element) {{\n{code}\n}})\
         (document.getElementById(\"output\"))</script>"
    )
}

fn plotly_body(figure: &serde_json::Value) -> String {
    let height = figure
        .pointer("/layout/height")
        .and_then(|height| height.as_f64())
        .unwrap_or(DEFAULT_PLOTLY_HEIGHT);
    // `<` could end the script element from inside a title or label.
    let figure = figure.to_string().replace('<', "\\u003c");
    format!(
        r#"<div id="figure" style="height: {height}px"></div>
<script type="application/json" id="figure-json">{figure}</script>
<script>
(() => {{
  const element = document.getElementById("figure");
  if (!window.Plotly) {{
    element.style.height = "auto";
    element.textContent =
      "plotly.js could not be loaded. Install plotly in the notebook's Python environment, or connect to the internet.";
    return;
  }}
  const figure = JSON.parse(document.getElementById("figure-json").textContent);
  Plotly.newPlot(element, {{
    data: figure.data,
    layout: figure.layout,
    frames: figure.frames,
    config: {{ responsive: true, ...figure.config }},
  }}).catch((error) => {{
    element.textContent = `Plotly could not draw this figure: ${{error}}`;
  }});
}})();
</script>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLORS: Colors = Colors {
        background: gpui::Hsla {
            h: 0.,
            s: 0.,
            l: 1.,
            a: 1.,
        },
        text: gpui::Hsla {
            h: 0.,
            s: 0.,
            l: 0.,
            a: 1.,
        },
        is_light: true,
    };

    #[test]
    fn only_interactive_html_needs_a_web_view() {
        assert!(needs_web_view("<div id=a></div><SCRIPT>draw()</SCRIPT>"));
        assert!(needs_web_view("<iframe src='map.html'></iframe>"));
        assert!(!needs_web_view(
            "<style>th { color: red }</style><table><tr><td>1</td></tr></table>"
        ));
        assert!(!needs_web_view(
            "<script>window.PlotlyConfig = {}</script><script>/* plotly.js v4 */</script>"
        ));
    }

    #[test]
    fn a_figure_cannot_end_its_script_element() {
        let figure = serde_json::json!({
            "data": [],
            "layout": { "title": { "text": "</script><b>x" }, "height": 300 },
        });
        let body = plotly_body(&figure);
        assert!(!body.contains("</script><b>x"));
        assert!(body.contains("height: 300px"));
    }

    #[test]
    fn html_is_given_plotly_only_when_it_expects_it() {
        let url = "plotly-url";
        assert!(html_head("<script>Plotly.newPlot()</script>", url).contains(url));
        assert!(html_head("<script>require([\"plotly\"], f)</script>", url).contains("require"));
        assert!(
            html_head(
                "<script src=\"https://cdn.plot.ly/plotly-3.0.0.min.js\"></script>\
                 <script>Plotly.newPlot()</script>",
                url
            )
            .is_empty()
        );
        assert!(html_head("<script>d3.select('body')</script>", url).is_empty());
    }

    #[test]
    fn a_page_reads_only_the_notebook_directory() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let notebooks = root.path().join("notebooks");
        std::fs::create_dir_all(notebooks.join("data files"))?;
        std::fs::write(root.path().join("secret.json"), "secret")?;
        std::fs::write(notebooks.join("data files/a.json"), "[1]")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.path().join("secret.json"), notebooks.join("link"))?;

        let context = OutputContext {
            directory: Some(notebooks),
            ..Default::default()
        };
        let page = Page::new(&Source::Html("<p>hello</p>".into()), &context, COLORS);
        let body = |path: &str| page.respond(path).map(|response| response.body);
        assert_eq!(body("/data%20files/a.json").as_deref(), Some(&b"[1]"[..]));
        assert!(body("/../secret.json").is_none());
        assert!(body("/%2e%2e/secret.json").is_none());
        assert!(body("/link").is_none());
        assert!(body("/missing.js").is_none());
        assert!(
            page.respond("/")
                .is_some_and(|page| String::from_utf8_lossy(&page.body).contains("<p>hello</p>"))
        );
        Ok(())
    }

    #[test]
    fn plotly_comes_from_the_python_environment() -> anyhow::Result<()> {
        let environment = tempfile::tempdir()?;
        let package = environment
            .path()
            .join("lib/python3.14/site-packages/plotly/package_data");
        std::fs::create_dir_all(&package)?;
        std::fs::write(package.join("plotly.min.js"), "plotly")?;
        let figure = Source::Plotly(serde_json::json!({ "data": [] }));

        let context = OutputContext {
            python: Some(environment.path().join("bin/python")),
            ..Default::default()
        };
        let page = Page::new(&figure, &context, COLORS);
        assert!(page.html.contains(PLOTLY_PATH));
        assert!(
            page.respond(PLOTLY_PATH)
                .is_some_and(|response| response.body == b"plotly")
        );

        let page = Page::new(&figure, &OutputContext::default(), COLORS);
        assert!(page.html.contains(PLOTLY_CDN_URL));
        Ok(())
    }
}
