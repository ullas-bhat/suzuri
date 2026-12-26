use gpui::{App, AppContext, ClipboardItem, Context, Entity, Window, div, prelude::*};
use language::Buffer;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle, TableViewport};
use settings::Settings as _;

use crate::{outputs::OutputContent, repl_settings::ReplSettings};

pub struct MarkdownView {
    markdown: Entity<Markdown>,
}

impl MarkdownView {
    pub fn from(text: String, cx: &mut Context<Self>) -> Self {
        let markdown = cx.new(|cx| Markdown::new(text.clone().into(), None, None, cx));

        Self { markdown }
    }

    // SUZURI: such an output has the whole width of the cell, and scrolls by itself.
    /// Whether this is a table, with at most a line above and below it for its size.
    pub fn is_dataframe(&self, cx: &App) -> bool {
        let source = self.markdown.read(cx).source();
        let is_row = |line: &&str| line.starts_with('|');
        let other_lines = source.lines().filter(|line| !is_row(line));
        source.lines().any(|line| is_row(&line))
            && other_lines.filter(|line| !line.trim().is_empty()).count() <= 2
    }
}

impl OutputContent for MarkdownView {
    fn clipboard_content(&self, _window: &Window, cx: &App) -> Option<ClipboardItem> {
        let source = self.markdown.read(cx).source().to_string();
        Some(ClipboardItem::new_string(source))
    }

    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn has_buffer_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn buffer_content(&mut self, _: &mut Window, cx: &mut App) -> Option<Entity<Buffer>> {
        let source = self.markdown.read(cx).source().to_string();
        let buffer = cx.new(|cx| {
            let mut buffer =
                Buffer::local(source.clone(), cx).with_language(language::PLAIN_TEXT.clone(), cx);
            buffer.set_capability(language::Capability::ReadOnly, cx);
            buffer
        });
        Some(buffer)
    }
}

impl Render for MarkdownView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let style = markdown_style(window, cx);
        div()
            .w_full()
            .child(MarkdownElement::new(self.markdown.clone(), style))
    }
}

fn markdown_style(window: &Window, cx: &App) -> MarkdownStyle {
    let mut style = MarkdownStyle::themed(MarkdownFont::Editor, window, cx);
    // SUZURI: a dataframe keeps the width of its columns, and scrolls in a box as tall as
    // the one long text gets. The columns are at most about 60 characters wide, more than
    // pandas puts in a cell.
    let font_size = style.base_text_style.font_size.to_pixels(window.rem_size());
    style.table_viewport = Some(TableViewport {
        max_column_width: font_size * 36.,
        max_height: window.line_height() * ReplSettings::get_global(cx).max_lines as f32,
    });
    style
}
