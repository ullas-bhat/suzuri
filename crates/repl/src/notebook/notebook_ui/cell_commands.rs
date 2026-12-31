//! The cell commands behind Jupyter's classic command-mode keys: inserting above or
//! below, cutting, copying and pasting cells, and turning a cell into code or
//! markdown.
//!
//! Every command that changes the cells builds the new cell in notebook format and
//! loads it with `load_cell`, so it gets the same subscriptions as a cell read from
//! the file. A cell whose type changes gets a new id: undo and the unsaved-changes
//! check both compare the order of ids, so neither would notice it otherwise.
//!
//! The keys themselves are in `assets/keymaps/default-*.json`. Deleting, undoing,
//! running and moving between cells already had commands and only gained keys there.
//!
//! What escape closes in a cell before it leaves the cell is here too.

use super::*;
use gpui::ClipboardItem;
use nbformat::v4::CellMetadata;
use serde::{Deserialize, Serialize};

actions!(
    notebook,
    [
        /// Inserts a code cell above the current cell, staying in command mode.
        InsertCellAbove,
        /// Inserts a code cell below the current cell, staying in command mode.
        InsertCellBelow,
        /// Runs the current cell and inserts a code cell below it.
        RunAndInsertBelow,
        /// Cuts the current cell.
        CutCell,
        /// Copies the current cell.
        CopyCell,
        /// Pastes the copied cell above the current cell.
        PasteCellAbove,
        /// Pastes the copied cell below the current cell.
        PasteCellBelow,
        /// Turns the current cell into a markdown cell.
        ChangeCellToMarkdown,
        /// Turns the current cell into a code cell.
        ChangeCellToCode,
    ]
);

/// The clipboard's metadata for a copied cell. The clipboard's text is the cell's
/// source, so a cell can also be pasted into any editor.
#[derive(Serialize, Deserialize)]
struct CopiedCell {
    notebook_cell: nbformat::v4::Cell,
}

/// Where a new cell goes, relative to the selected one.
#[derive(Clone, Copy)]
enum InsertPosition {
    Above,
    Below,
}

/// A code cell that has not run, with a new id.
pub(super) fn code_cell(metadata: CellMetadata, source: Vec<String>) -> nbformat::v4::Cell {
    nbformat::v4::Cell::Code {
        id: Uuid::new_v4().into(),
        metadata,
        execution_count: None,
        source,
        outputs: Vec::new(),
    }
}

/// A markdown cell with a new id.
pub(super) fn markdown_cell(metadata: CellMetadata, source: Vec<String>) -> nbformat::v4::Cell {
    nbformat::v4::Cell::Markdown {
        id: Uuid::new_v4().into(),
        metadata,
        source,
        attachments: None,
    }
}

/// The parts of a cell that survive a change of type. A code cell's outputs do not,
/// as in Jupyter, though undo brings them back.
fn into_metadata_and_source(cell: nbformat::v4::Cell) -> (CellMetadata, Vec<String>) {
    match cell {
        nbformat::v4::Cell::Code {
            metadata, source, ..
        }
        | nbformat::v4::Cell::Markdown {
            metadata, source, ..
        }
        | nbformat::v4::Cell::Raw {
            metadata, source, ..
        } => (metadata, source),
    }
}

/// Ids must be unique in a notebook, and one copied cell can be pasted many times.
fn with_new_id(mut cell: nbformat::v4::Cell) -> nbformat::v4::Cell {
    match &mut cell {
        nbformat::v4::Cell::Code { id, .. }
        | nbformat::v4::Cell::Markdown { id, .. }
        | nbformat::v4::Cell::Raw { id, .. } => *id = Uuid::new_v4().into(),
    }
    cell
}

/// Listens for this module's actions on the notebook's root element.
pub(super) fn register_actions(element: Div, cx: &mut Context<NotebookEditor>) -> Div {
    element
        .on_action(cx.listener(|this, _: &InsertCellAbove, window, cx| {
            this.insert_code_cell(InsertPosition::Above, window, cx)
        }))
        .on_action(cx.listener(|this, _: &InsertCellBelow, window, cx| {
            this.insert_code_cell(InsertPosition::Below, window, cx)
        }))
        .on_action(cx.listener(|this, _: &RunAndInsertBelow, window, cx| {
            this.run_current_cell(&Run, window, cx);
            this.add_code_block(window, cx);
        }))
        .on_action(cx.listener(|this, _: &CutCell, window, cx| {
            this.copy_cell(cx);
            this.delete_cell(window, cx);
        }))
        .on_action(cx.listener(|this, _: &CopyCell, _, cx| this.copy_cell(cx)))
        .on_action(cx.listener(|this, _: &PasteCellAbove, window, cx| {
            this.paste_cell(InsertPosition::Above, window, cx)
        }))
        .on_action(cx.listener(|this, _: &PasteCellBelow, window, cx| {
            this.paste_cell(InsertPosition::Below, window, cx)
        }))
        .on_action(cx.listener(|this, _: &ChangeCellToMarkdown, window, cx| {
            if !matches!(this.get_selected_cell(), Some(Cell::Markdown(_))) {
                this.change_cell_type(markdown_cell, window, cx);
            }
        }))
        .on_action(cx.listener(|this, _: &ChangeCellToCode, window, cx| {
            if !matches!(this.get_selected_cell(), Some(Cell::Code(_))) {
                this.change_cell_type(code_cell, window, cx);
            }
        }))
}

impl NotebookEditor {
    /// Inserts an empty code cell. Unlike the toolbar's `add_code_block`, it does not
    /// start editing the cell, which is what lets A or B be pressed repeatedly.
    fn insert_code_cell(
        &mut self,
        position: InsertPosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cell = code_cell(CellMetadata::default(), Vec::new());
        self.insert_cell(cell, position, window, cx);
    }

    /// Copies the selected cell, including edits that are not saved and its outputs.
    fn copy_cell(&mut self, cx: &mut Context<Self>) {
        let Some(cell) = self.get_selected_cell() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string_with_json_metadata(
            cell.current_source(cx),
            CopiedCell {
                notebook_cell: cell.to_nbformat_cell(cx),
            },
        ));
    }

    /// Pastes the copied cell. Text copied from elsewhere is not a cell and is ignored.
    fn paste_cell(
        &mut self,
        position: InsertPosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| serde_json::from_str::<CopiedCell>(item.metadata()?).ok());
        if let Some(copied) = copied {
            self.insert_cell(with_new_id(copied.notebook_cell), position, window, cx);
        }
    }

    /// Inserts a cell beside the selected one, as one change that undo reverts.
    fn insert_cell(
        &mut self,
        cell: nbformat::v4::Cell,
        position: InsertPosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_cells_change(cx);
        let index = match position {
            InsertPosition::Above => self.selected_cell_index,
            InsertPosition::Below => self.selected_cell_index + 1,
        }
        .min(self.cell_order.len());
        let id = cell.id().clone();
        let cell = self.load_cell(&cell, window, cx);
        self.cell_order.insert(index, id.clone());
        self.cell_map.insert(id, cell);
        self.cell_list.splice(index..index, 1);
        self.select_changed_cell(index, window, cx);
    }

    /// Replaces the selected cell with one of another type, made by `new_cell` from the
    /// same metadata and source. It is one change that undo reverts.
    pub(super) fn change_cell_type(
        &mut self,
        new_cell: fn(CellMetadata, Vec<String>) -> nbformat::v4::Cell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.selected_cell_index;
        let Some(cell) = self.get_selected_cell() else {
            return;
        };
        let (metadata, source) = into_metadata_and_source(cell.to_nbformat_cell(cx));
        let cell = new_cell(metadata, source);

        self.begin_cells_change(cx);
        let id = cell.id().clone();
        let cell = self.load_cell(&cell, window, cx);
        // `get_selected_cell` found a cell at this index, so it is in bounds.
        let previous_id = std::mem::replace(&mut self.cell_order[index], id.clone());
        self.cell_map.remove(&previous_id);
        self.cell_map.insert(id, cell);
        self.cell_list.splice(index..index + 1, 1);
        self.select_changed_cell(index, window, cx);
    }

    /// Selects the cell a command just made, in command mode so that the next key is a
    /// command too, and tells the tab that the notebook has unsaved changes.
    fn select_changed_cell(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_cell_index = index;
        self.cell_list.scroll_to_reveal_item(index);
        self.enter_command_mode(window, cx);
        cx.emit(());
    }

    /// Closes whatever escape closes in an ordinary editor: a Copilot suggestion, a hover,
    /// the parameters of a call, and so on. Returns whether there was anything to close, in
    /// which case escape must not leave the cell as well.
    ///
    /// The keymaps send escape in a cell to `EnterCommandMode`, so `Editor::cancel` never
    /// sees it. Asking the editor here covers every kind of popup in every keymap, where a
    /// binding for each would miss those that have no key context, such as a hover.
    pub(super) fn dismiss_cell_popups(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(editor) = self.selected_cell_editor(cx) else {
            return false;
        };
        // `contains_focused`, because a popup can have an editor of its own.
        if !editor.focus_handle(cx).contains_focused(window, cx) {
            return false;
        }
        editor.update(cx, |editor, cx| {
            let dismissed = editor.dismiss_menus_and_popups(true, window, cx);
            if dismissed {
                cx.notify();
            }
            dismissed
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::cell_history::HistoryDirection;
    use super::super::disk_sync::tests::{edit_cell, notebook_json, open_notebook, sources, state};
    use super::*;
    use edit_prediction_types::{
        EditPrediction, EditPredictionDelegate, EditPredictionDiscardReason, EditPredictionIconSet,
        EditPredictionRequestTrigger,
    };
    use gpui::{KeyContext, Keymap, Keystroke, TestAppContext, VisualTestContext};
    use settings::KeymapFile;

    fn run(
        notebook: &Entity<NotebookEditor>,
        cx: &mut VisualTestContext,
        change: impl FnOnce(&mut NotebookEditor, &mut Window, &mut Context<NotebookEditor>),
    ) {
        notebook.update_in(cx, change);
        cx.run_until_parked();
    }

    fn select(notebook: &Entity<NotebookEditor>, index: usize, cx: &mut VisualTestContext) {
        run(notebook, cx, |notebook, window, cx| {
            notebook.selected_cell_index = index;
            notebook.enter_command_mode(window, cx);
        });
    }

    fn undo(notebook: &Entity<NotebookEditor>, cx: &mut VisualTestContext) -> bool {
        let applied = notebook.update_in(cx, |notebook, window, cx| {
            notebook.apply_cell_history(HistoryDirection::Undo, window, cx)
        });
        cx.run_until_parked();
        applied
    }

    fn selected_index_in_command_mode(
        notebook: &Entity<NotebookEditor>,
        cx: &mut VisualTestContext,
    ) -> usize {
        notebook.update_in(cx, |notebook, window, _| {
            assert!(matches!(notebook.notebook_mode, NotebookMode::Command));
            assert!(notebook.focus_handle.is_focused(window));
            assert_eq!(
                notebook.cell_list.item_count(),
                scroll_past_end::list_item_count(notebook.cell_order.len())
            );
            assert_eq!(notebook.cell_map.len(), notebook.cell_order.len());
            notebook.selected_cell_index
        })
    }

    #[gpui::test]
    async fn test_inserting_above_and_below_stays_in_command_mode(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_json(&["one", "two"], true), cx).await;
        select(&notebook, 1, cx);
        run(&notebook, cx, |notebook, window, cx| {
            notebook.insert_code_cell(InsertPosition::Above, window, cx)
        });
        assert_eq!(sources(&notebook, cx), ["one", "", "two"]);
        assert_eq!(selected_index_in_command_mode(&notebook, cx), 1);
        assert_eq!(state(&notebook, cx), (true, false));

        edit_cell(&notebook, 1, "above", cx);
        run(&notebook, cx, |notebook, window, cx| {
            notebook.insert_code_cell(InsertPosition::Below, window, cx)
        });
        assert_eq!(sources(&notebook, cx), ["one", "above", "", "two"]);
        assert_eq!(selected_index_in_command_mode(&notebook, cx), 2);

        assert!(undo(&notebook, cx));
        assert!(undo(&notebook, cx));
        assert_eq!(sources(&notebook, cx), ["one", "two"]);
        assert_eq!(state(&notebook, cx), (false, false));
    }

    #[gpui::test]
    async fn test_inserting_into_an_empty_notebook(cx: &mut TestAppContext) {
        for position in [InsertPosition::Above, InsertPosition::Below] {
            let (_, _, notebook, cx) = open_notebook(notebook_json(&[], true), cx).await;
            run(&notebook, cx, |notebook, window, cx| {
                notebook.insert_code_cell(position, window, cx)
            });
            assert_eq!(sources(&notebook, cx), [""]);
            assert_eq!(selected_index_in_command_mode(&notebook, cx), 0);
        }
    }

    #[gpui::test]
    async fn test_cut_and_paste(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) =
            open_notebook(notebook_json(&["one", "two", "three"], true), cx).await;
        edit_cell(&notebook, 0, "one\nedited", cx);
        select(&notebook, 0, cx);
        run(&notebook, cx, |notebook, window, cx| {
            notebook.copy_cell(cx);
            notebook.delete_cell(window, cx);
        });
        assert_eq!(sources(&notebook, cx), ["two", "three"]);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("one\nedited".to_string()),
            "a copied cell can be pasted as text elsewhere"
        );

        run(&notebook, cx, |notebook, window, cx| {
            notebook.paste_cell(InsertPosition::Below, window, cx)
        });
        assert_eq!(sources(&notebook, cx), ["two", "one\nedited", "three"]);
        assert_eq!(selected_index_in_command_mode(&notebook, cx), 1);

        // Pasting again must not produce two cells with one id.
        run(&notebook, cx, |notebook, window, cx| {
            notebook.paste_cell(InsertPosition::Above, window, cx)
        });
        assert_eq!(
            sources(&notebook, cx),
            ["two", "one\nedited", "one\nedited", "three"]
        );
        assert_eq!(selected_index_in_command_mode(&notebook, cx), 1);
    }

    #[gpui::test]
    async fn test_pasting_plain_text_does_nothing(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_json(&["one"], true), cx).await;
        select(&notebook, 0, cx);
        cx.write_to_clipboard(ClipboardItem::new_string("text".to_string()));
        run(&notebook, cx, |notebook, window, cx| {
            notebook.paste_cell(InsertPosition::Below, window, cx)
        });
        assert_eq!(sources(&notebook, cx), ["one"]);
        assert_eq!(state(&notebook, cx), (false, false));
    }

    #[gpui::test]
    async fn test_changing_a_cells_type_and_back(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) =
            open_notebook(notebook_json(&["one", "# two\ntext"], true), cx).await;
        let is_markdown = |notebook: &Entity<NotebookEditor>, cx: &mut VisualTestContext| {
            notebook.read_with(cx, |notebook, _| {
                matches!(notebook.get_selected_cell(), Some(Cell::Markdown(_)))
            })
        };
        select(&notebook, 1, cx);
        run(&notebook, cx, |notebook, window, cx| {
            notebook.change_cell_type(markdown_cell, window, cx)
        });
        assert!(is_markdown(&notebook, cx));
        assert_eq!(sources(&notebook, cx), ["one", "# two\ntext"]);
        assert_eq!(selected_index_in_command_mode(&notebook, cx), 1);
        assert_eq!(state(&notebook, cx), (true, false), "the change is unsaved");

        run(&notebook, cx, |notebook, window, cx| {
            notebook.change_cell_type(code_cell, window, cx)
        });
        assert!(!is_markdown(&notebook, cx));
        assert_eq!(sources(&notebook, cx), ["one", "# two\ntext"]);

        assert!(undo(&notebook, cx));
        assert!(is_markdown(&notebook, cx));
        assert!(undo(&notebook, cx));
        assert!(!is_markdown(&notebook, cx));
        assert_eq!(
            state(&notebook, cx),
            (false, false),
            "undo restores the cell the file has"
        );
    }

    /// The action that each platform's default keymap runs for `keys`, given what has
    /// the focus. Loading the real files also catches a misspelled action name.
    pub(in crate::notebook::notebook_ui) fn default_actions(
        keys: &'static str,
        contexts: &[&str],
        cx: &App,
    ) -> Vec<Option<&'static str>> {
        let input = keys
            .split(' ')
            .map(|key| Keystroke::parse(key).unwrap())
            .collect::<Vec<_>>();
        let contexts = contexts
            .iter()
            .map(|context| KeyContext::parse(context).unwrap())
            .collect::<Vec<_>>();
        ["macos", "linux", "windows"]
            .into_iter()
            .map(|platform| {
                let path = format!("keymaps/default-{platform}.json");
                // Partial, because this crate does not link every action in the files.
                let bindings = KeymapFile::load_asset_allow_partial_failure(&path, cx).unwrap();
                let (bindings, _) = Keymap::new(bindings).bindings_for_input(&input, &contexts);
                bindings.first().map(|binding| binding.action().name())
            })
            .collect()
    }

    pub(in crate::notebook::notebook_ui) const COMMAND_MODE: &[&str] =
        &["Workspace", "NotebookEditor notebook_mode=command"];
    pub(in crate::notebook::notebook_ui) const EDITING_A_CELL: &[&str] =
        &["Workspace", "NotebookEditor notebook_mode=edit", "Editor"];
    /// The kernel picker can be open while the notebook is in command mode.
    pub(in crate::notebook::notebook_ui) const KERNEL_PICKER: &[&str] = &[
        "Workspace",
        "NotebookEditor notebook_mode=command",
        "Picker",
        "Editor",
    ];

    #[gpui::test]
    fn test_default_keys_apply_only_in_command_mode(cx: &mut TestAppContext) {
        let keys = [
            ("a", "notebook::InsertCellAbove"),
            ("b", "notebook::InsertCellBelow"),
            ("x", "notebook::CutCell"),
            ("c", "notebook::CopyCell"),
            ("v", "notebook::PasteCellBelow"),
            ("shift-v", "notebook::PasteCellAbove"),
            ("z", "editor::Undo"),
            ("shift-z", "editor::Redo"),
            ("m", "notebook::ChangeCellToMarkdown"),
            ("y", "notebook::ChangeCellToCode"),
            ("j", "menu::SelectNext"),
            ("k", "menu::SelectPrevious"),
            ("i i", "notebook::InterruptKernel"),
            ("0 0", "notebook::RestartKernel"),
        ];
        cx.update(|cx| {
            for (keys, action) in keys {
                assert_eq!(
                    default_actions(keys, COMMAND_MODE, cx),
                    [Some(action); 3],
                    "{keys}"
                );
                assert_eq!(
                    default_actions(keys, EDITING_A_CELL, cx),
                    [None; 3],
                    "{keys}"
                );
                assert_eq!(
                    default_actions(keys, KERNEL_PICKER, cx),
                    [None; 3],
                    "{keys}"
                );
            }
            let delete = Some("notebook::DeleteCell");
            assert_eq!(default_actions("d d", COMMAND_MODE, cx), [delete; 3]);
            for contexts in [COMMAND_MODE, EDITING_A_CELL] {
                let run = Some("notebook::Run");
                assert_eq!(default_actions("ctrl-enter", contexts, cx), [run; 3]);
                let run_and_insert = Some("notebook::RunAndInsertBelow");
                assert_eq!(
                    default_actions("alt-enter", contexts, cx),
                    [run_and_insert; 3]
                );
            }
        });
    }

    #[gpui::test]
    fn test_completions_menu_keeps_enter_and_escape(cx: &mut TestAppContext) {
        let menu_open = &[
            "Workspace",
            "NotebookEditor notebook_mode=edit",
            "Editor menu showing_completions",
        ];
        cx.update(|cx| {
            for (keys, in_menu, in_cell) in [
                ("enter", "editor::ConfirmCompletion", "editor::Newline"),
                ("escape", "editor::Cancel", "notebook::EnterCommandMode"),
            ] {
                assert_eq!(default_actions(keys, menu_open, cx), [Some(in_menu); 3]);
                assert_eq!(
                    default_actions(keys, EDITING_A_CELL, cx),
                    [Some(in_cell); 3]
                );
            }
        });
    }

    /// Always suggests the same text at the cursor, until it is dismissed.
    struct FakeCopilot {
        suggestion: Option<&'static str>,
    }

    impl EditPredictionDelegate for FakeCopilot {
        fn name() -> &'static str {
            "fake-copilot"
        }

        fn display_name() -> &'static str {
            "Fake Copilot"
        }

        fn show_predictions_in_menu() -> bool {
            false
        }

        fn icons(&self, _: &App) -> EditPredictionIconSet {
            EditPredictionIconSet::new(IconName::Copilot)
        }

        fn is_enabled(&self, _: &Entity<language::Buffer>, _: language::Anchor, _: &App) -> bool {
            true
        }

        fn is_refreshing(&self, _: &App) -> bool {
            false
        }

        fn refresh(
            &mut self,
            _: Entity<language::Buffer>,
            _: language::Anchor,
            _: std::time::Duration,
            _: EditPredictionRequestTrigger,
            _: &mut Context<Self>,
        ) {
        }

        fn accept(&mut self, _: &mut Context<Self>) {}

        fn discard(&mut self, _: EditPredictionDiscardReason, _: &mut Context<Self>) {
            self.suggestion = None;
        }

        fn suggest(
            &mut self,
            _: &Entity<language::Buffer>,
            cursor: language::Anchor,
            _: &mut Context<Self>,
        ) -> Option<EditPrediction> {
            Some(EditPrediction::Local {
                id: None,
                edits: vec![(cursor..cursor, self.suggestion?.into())],
                cursor_position: None,
                edit_preview: None,
            })
        }
    }

    #[gpui::test]
    async fn test_escape_dismisses_a_suggestion_before_leaving_the_cell(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_json(&["one"], true), cx).await;
        run(&notebook, cx, |notebook, window, cx| {
            notebook.enter_edit_mode(&EnterEditMode, window, cx)
        });
        let editor = notebook.read_with(cx, |notebook, cx| {
            notebook.selected_cell_editor(cx).unwrap()
        });
        editor.update_in(cx, |editor, window, cx| {
            let copilot = cx.new(|_| FakeCopilot {
                suggestion: Some(" more"),
            });
            editor.set_edit_prediction_provider(
                Some(copilot.clone()),
                EditPredictionRequestTrigger::Other,
                window,
                cx,
            );
            // The editor asks for the suggestion when its provider changes.
            copilot.update(cx, |_, cx| cx.notify());
        });
        cx.run_until_parked();
        assert!(editor.read_with(cx, |editor, _| editor.has_active_edit_prediction()));

        // What escape runs in a cell, which `test_completions_menu_keeps_enter_and_escape`
        // checks in the keymaps.
        run(&notebook, cx, |notebook, window, cx| {
            notebook.handle_enter_command_mode(&EnterCommandMode, window, cx)
        });
        assert!(!editor.read_with(cx, |editor, _| editor.has_active_edit_prediction()));
        notebook.update_in(cx, |notebook, window, cx| {
            assert!(matches!(notebook.notebook_mode, NotebookMode::Edit));
            assert!(editor.focus_handle(cx).is_focused(window));
        });

        run(&notebook, cx, |notebook, window, cx| {
            notebook.handle_enter_command_mode(&EnterCommandMode, window, cx)
        });
        assert_eq!(selected_index_in_command_mode(&notebook, cx), 0);
        assert_eq!(sources(&notebook, cx), ["one"]);
    }

    /// Draws a notebook, and notes at each frame whether a suggestion was on screen.
    struct FrameRecorder {
        notebook: Entity<NotebookEditor>,
        editor: Entity<editor::Editor>,
        frames: std::rc::Rc<std::cell::RefCell<Vec<bool>>>,
    }

    impl Render for FrameRecorder {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.frames
                .borrow_mut()
                .push(self.editor.read(cx).has_active_edit_prediction());
            div().size_full().child(self.notebook.clone())
        }
    }

    #[gpui::test]
    async fn test_escape_redraws_without_the_suggestion_at_once(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_json(&["one"], true), cx).await;
        let editor = notebook.read_with(cx, |notebook, cx| {
            notebook.selected_cell_editor(cx).unwrap()
        });
        let frames = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|window, cx| {
            let bindings =
                KeymapFile::load_asset_allow_partial_failure("keymaps/default-macos.json", cx)
                    .unwrap();
            cx.bind_keys(bindings);
            window.replace_root(cx, |_, _| FrameRecorder {
                notebook: notebook.clone(),
                editor: editor.clone(),
                frames: frames.clone(),
            });
            window.activate_window();
            notebook.update(cx, |notebook, cx| {
                notebook.enter_edit_mode(&EnterEditMode, window, cx)
            });
        });
        editor.update_in(cx, |editor, window, cx| {
            let copilot = cx.new(|_| FakeCopilot {
                suggestion: Some(" more"),
            });
            editor.set_edit_prediction_provider(
                Some(copilot),
                EditPredictionRequestTrigger::Other,
                window,
                cx,
            );
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.move_to_end(&Default::default(), window, cx)
        });
        assert_eq!(frames.borrow().last(), Some(&true));
        frames.borrow_mut().clear();
        cx.update(|window, cx| {
            window.dispatch_keystroke(Keystroke::parse("escape").unwrap(), cx);
            assert!(
                !window.has_pending_keystrokes(),
                "escape must not wait for another key"
            );
        });
        // Leaving the cell instead also clears the suggestion, but only after the frame is
        // drawn and without asking for another, so it stayed on screen until something else
        // redrew the window.
        assert_eq!(frames.borrow().last(), Some(&false));
    }

    #[gpui::test]
    fn test_command_mode_formats_the_notebook(cx: &mut TestAppContext) {
        let contexts = &["Workspace", "NotebookEditor notebook_mode=command"];
        cx.update(|cx| {
            for (keys, action) in [
                (
                    ["cmd-shift-i", "ctrl-shift-i", "shift-alt-f"],
                    "editor::Format",
                ),
                (["alt-shift-o"; 3], "editor::OrganizeImports"),
            ] {
                for (index, key) in keys.into_iter().enumerate() {
                    assert_eq!(
                        default_actions(key, contexts, cx)[index],
                        Some(action),
                        "{key} in keymap {index}"
                    );
                }
            }
        });
    }

    #[gpui::test]
    fn test_code_actions_menu_keeps_enter_and_escape(cx: &mut TestAppContext) {
        let menu_open = &[
            "Workspace",
            "NotebookEditor notebook_mode=edit",
            "Editor menu showing_code_actions",
        ];
        cx.update(|cx| {
            for (keys, action) in [
                ("enter", "editor::ConfirmCodeAction"),
                ("escape", "editor::Cancel"),
            ] {
                assert_eq!(default_actions(keys, menu_open, cx), [Some(action); 3]);
            }
        });
    }

    #[gpui::test]
    fn test_rename_box_keeps_enter_and_escape(cx: &mut TestAppContext) {
        let rename_box = &[
            "Workspace",
            "NotebookEditor notebook_mode=edit",
            "Editor mode=full renaming",
            "Editor mode=single_line",
        ];
        cx.update(|cx| {
            for (keys, action) in [
                ("enter", "editor::ConfirmRename"),
                ("escape", "editor::Cancel"),
            ] {
                assert_eq!(default_actions(keys, rename_box, cx), [Some(action); 3]);
            }
        });
    }

    /// The kernel picker is drawn inside the notebook, and its query is an editor just
    /// as a cell is, so a notebook binding has to exclude the picker to stay out of it.
    /// When enter did not, it added a line to the query instead of choosing the kernel.
    #[gpui::test]
    fn test_kernel_picker_keeps_its_keys(cx: &mut TestAppContext) {
        const KERNEL_PICKER_WHILE_EDITING: &[&str] = &[
            "Workspace",
            "NotebookEditor notebook_mode=edit",
            "Picker",
            "Editor",
        ];
        cx.update(|cx| {
            for contexts in [KERNEL_PICKER, KERNEL_PICKER_WHILE_EDITING] {
                for (keys, action) in [
                    ("enter", "menu::Confirm"),
                    ("escape", "menu::Cancel"),
                    ("up", "menu::SelectPrevious"),
                    ("down", "menu::SelectNext"),
                ] {
                    assert_eq!(
                        default_actions(keys, contexts, cx),
                        [Some(action); 3],
                        "{keys}"
                    );
                }
                for keys in [
                    "shift-enter",
                    "ctrl-enter",
                    "cmd-enter",
                    "ctrl-shift-enter",
                    "cmd-shift-enter",
                    "alt-enter",
                    "alt-up",
                    "alt-down",
                    "d d",
                ] {
                    for action in default_actions(keys, contexts, cx).into_iter().flatten() {
                        assert!(!action.starts_with("notebook::"), "{keys} runs {action}");
                    }
                }
            }

            // Vim's command-mode letters must not be taken from the query either.
            let vim = KeymapFile::load_asset_allow_partial_failure("keymaps/vim.json", cx).unwrap();
            let vim = Keymap::new(vim);
            let vim_binds = |key: &'static str, contexts: &[&str]| {
                let input = [Keystroke::parse(key).unwrap()];
                let contexts = contexts
                    .iter()
                    .map(|context| KeyContext::parse(context).unwrap())
                    .collect::<Vec<_>>();
                !vim.bindings_for_input(&input, &contexts).0.is_empty()
            };
            for key in ["j", "k", "i", "a"] {
                assert!(vim_binds(key, COMMAND_MODE), "{key}");
                assert!(!vim_binds(key, KERNEL_PICKER), "{key}");
            }
        });
    }
}
