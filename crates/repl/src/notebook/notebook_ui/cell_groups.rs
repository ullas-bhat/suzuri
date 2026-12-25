//! Run groups: sets of code cells that run together, wherever they are in the
//! notebook. A cell can be in any of three groups.
//!
//! A cell's groups are saved in its metadata, in the form that VS Code's Jupyter
//! PowerToys uses, so notebooks keep their groups between the two. For a cell in
//! groups 1 and 3 that is `"notebookRunGroups": { "groupValue": "13" }`.

use super::*;
use nbformat::v4::CellMetadata;
use ui::{ContextMenu, PopoverMenu};

const METADATA_KEY: &str = "notebookRunGroups";
const GROUP_VALUE_KEY: &str = "groupValue";

actions!(
    notebook,
    [
        /// Adds the current cell to run group 1, or removes it.
        ToggleCellInRunGroup1,
        /// Adds the current cell to run group 2, or removes it.
        ToggleCellInRunGroup2,
        /// Adds the current cell to run group 3, or removes it.
        ToggleCellInRunGroup3,
        /// Runs every cell in run group 1.
        ExecuteRunGroup1,
        /// Runs every cell in run group 2.
        ExecuteRunGroup2,
        /// Runs every cell in run group 3.
        ExecuteRunGroup3,
    ]
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::notebook) enum RunGroup {
    One,
    Two,
    Three,
}

impl RunGroup {
    const ALL: [Self; 3] = [Self::One, Self::Two, Self::Three];

    fn digit(self) -> char {
        match self {
            Self::One => '1',
            Self::Two => '2',
            Self::Three => '3',
        }
    }

    fn label(self) -> String {
        format!("Group {}", self.digit())
    }

    fn toggle_action(self) -> Box<dyn gpui::Action> {
        match self {
            Self::One => Box::new(ToggleCellInRunGroup1),
            Self::Two => Box::new(ToggleCellInRunGroup2),
            Self::Three => Box::new(ToggleCellInRunGroup3),
        }
    }

    fn execute_action(self) -> Box<dyn gpui::Action> {
        match self {
            Self::One => Box::new(ExecuteRunGroup1),
            Self::Two => Box::new(ExecuteRunGroup2),
            Self::Three => Box::new(ExecuteRunGroup3),
        }
    }
}

/// The groups a cell's metadata puts it in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::notebook) struct RunGroups([bool; RunGroup::ALL.len()]);

impl RunGroups {
    pub(in crate::notebook) fn of(metadata: &CellMetadata) -> Self {
        let value = group_value(metadata);
        Self(RunGroup::ALL.map(|group| value.contains(group.digit())))
    }

    fn iter(self) -> impl Iterator<Item = RunGroup> {
        RunGroup::ALL
            .into_iter()
            .zip(self.0)
            .filter_map(|(group, is_member)| is_member.then_some(group))
    }

    fn contains(self, group: RunGroup) -> bool {
        self.iter().any(|member| member == group)
    }
}

fn group_value(metadata: &CellMetadata) -> &str {
    metadata
        .additional
        .get(METADATA_KEY)
        .and_then(|groups| groups.get(GROUP_VALUE_KEY))
        .and_then(|value| value.as_str())
        .unwrap_or_default()
}

/// Adds the cell to the group or removes it, keeping anything else stored beside its
/// groups. A cell in no group is left without the key.
pub(in crate::notebook) fn toggle_run_group(metadata: &mut CellMetadata, group: RunGroup) {
    let digit = group.digit();
    let mut value: Vec<char> = group_value(metadata).chars().collect();
    if value.contains(&digit) {
        value.retain(|other| *other != digit);
    } else {
        value.push(digit);
        value.sort_unstable();
    }

    let mut groups = match metadata.additional.remove(METADATA_KEY) {
        Some(serde_json::Value::Object(groups)) => groups,
        _ => Default::default(),
    };
    if value.is_empty() {
        groups.remove(GROUP_VALUE_KEY);
    } else {
        let value: String = value.into_iter().collect();
        groups.insert(GROUP_VALUE_KEY.to_string(), value.into());
    }
    if !groups.is_empty() {
        metadata
            .additional
            .insert(METADATA_KEY.to_string(), groups.into());
    }
}

/// Listens for this module's actions on the notebook's root element.
pub(super) fn register_actions(element: Div, cx: &mut Context<NotebookEditor>) -> Div {
    element
        .on_action(cx.listener(|this, _: &ToggleCellInRunGroup1, _, cx| {
            this.toggle_selected_cell_in_group(RunGroup::One, cx)
        }))
        .on_action(cx.listener(|this, _: &ToggleCellInRunGroup2, _, cx| {
            this.toggle_selected_cell_in_group(RunGroup::Two, cx)
        }))
        .on_action(cx.listener(|this, _: &ToggleCellInRunGroup3, _, cx| {
            this.toggle_selected_cell_in_group(RunGroup::Three, cx)
        }))
        .on_action(cx.listener(|this, _: &ExecuteRunGroup1, window, cx| {
            this.execute_run_group(RunGroup::One, window, cx)
        }))
        .on_action(cx.listener(|this, _: &ExecuteRunGroup2, window, cx| {
            this.execute_run_group(RunGroup::Two, window, cx)
        }))
        .on_action(cx.listener(|this, _: &ExecuteRunGroup3, window, cx| {
            this.execute_run_group(RunGroup::Three, window, cx)
        }))
}

impl NotebookEditor {
    /// Only code cells run, so only they can be in a group.
    fn toggle_selected_cell_in_group(&mut self, group: RunGroup, cx: &mut Context<Self>) {
        let Some(Cell::Code(cell)) = self.get_selected_cell() else {
            return;
        };
        cell.update(cx, |cell, cx| cell.toggle_run_group(group, cx));
        cx.emit(());
        cx.notify();
    }

    /// The code cells in the group, in notebook order.
    fn cells_in_run_group(&self, group: RunGroup, cx: &App) -> Vec<CellId> {
        self.cell_order
            .iter()
            .filter(|id| match self.cell_map.get(id) {
                Some(Cell::Code(cell)) => cell.read(cx).run_groups().contains(group),
                _ => false,
            })
            .cloned()
            .collect()
    }

    fn execute_run_group(&mut self, group: RunGroup, window: &mut Window, cx: &mut Context<Self>) {
        for cell_id in self.cells_in_run_group(group, cx) {
            self.execute_cell(cell_id, window, cx);
        }
    }

    /// The cell with a button above it for each group it is in, which runs the group.
    pub(super) fn render_cell_with_run_groups(
        &self,
        cell: &Entity<super::super::CodeCell>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let groups = cell.read(cx).run_groups();
        if groups == RunGroups::default() {
            return cell.clone().into_any_element();
        }

        let cell_id = cell.read(cx).id().to_string();
        let buttons = groups
            .iter()
            .map(|group| {
                let focus_handle = self.focus_handle.clone();
                Button::new(
                    SharedString::from(format!("run-group-{}-{cell_id}", group.digit())),
                    group.label(),
                )
                .label_size(LabelSize::XSmall)
                .color(Color::Muted)
                .start_icon(
                    Icon::new(IconName::PlayFilled)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .tooltip(move |_, cx| {
                    Tooltip::for_action_in(
                        format!("Run every cell in group {}", group.digit()),
                        group.execute_action().as_ref(),
                        &focus_handle,
                        cx,
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.execute_run_group(group, window, cx);
                }))
            })
            .collect::<Vec<_>>();

        v_flex()
            .w_full()
            .child(
                h_flex()
                    .pt_1()
                    .pl(px(GUTTER_WIDTH + MEDIUM_SPACING_SIZE))
                    .gap_1()
                    .children(buttons),
            )
            .child(cell.clone())
            .into_any_element()
    }

    /// The menu in the notebook's controls that assigns the current cell to groups and
    /// runs them.
    pub(super) fn render_run_groups_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let notebook = cx.weak_entity();
        PopoverMenu::new("run-groups-menu")
            .trigger_with_tooltip(
                IconButton::new("run-groups", IconName::Blocks).width(px(CONTROL_SIZE)),
                Tooltip::text("Run groups"),
            )
            .anchor(gpui::Anchor::TopRight)
            .menu(move |window, cx| {
                let notebook = notebook.upgrade()?;
                Some(Self::build_run_groups_menu(notebook, window, cx))
            })
    }

    fn build_run_groups_menu(
        notebook: Entity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<ContextMenu> {
        let this = notebook.read(cx);
        let focus_handle = this.focus_handle.clone();
        let selected_cell_groups = match this.get_selected_cell() {
            Some(Cell::Code(cell)) => Some(cell.read(cx).run_groups()),
            _ => None,
        };
        let cell_counts = RunGroup::ALL.map(|group| this.cells_in_run_group(group, cx).len());

        ContextMenu::build(window, cx, move |mut menu, _, _| {
            menu = menu.context(focus_handle).header("Current Cell");
            for group in RunGroup::ALL {
                let notebook = notebook.clone();
                menu = menu.toggleable_entry_disabled_when(
                    group.label(),
                    selected_cell_groups.is_some_and(|groups| groups.contains(group)),
                    selected_cell_groups.is_none(),
                    IconPosition::Start,
                    Some(group.toggle_action()),
                    move |_, cx| {
                        notebook
                            .update(cx, |this, cx| this.toggle_selected_cell_in_group(group, cx))
                    },
                );
            }
            menu = menu.separator().header("Run");
            for (group, cell_count) in RunGroup::ALL.into_iter().zip(cell_counts) {
                let notebook = notebook.clone();
                let cells = if cell_count == 1 { "cell" } else { "cells" };
                menu = menu.toggleable_entry_disabled_when(
                    format!("{} ({cell_count} {cells})", group.label()),
                    false,
                    cell_count == 0,
                    IconPosition::Start,
                    Some(group.execute_action()),
                    move |window, cx| {
                        notebook.update(cx, |this, cx| this.execute_run_group(group, window, cx))
                    },
                );
            }
            menu
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::disk_sync::tests::{notebook_json, open_notebook, state};
    use super::*;
    use gpui::{KeyContext, Keymap, Keystroke, TestAppContext, VisualTestContext};
    use settings::KeymapFile;

    fn metadata(json: serde_json::Value) -> CellMetadata {
        serde_json::from_value(json).unwrap()
    }

    fn toggle(
        notebook: &Entity<NotebookEditor>,
        index: usize,
        group: RunGroup,
        cx: &mut VisualTestContext,
    ) {
        notebook.update(cx, |notebook, cx| {
            notebook.selected_cell_index = index;
            notebook.toggle_selected_cell_in_group(group, cx);
        });
    }

    fn sources_in_group(
        notebook: &Entity<NotebookEditor>,
        group: RunGroup,
        cx: &VisualTestContext,
    ) -> Vec<String> {
        notebook.read_with(cx, |notebook, cx| {
            notebook
                .cells_in_run_group(group, cx)
                .iter()
                .map(|id| notebook.cell_map[id].current_source(cx))
                .collect()
        })
    }

    #[test]
    fn test_metadata_matches_jupyter_powertoys() {
        let mut cell = metadata(serde_json::json!({
            "tags": ["kept"],
            "notebookRunGroups": { "groupValue": "31", "other": true },
        }));
        let groups = RunGroups::of(&cell);
        assert!(groups.contains(RunGroup::One));
        assert!(!groups.contains(RunGroup::Two));
        assert!(groups.contains(RunGroup::Three));

        toggle_run_group(&mut cell, RunGroup::Two);
        toggle_run_group(&mut cell, RunGroup::One);
        assert_eq!(
            serde_json::to_value(&cell).unwrap(),
            serde_json::json!({
                "tags": ["kept"],
                "notebookRunGroups": { "groupValue": "23", "other": true },
            })
        );
    }

    #[test]
    fn test_a_cell_in_no_group_has_no_metadata() {
        let mut cell = CellMetadata::default();
        toggle_run_group(&mut cell, RunGroup::One);
        assert!(RunGroups::of(&cell).contains(RunGroup::One));
        toggle_run_group(&mut cell, RunGroup::One);
        assert_eq!(serde_json::to_value(&cell).unwrap(), serde_json::json!({}));

        let mut malformed = metadata(serde_json::json!({ "notebookRunGroups": 7 }));
        assert_eq!(RunGroups::of(&malformed), RunGroups::default());
        toggle_run_group(&mut malformed, RunGroup::One);
        assert!(RunGroups::of(&malformed).contains(RunGroup::One));
    }

    #[gpui::test]
    async fn test_groups_hold_scattered_cells_in_notebook_order(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) =
            open_notebook(notebook_json(&["one", "two", "three"], true), cx).await;
        toggle(&notebook, 2, RunGroup::One, cx);
        toggle(&notebook, 0, RunGroup::One, cx);
        toggle(&notebook, 0, RunGroup::Two, cx);
        assert_eq!(
            sources_in_group(&notebook, RunGroup::One, cx),
            ["one", "three"]
        );
        assert_eq!(sources_in_group(&notebook, RunGroup::Two, cx), ["one"]);
        assert!(sources_in_group(&notebook, RunGroup::Three, cx).is_empty());

        toggle(&notebook, 0, RunGroup::One, cx);
        assert_eq!(sources_in_group(&notebook, RunGroup::One, cx), ["three"]);
    }

    #[gpui::test]
    async fn test_running_a_group_runs_only_its_cells(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) =
            open_notebook(notebook_json(&["one", "two", "three"], true), cx).await;
        toggle(&notebook, 0, RunGroup::One, cx);
        toggle(&notebook, 2, RunGroup::One, cx);
        notebook.update_in(cx, |notebook, window, cx| {
            // A kernel that failed to launch reports so on every cell asked to run.
            notebook.kernel = Kernel::ErroredLaunch("no kernel in tests".to_string());
            notebook.execute_run_group(RunGroup::One, window, cx);
            let ran = notebook
                .cell_order
                .iter()
                .map(|id| match &notebook.cell_map[id] {
                    Cell::Code(cell) => cell.read(cx).has_outputs(),
                    _ => false,
                })
                .collect::<Vec<_>>();
            assert_eq!(ran, [true, false, true]);
        });
    }

    #[gpui::test]
    async fn test_a_group_change_is_unsaved_until_saved_and_survives_reopening(
        cx: &mut TestAppContext,
    ) {
        let (_, project, notebook, cx) =
            open_notebook(notebook_json(&["one", "two"], true), cx).await;
        toggle(&notebook, 1, RunGroup::Two, cx);
        assert_eq!(state(&notebook, cx), (true, false));
        toggle(&notebook, 1, RunGroup::Two, cx);
        assert_eq!(
            state(&notebook, cx),
            (false, false),
            "back to what is saved"
        );

        toggle(&notebook, 1, RunGroup::Two, cx);
        notebook
            .update_in(cx, |notebook, window, cx| {
                notebook.save(SaveOptions::default(), project.clone(), window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(state(&notebook, cx), (false, false));

        let project_path = notebook.read_with(cx, |notebook, cx| {
            notebook.notebook_item.read(cx).project_path.clone()
        });
        let item = cx
            .update(|_, cx| {
                <NotebookItem as project::ProjectItem>::try_open(&project, &project_path, cx)
                    .unwrap()
            })
            .await
            .unwrap();
        let reopened =
            cx.update(|window, cx| cx.new(|cx| NotebookEditor::new(project, item, window, cx)));
        cx.run_until_parked();
        assert_eq!(sources_in_group(&reopened, RunGroup::Two, cx), ["two"]);
        assert_eq!(state(&reopened, cx), (false, false));
    }

    /// The action that each platform's default keymap runs for `keys`, given what has
    /// the focus. Loading the real files also catches a misspelled action name.
    fn default_actions(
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

    const COMMAND_MODE: &[&str] = &["Workspace", "NotebookEditor notebook_mode=command"];
    const EDITING_A_CELL: &[&str] = &["Workspace", "NotebookEditor notebook_mode=edit", "Editor"];
    /// The kernel picker can be open while the notebook is in command mode.
    const KERNEL_PICKER: &[&str] = &[
        "Workspace",
        "NotebookEditor notebook_mode=command",
        "Picker",
        "Editor",
    ];

    #[gpui::test]
    fn test_default_keys_apply_only_in_command_mode(cx: &mut TestAppContext) {
        let keys = [
            ("g 1", "notebook::ToggleCellInRunGroup1"),
            ("g 2", "notebook::ToggleCellInRunGroup2"),
            ("g 3", "notebook::ToggleCellInRunGroup3"),
            ("r 1", "notebook::ExecuteRunGroup1"),
            ("r 2", "notebook::ExecuteRunGroup2"),
            ("r 3", "notebook::ExecuteRunGroup3"),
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
        });
    }
}
