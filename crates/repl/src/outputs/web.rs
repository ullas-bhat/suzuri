//! Which outputs are shown in a web view: Plotly figures, and HTML and JavaScript
//! that a browser has to run. See the `web_output` crate.

use super::{Output, OutputContent};
use gpui::{App, ClipboardItem, Window};
use jupyter_protocol::{Media, MediaType};
use ui::prelude::*;
use web_output::{Source, WebOutput};

impl OutputContent for WebOutput {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        None
    }
}

pub(super) fn output(data: &Media, display_id: Option<String>, cx: &mut App) -> Option<Output> {
    if !web_output::is_supported() {
        return None;
    }
    let content = cx.new({
        let source = source(data)?;
        |_| WebOutput::new(source)
    });
    Some(Output::Web {
        content,
        display_id,
    })
}

/// What to show of an output that comes in several formats, if it takes a web view.
fn source(data: &Media) -> Option<Source> {
    let mut html = None;
    let mut javascript = None;
    let mut has_native_format = false;
    for format in &data.content {
        match format {
            // Preferred to Plotly's HTML, which expects a page set up for it.
            MediaType::Plotly(figure) => return Some(Source::Plotly(figure.clone())),
            MediaType::Html(text) => html = Some(text),
            MediaType::Javascript(text) => javascript = Some(text),
            MediaType::DataTable(_) => return None,
            MediaType::Json(_)
            | MediaType::Png(_)
            | MediaType::Jpeg(_)
            | MediaType::Markdown(_) => has_native_format = true,
            _ => {}
        }
    }
    if let Some(html) = html {
        return web_output::needs_web_view(html).then(|| Source::Html(html.clone()));
    }
    javascript
        .filter(|_| !has_native_format)
        .map(|code| Source::Javascript(code.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(json: serde_json::Value) -> Media {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn suzuri_picks_the_format_to_show_in_a_web_view() {
        let figure = media(serde_json::json!({
            "application/vnd.plotly.v1+json": { "data": [], "layout": {} },
            "text/html": "<script>Plotly.newPlot()</script>",
            "text/plain": "Figure()",
        }));
        assert!(matches!(source(&figure), Some(Source::Plotly(_))));

        let custom = media(serde_json::json!({
            "text/html": ["<div id='a'></div>\n", "<script>draw()</script>"],
            "text/plain": "<IPython.core.display.HTML object>",
        }));
        assert!(matches!(source(&custom), Some(Source::Html(_))));

        let script = media(serde_json::json!({
            "application/javascript": "element.textContent = 1",
            "text/plain": "<IPython.core.display.Javascript object>",
        }));
        assert!(matches!(source(&script), Some(Source::Javascript(_))));

        let table = media(serde_json::json!({
            "text/html": "<table><tr><td>1</td></tr></table>",
            "text/plain": "1",
        }));
        assert!(source(&table).is_none());
    }
}
