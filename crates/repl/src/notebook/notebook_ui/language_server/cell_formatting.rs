//! Formatting cells and organizing their imports.
//!
//! Each cell is formatted as a file of its own, never as part of the document that joins
//! them all: a formatter would put blank lines between cells and move imports from one to
//! another. The project formats a second hidden document that holds one cell at a time, so
//! the settings for Python files (which formatter, organizing imports with it) apply.

use super::*;
use editor::actions::{Format, OrganizeImports};
use futures::FutureExt as _;
use project::lsp_store::{FormatTrigger, LspFormatTarget};

/// How long one cell may take. A formatter that hangs would otherwise block all later uses.
const TIMEOUT: Duration = Duration::from_secs(5);

/// What stands in for a line, or the end of one, that only IPython understands. Unlike the
/// comments that the language servers get, a name is something a formatter never rewrites,
/// and it can be the only thing in a block.
const COMMAND_NAME: &str = "suzuri_cell_command";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum CellTidying {
    Format,
    OrganizeImports,
}

impl NotebookEditor {
    pub(in super::super) fn format_cells(
        &mut self,
        _: &Format,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tidy_selected_cells(CellTidying::Format, cx);
    }

    pub(in super::super) fn organize_imports_in_cells(
        &mut self,
        _: &OrganizeImports,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tidy_selected_cells(CellTidying::OrganizeImports, cx);
    }

    /// Tidies the cell being edited or, in command mode, every cell.
    fn tidy_selected_cells(&mut self, tidying: CellTidying, cx: &mut Context<Self>) {
        let Some(document) = self.cells_document.clone() else {
            cx.propagate();
            return;
        };
        let selected_cell = match self.notebook_mode {
            NotebookMode::Edit => self.cell_order.get(self.selected_cell_index).cloned(),
            NotebookMode::Command => None,
        };
        document.update(cx, |document, cx| {
            let cells = document
                .cells
                .iter()
                .filter(|cell| selected_cell.as_ref().is_none_or(|id| cell.id == *id))
                .map(|cell| cell.buffer.clone())
                .collect();
            document
                .tidy_cells(cells, tidying, cx)
                .detach_and_log_err(cx);
        });
    }
}

impl CellsDocument {
    pub(super) fn tidy_cells(
        &mut self,
        cells: Vec<Entity<Buffer>>,
        tidying: CellTidying,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.update_text(cx);
        // Two at once would open the same made-up file twice.
        if self.formatted_cell.is_upgradable() {
            return Task::ready(Ok(()));
        }
        let python = self
            .document
            .as_ref()
            .and_then(|document| document.buffer.read(cx).language().cloned());
        let (Some(project), Some(python)) = (self.project.upgrade(), python) else {
            return Task::ready(Ok(()));
        };
        let Some((scratch, _)) = self.create_hidden_buffer(HiddenBuffer::OneCell, "", python, cx)
        else {
            return Task::ready(Ok(()));
        };
        self.formatted_cell = scratch.downgrade();
        let language_servers = project.update(cx, |project, cx| {
            project.register_buffer_with_language_servers(&scratch, cx)
        });

        cx.spawn(async move |this, cx| {
            let _language_servers = language_servers;
            let mut changes = Vec::new();
            for cell in cells {
                let (text, version) = cell.read_with(cx, |cell, _| (cell.text(), cell.version()));
                let Some(source) = FormattableCell::new(&text) else {
                    continue;
                };
                scratch.update(cx, |scratch, cx| {
                    replace_changed_text(scratch, &source.python, cx)
                });
                let tidied = project.update(cx, |project, cx| {
                    let buffers = HashSet::from_iter([scratch.clone()]);
                    match tidying {
                        CellTidying::Format => project.format(
                            buffers,
                            LspFormatTarget::Buffers,
                            false,
                            FormatTrigger::Manual,
                            cx,
                        ),
                        CellTidying::OrganizeImports => project.apply_code_action_kind(
                            buffers,
                            CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                            false,
                            cx,
                        ),
                    }
                });
                let mut timeout = cx.background_executor().timer(TIMEOUT).fuse();
                futures::select_biased! {
                    // The project shows a failure in the status bar, as it does for a file.
                    // One cell with a syntax error should not keep the others from being
                    // formatted.
                    result = tidied.fuse() => {
                        if result.log_err().is_none() {
                            continue;
                        }
                    }
                    () = timeout => {
                        log::warn!("timed out tidying a notebook cell");
                        break;
                    }
                }
                let Some(tidied) =
                    scratch.read_with(cx, |scratch, _| source.restore(&scratch.text()))
                else {
                    continue;
                };
                let transaction = cell.update(cx, |cell, cx| {
                    // Someone typed in the cell in the meantime.
                    if cell.version() != version {
                        return None;
                    }
                    edit_as_one_transaction(cell, text_diff(&text, &tidied), cx)
                });
                if let Some(transaction) = transaction {
                    changes.push((cell, transaction));
                }
            }
            this.update(cx, |this, cx| this.record_change(changes, cx))
        })
    }
}

/// A cell's text, prepared for a formatter that only knows Python files.
struct FormattableCell {
    /// Everything up to a cell magic such as `%%time`, which has to stay the first line.
    cell_magic: String,
    python: String,
    /// What `COMMAND_NAME` followed by an index stands for.
    commands: Vec<String>,
    /// Whether the cell ends with a semicolon, which keeps its last value from being shown.
    /// To a formatter it is superfluous.
    ends_with_semicolon: bool,
}

impl FormattableCell {
    fn new(text: &str) -> Option<Self> {
        if text.trim().is_empty() || text.contains(COMMAND_NAME) {
            return None;
        }
        let CellText {
            text: visible_text,
            is_python,
        } = python_text(text);
        if !is_python {
            return None;
        }

        let magic_row = text
            .split('\n')
            .position(|line| !line.trim().is_empty())
            .filter(|row| {
                text.split('\n')
                    .nth(*row)
                    .is_some_and(|line| line.starts_with("%%"))
            });
        let mut cell_magic = String::new();
        let mut commands = Vec::new();
        let mut lines = Vec::new();
        for (row, (line, visible_line)) in
            text.split('\n').zip(visible_text.split('\n')).enumerate()
        {
            if magic_row.is_some_and(|magic_row| row <= magic_row) {
                cell_magic.push_str(line);
                cell_magic.push('\n');
            } else if line == visible_line {
                lines.push(line.to_string());
            } else {
                let start = shell_assignment(line).unwrap_or(line.len() - line.trim_start().len());
                let (code, command) = line.split_at(start);
                lines.push(format!("{code}{}", command_name(commands.len())));
                commands.push(command.to_string());
            }
        }
        let python = lines.join("\n");
        if python.trim().is_empty() {
            return None;
        }
        let ends_with_semicolon = code_before_comment(python.trim_end()).ends_with(';');
        Some(Self {
            cell_magic,
            python,
            commands,
            ends_with_semicolon,
        })
    }

    fn restore(&self, formatted: &str) -> Option<String> {
        let mut python = formatted.trim_end().to_string();
        if self.ends_with_semicolon {
            let code_length = code_before_comment(&python).len();
            if !python[..code_length].ends_with(';') {
                python.insert(code_length, ';');
            }
        }
        for (index, command) in self.commands.iter().enumerate() {
            let name = command_name(index);
            // A command must neither get lost nor run twice.
            if python.matches(&name).count() != 1 {
                return None;
            }
            python = python.replace(&name, command);
        }
        Some(format!("{}{python}", self.cell_magic))
    }
}

fn command_name(index: usize) -> String {
    // The last character keeps the first name from being a part of the eleventh.
    format!("{COMMAND_NAME}_{index}_")
}

/// The text without a comment at the end of its last line.
fn code_before_comment(text: &str) -> &str {
    let last_line = text.rfind('\n').map_or(0, |index| index + 1);
    let mut quote = None;
    let mut is_escaped = false;
    for (index, character) in text[last_line..].char_indices() {
        if is_escaped {
            is_escaped = false;
            continue;
        }
        match (character, quote) {
            ('\\', Some(_)) => is_escaped = true,
            ('\'' | '"', None) => quote = Some(character),
            ('#', None) => return text[..last_line + index].trim_end(),
            (_, Some(open)) if open == character => quote = None,
            _ => {}
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(text: &str, formatter: impl Fn(&str) -> String) -> Option<String> {
        let cell = FormattableCell::new(text)?;
        cell.restore(&formatter(&cell.python))
    }

    #[test]
    fn suzuri_formatting_keeps_what_only_ipython_understands() {
        for text in [
            "%%time\nx = 1",
            "\n%%time\nx = 1",
            "if a:\n    !ls 'x\nfiles = !ls -l\nt = %timeit f()\nprint??",
            "%matplotlib inline",
            "plot();",
            "plot();  # it's; done",
            "plot('#;')",
        ] {
            let formatted = format(text, |python| {
                assert!(!python.contains(['%', '!', '?']), "{python}");
                format!("{}\n", python.replacen(';', "", 1))
            });
            if text == "plot('#;')" {
                // The stand-in formatter broke the string, which is not a lost semicolon.
                assert_eq!(formatted.as_deref(), Some("plot('#')"));
            } else {
                assert_eq!(formatted.as_deref(), Some(text));
            }
        }

        assert_eq!(format("", str::to_string), None);
        assert_eq!(format("%%bash\nls", str::to_string), None);
        assert_eq!(format("%%time", str::to_string), None);
        assert_eq!(
            format("!ls\nx", |_| "x".to_string()),
            None,
            "a command would get lost"
        );
        let many = (0..12).map(|n| format!("!{n}\n")).collect::<String>();
        assert_eq!(
            format(&many, str::to_string).as_deref(),
            Some(many.trim_end())
        );
    }
}
