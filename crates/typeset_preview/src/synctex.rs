//! Jumping between LaTeX source and the compiled PDF.
//!
//! TeX, run with `-synctex=1`, writes `<name>.synctex.gz` beside the PDF: a map
//! between source lines and page positions. The `synctex` program that ships
//! with TeX Live answers questions about that map, so this module runs it
//! rather than parsing the file.
//!
//! - Source to PDF: `ShowInPdf` runs `synctex view` for the cursor's line, and
//!   the PDF viewer scrolls to the answer.
//! - PDF to source: the viewer reports a Cmd-click, `synctex edit` names the
//!   file and line, and the editor goes there.
//!
//! Positions come from the last compile, so they drift by however many lines
//! were added or removed since.

use std::any::TypeId;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use editor::Editor;
use gpui::{App, AppContext as _, Context, DispatchPhase, Entity, TaskExt as _, Window};
use language::Point;
use pdf_viewer::{PageArea, PdfViewEvent, PdfViewer};
use project::ProjectPath;
use util::ResultExt as _;
use workspace::{Pane, SplitDirection, Workspace};
use zed_actions::preview::latex::ShowInPdf;

use super::{
    LiveCompileRegistry, TLMGR_LOCK, Typesetter, editor_file_path, exe, open_pdf_in_new_split,
    run_texlive_tool, show_toast, tinytex_installed, typesetter_for,
};

const NOT_COMPILED_MESSAGE: &str =
    "Open the live PDF preview first. It links the LaTeX source to the PDF.";

/// A line of a source file, counted from 1 as TeX does.
#[derive(Clone, Debug, PartialEq)]
struct SourceLine {
    path: PathBuf,
    line: u32,
}

pub(super) fn init(cx: &mut App) {
    cx.observe_new(|_: &mut PdfViewer, window, cx: &mut Context<PdfViewer>| {
        let Some(window) = window else {
            return;
        };
        let viewer = cx.entity();
        cx.subscribe_in(&viewer, window, |viewer, entity, event, window, cx| {
            if let PdfViewEvent::SourceRequested { page_index, x, y } = event {
                let pdf = viewer.pdf_path(cx).to_path_buf();
                show_source(pdf, entity.clone(), *page_index, *x, *y, window, cx);
            }
        })
        .detach();
    })
    .detach();
}

/// Offers `ShowInPdf` on LaTeX files only. The listener is added per frame, and
/// not at all for other files, so that menus can tell where the action applies.
pub(super) fn register_editor(editor: &mut Editor) {
    editor
        .register_action_renderer(|editor, window, cx| {
            let is_latex = editor_file_path(editor, cx)
                .is_some_and(|path| typesetter_for(&path) == Some(Typesetter::Latex));
            if !is_latex {
                return;
            }
            let weak_editor = cx.weak_entity();
            window.on_action(TypeId::of::<ShowInPdf>(), move |_, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let request = weak_editor
                    .update(cx, |editor, cx| {
                        let snapshot = editor.display_snapshot(cx);
                        let cursor = editor.selections.newest::<Point>(&snapshot).head();
                        let source = SourceLine {
                            path: editor_file_path(editor, cx)?,
                            line: cursor.row + 1,
                        };
                        Some((editor.workspace()?, source))
                    })
                    .log_err()
                    .flatten();
                if let Some((workspace, source)) = request {
                    workspace.update(cx, |workspace, cx| {
                        show_in_pdf(workspace, source, window, cx);
                    });
                }
            });
        })
        .detach();
}

fn show_in_pdf(
    workspace: &mut Workspace,
    source: SourceLine,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let candidates = candidate_pdfs(workspace, &source.path, cx);
    let search = cx.background_spawn(async move {
        let compiled: Vec<_> = candidates
            .into_iter()
            .filter(|pdf| has_synctex_file(pdf))
            .collect();
        if compiled.is_empty() {
            anyhow::bail!(NOT_COMPILED_MESSAGE);
        }
        let program = synctex_program().await?;
        for pdf in compiled {
            if let Some(area) = find_in_pdf(&program, &pdf, &source).await? {
                return Ok((pdf, area));
            }
        }
        anyhow::bail!("This file is not part of a compiled PDF. Preview the main .tex file first.")
    });
    cx.spawn_in(window, async move |workspace, cx| {
        let found = search.await;
        workspace
            .update_in(cx, |workspace, window, cx| match found {
                Ok((pdf, area)) => reveal_in_viewer(workspace, pdf, area, window, cx),
                Err(error) => show_toast(workspace, &format!("{error:#}"), cx),
            })
            .log_err();
    })
    .detach();
}

/// The PDFs that may contain `source`, likeliest first. A chapter pulled in
/// with `\input` has no PDF of its own, so every PDF that is open or being
/// previewed is asked. One on screen beats one that is only on disk, which may
/// be left over from compiling the chapter alone.
fn candidate_pdfs(workspace: &Workspace, source: &Path, cx: &App) -> Vec<PathBuf> {
    let own_pdf = source.with_extension("pdf");
    let mut open: Vec<_> = workspace
        .items_of_type::<PdfViewer>(cx)
        .map(|viewer| viewer.read(cx).pdf_path(cx).to_path_buf())
        .collect();
    open.sort_by_key(|pdf| *pdf != own_pdf);
    let previewed = cx
        .global::<LiveCompileRegistry>()
        .enabled
        .iter()
        .map(|path| path.with_extension("pdf"));

    let mut candidates = Vec::new();
    for pdf in open.into_iter().chain([own_pdf]).chain(previewed) {
        if !candidates.contains(&pdf) {
            candidates.push(pdf);
        }
    }
    candidates
}

fn reveal_in_viewer(
    workspace: &mut Workspace,
    pdf: PathBuf,
    area: PageArea,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let open_viewer = workspace
        .items_of_type::<PdfViewer>(cx)
        .find(|viewer| viewer.read(cx).pdf_path(cx) == pdf);
    if let Some(viewer) = open_viewer {
        // Brings the tab forward but leaves the cursor in the source.
        workspace.activate_item(&viewer, false, false, window, cx);
        viewer.update(cx, |viewer, cx| viewer.show_area(area, cx));
        return;
    }
    let Some(open) = open_pdf_in_new_split(workspace, &pdf, window, cx) else {
        return;
    };
    cx.spawn(async move |_, cx| {
        let item = open.await?;
        let viewer = item
            .downcast::<PdfViewer>()
            .context("the PDF did not open in the PDF viewer")?;
        viewer.update(cx, |viewer, cx| viewer.show_area(area, cx));
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

fn show_source(
    pdf: PathBuf,
    viewer: Entity<PdfViewer>,
    page_index: usize,
    x: f32,
    y: f32,
    window: &mut Window,
    cx: &mut Context<PdfViewer>,
) {
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return;
    };
    let search = cx.background_spawn(async move {
        if !has_synctex_file(&pdf) {
            // Most PDFs were never LaTeX here, and a Cmd-click on one of those
            // should do nothing rather than complain.
            anyhow::ensure!(!pdf.with_extension("tex").exists(), NOT_COMPILED_MESSAGE);
            return Ok(None);
        }
        let program = synctex_program().await?;
        find_source(&program, &pdf, page_index, x, y).await
    });
    let workspace = workspace.downgrade();
    cx.spawn_in(window, async move |_, cx| {
        let found = search.await;
        workspace
            .update_in(cx, |workspace, window, cx| match found {
                Ok(Some(source)) => open_source(workspace, source, &viewer, window, cx),
                Ok(None) => {}
                Err(error) => show_toast(workspace, &format!("{error:#}"), cx),
            })
            .log_err();
    })
    .detach();
}

fn open_source(
    workspace: &mut Workspace,
    source: SourceLine,
    viewer: &Entity<PdfViewer>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let position = Point::new(source.line.saturating_sub(1), 0);
    let open_editor = workspace.items_of_type::<Editor>(cx).find(|editor| {
        editor_file_path(editor.read(cx), cx).is_some_and(|path| path == source.path)
    });
    if let Some(editor) = open_editor {
        workspace.activate_item(&editor, true, true, window, cx);
        editor.update(cx, |editor, cx| {
            editor.go_to_singleton_buffer_point(position, window, cx);
        });
        return;
    }

    let pane = source_pane(workspace, viewer, window, cx).downgrade();
    let worktree = workspace.project().update(cx, |project, cx| {
        project.find_or_create_worktree(&source.path, false, cx)
    });
    cx.spawn_in(window, async move |workspace, cx| {
        let (worktree, path) = worktree.await?;
        let open = workspace.update_in(cx, |workspace, window, cx| {
            let worktree_id = worktree.read(cx).id();
            let project_path = ProjectPath { worktree_id, path };
            workspace.open_path(project_path, Some(pane), true, window, cx)
        })?;
        let editor = open
            .await?
            .downcast::<Editor>()
            .context("the source did not open in an editor")?;
        editor.update_in(cx, |editor, window, cx| {
            editor.go_to_singleton_buffer_point_silently(position, window, cx);
        })
    })
    .detach_and_log_err(cx);
}

/// Where to open a source file that is not open yet: beside the PDF, never on
/// top of it. Prefers a pane that already holds an editor.
fn source_pane(
    workspace: &mut Workspace,
    viewer: &Entity<PdfViewer>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<Pane> {
    let pdf_pane = workspace
        .pane_for(viewer)
        .unwrap_or_else(|| workspace.active_pane().clone());
    let editor_pane = workspace
        .panes()
        .iter()
        .filter(|pane| **pane != pdf_pane)
        .find(|pane| pane.read(cx).items_of_type::<Editor>().next().is_some())
        .cloned();
    editor_pane.unwrap_or_else(|| workspace.split_pane(pdf_pane, SplitDirection::Left, window, cx))
}

/// Whether TeX left a SyncTeX file beside `pdf`. The uncompressed form is what
/// `-synctex=-1` writes, which an external compile command may be using.
pub(super) fn has_synctex_file(pdf: &Path) -> bool {
    ["synctex.gz", "synctex"]
        .iter()
        .any(|extension| pdf.with_extension(extension).exists())
}

/// The `synctex` program: the user's own, or the managed TeX Live's, installing
/// it there if that minimal distribution came without it.
async fn synctex_program() -> Result<PathBuf> {
    if let Ok(program) = which::which("synctex") {
        return Ok(program);
    }
    let bin = tinytex_installed()
        .context("The synctex program was not found. It comes with TeX Live and MacTeX.")?;
    let program = bin.join(exe("synctex"));
    if !program.exists() {
        let _guard = TLMGR_LOCK.lock().await;
        run_texlive_tool(&bin, "tlmgr", &["install".into(), "synctex".into()]).await?;
    }
    anyhow::ensure!(program.exists(), "TeX Live has no synctex program");
    Ok(program)
}

async fn run_synctex(program: &Path, arguments: &[String]) -> Result<String> {
    let output = util::command::new_command(program)
        .args(arguments)
        .output()
        .await
        .with_context(|| format!("running {}", program.display()))?;
    // The exit status says nothing: it is 0 even when there is no answer.
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn find_in_pdf(program: &Path, pdf: &Path, source: &SourceLine) -> Result<Option<PageArea>> {
    // `synctex` compares paths as text, and TeX records the real one, so a
    // project opened through a symbolic link only matches once resolved.
    let mut paths = vec![source.path.clone()];
    if let Ok(real_path) = source.path.canonicalize()
        && real_path != source.path
    {
        paths.push(real_path);
    }
    for path in paths {
        let arguments = [
            "view".into(),
            "-i".into(),
            // Column 0, since TeX does not record columns.
            format!("{}:0:{}", source.line, path.display()),
            "-o".into(),
            pdf.display().to_string(),
        ];
        let output = run_synctex(program, &arguments).await?;
        if let Some(area) = parse_view(&output) {
            return Ok(Some(area));
        }
    }
    Ok(None)
}

async fn find_source(
    program: &Path,
    pdf: &Path,
    page_index: usize,
    x: f32,
    y: f32,
) -> Result<Option<SourceLine>> {
    let arguments = [
        "edit".into(),
        "-o".into(),
        format!("{}:{x}:{y}:{}", page_index + 1, pdf.display()),
    ];
    let output = run_synctex(program, &arguments).await?;
    Ok(parse_edit(&output, pdf))
}

/// The value of the first `key:` line, which belongs to the best match:
/// `synctex` lists every match, best first.
fn field<'a>(output: &'a str, key: &str) -> Option<&'a str> {
    output
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
        .map(str::trim)
}

/// Reads the answer of `synctex view`: a page and a box on it, in PDF points
/// from the page's top-left corner. `v` is the bottom of the box.
fn parse_view(output: &str) -> Option<PageArea> {
    let number = |key| field(output, key)?.parse::<f32>().ok();
    let page = field(output, "Page")?.parse::<usize>().ok()?;
    let (left, bottom) = (number("h")?, number("v")?);
    let (width, height) = (number("W")?, number("H")?);
    Some(PageArea {
        page_index: page.checked_sub(1)?,
        left,
        // Some matches are points or hairlines; keep the highlight visible.
        top: bottom - height.max(8.0),
        right: left + width.max(20.0),
        // The box ends at the baseline, above the tails of letters like "g".
        bottom: bottom + 2.0,
    })
}

/// Reads the answer of `synctex edit`: a file and a line in it.
fn parse_edit(output: &str, pdf: &Path) -> Option<SourceLine> {
    let line = field(output, "Line")?.parse().ok()?;
    let directory = pdf.parent()?;
    // TeX writes paths such as `/paper/./chapters/intro.tex`.
    let path = util::paths::normalize_path(&directory.join(field(output, "Input")?));
    // The reverse of what `find_in_pdf` does for symbolic links: name the file
    // the way the project does, or it would open as a second copy.
    let path = directory
        .canonicalize()
        .ok()
        .and_then(|real_directory| Some(directory.join(path.strip_prefix(real_directory).ok()?)))
        .unwrap_or(path);
    Some(SourceLine { path, line })
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::SelectionEffects;
    use fs::FakeFs;
    use gpui::{Modifiers, Pixels, TestAppContext, VisualTestContext, px};
    use project::Project;
    use settings::LatexEngine;
    use std::time::Duration;
    use workspace::{AppState, Item as _, MultiWorkspace};

    /// Captured from `synctex` 1.5, which lists the best match first.
    #[test]
    fn view_reads_the_first_match() {
        let output = "This is SyncTeX command line utility, version 1.5\n\
                      SyncTeX result begin\n\
                      Output:/paper/main.pdf\n\
                      Page:2\nx:179.707260\ny:636.881714\n\
                      h:133.768356\nv:638.818909\nW:343.711060\nH:8.855677\n\
                      before:\noffset:-1\nmiddle:\nafter:\n\
                      Output:/paper/main.pdf\n\
                      Page:3\nx:1\ny:1\nh:1\nv:1\nW:1\nH:1\n\
                      SyncTeX result end\n";
        let area = parse_view(output).expect("a match");
        assert_eq!(area.page_index, 1);
        assert_eq!(area.left, 133.768356);
        assert_eq!(area.right, 133.768356 + 343.711060);
        assert!(area.top < 636.0 && area.bottom > 638.0);
    }

    #[test]
    fn no_match_reads_as_none() {
        let output = "This is SyncTeX command line utility, version 1.5\n\
                      SyncTeX Warning: No tag for /paper/nope.tex\n";
        assert_eq!(parse_view(output), None);
        assert_eq!(parse_edit(output, Path::new("/paper/main.pdf")), None);
    }

    #[test]
    fn edit_names_the_file_without_the_dot_tex_adds() {
        let output = "SyncTeX result begin\n\
                      Output:/paper/main.pdf\n\
                      Input:/paper/./chapters/intro.tex\n\
                      Line:3\nColumn:-1\nOffset:0\nContext:\n\
                      SyncTeX result end\n";
        assert_eq!(
            parse_edit(output, Path::new("/paper/main.pdf")),
            Some(SourceLine {
                path: PathBuf::from("/paper/chapters/intro.tex"),
                line: 3
            })
        );
    }

    const MAIN: &str = "\\documentclass{article}\n\\begin{document}\n\\section{First}\nThe first page.\n\\newpage\n\\input{chapters/intro}\n\\end{document}\n";
    const INTRO: &str =
        "\\section{Intro}\n\nThe second page, from another file.\n\n% https://example.com\n";

    /// A paper split over two files, in a folder whose name has a space.
    /// `None` where TeX is not installed (CI).
    fn write_paper(directory: &Path) -> Option<PathBuf> {
        for program in ["latexmk", "pdflatex", "synctex"] {
            which::which(program).ok()?;
        }
        let paper = directory.join("my paper");
        std::fs::create_dir_all(paper.join("chapters")).expect("creating the folders");
        std::fs::write(paper.join("main.tex"), MAIN).expect("writing main.tex");
        std::fs::write(paper.join("chapters/intro.tex"), INTRO).expect("writing intro.tex");
        Some(paper)
    }

    fn latexmk(paper: &Path, arguments: &[&str]) {
        let output = util::command::new_std_command("latexmk")
            .args(arguments)
            .arg("main.tex")
            .current_dir(paper)
            .output()
            .expect("running latexmk");
        assert!(output.status.success());
    }

    fn compile(paper: &Path, cx: &mut TestAppContext) {
        let http = cx.update(|cx| crate::Downloader::new(cx));
        futures::executor::block_on(crate::compile_document(
            &paper.join("main.tex"),
            http,
            LatexEngine::Auto,
        ))
        .expect("the paper compiles");
    }

    /// The PDF here is up to date but was compiled without SyncTeX, as every
    /// PDF from before this feature was, and latexmk alone would leave it so.
    #[gpui::test]
    async fn lines_and_places_map_to_each_other_in_an_already_compiled_paper(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("temp dir");
        let Some(paper) = write_paper(directory.path()) else {
            return;
        };
        latexmk(&paper, &["-pdf", "-interaction=nonstopmode"]);
        let pdf = paper.join("main.pdf");
        assert!(!has_synctex_file(&pdf));
        compile(&paper, cx);
        assert!(has_synctex_file(&pdf));

        let program = which::which("synctex").expect("synctex");
        let source = SourceLine {
            path: paper.join("chapters/intro.tex"),
            line: 3,
        };
        futures::executor::block_on(async {
            let area = find_in_pdf(&program, &pdf, &source)
                .await
                .expect("synctex runs")
                .expect("the line is in the PDF");
            assert_eq!(area.page_index, 1);
            let found = find_source(
                &program,
                &pdf,
                area.page_index,
                area.left + 30.0,
                area.bottom - 4.0,
            )
            .await
            .expect("synctex runs");
            assert_eq!(found, Some(source));
        });
    }

    /// `synctex` and the PDF loader run outside the test scheduler, so give
    /// them real time.
    fn wait_until(
        cx: &mut VisualTestContext,
        what: &str,
        mut done: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        for _ in 0..500 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting until {what}");
    }

    fn cursor_row_in(editor: &mut Editor, cx: &mut Context<Editor>) -> u32 {
        let snapshot = editor.display_snapshot(cx);
        editor.selections.newest::<Point>(&snapshot).head().row
    }

    fn cursor_row(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> u32 {
        editor.update(cx, |editor, cx| cursor_row_in(editor, cx))
    }

    /// Where the start of `row` is drawn. Leaves the cursor on the first row,
    /// without scrolling, so that the position stays right.
    fn window_position_of(
        editor: &Entity<Editor>,
        row: u32,
        cx: &mut VisualTestContext,
    ) -> gpui::Point<Pixels> {
        editor.update_in(cx, |editor, window, cx| {
            editor.go_to_singleton_buffer_point(Point::new(row, 0), window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let position = editor
            .read_with(cx, |editor, cx| editor.pixel_position_of_cursor(cx))
            .expect("the cursor is on screen");
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([Point::zero()..Point::zero()]);
            });
        });
        cx.run_until_parked();
        position
    }

    fn command_click(position: gpui::Point<Pixels>, cx: &mut VisualTestContext) {
        let modifiers = cx.update(|_, cx| Modifiers::secondary_key(cx));
        cx.simulate_mouse_move(position, None, modifiers);
        cx.run_until_parked();
        cx.simulate_click(position, modifiers);
    }

    /// The whole path through a window: the action in a chapter with no PDF of
    /// its own opens the paper's PDF beside it, and a Cmd-click there opens the
    /// other file without covering the PDF.
    #[gpui::test]
    async fn jumps_both_ways_in_a_window(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("temp dir");
        let Some(paper) = write_paper(directory.path()) else {
            return;
        };
        cx.update(|cx| {
            AppState::test(cx);
            editor::init(cx);
            pdf_viewer::init(cx);
            crate::init(cx);
        });
        compile(&paper, cx);
        let main = paper.join("main.tex");
        let intro = paper.join("chapters/intro.tex");
        let pdf = paper.join("main.pdf");

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            &paper,
            serde_json::json!({
                "main.tex": MAIN,
                "main.pdf": "",
                "chapters": { "intro.tex": INTRO },
            }),
        )
        .await;
        let project = Project::test(fs, [paper.as_path()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        // As if the preview had been started from main.tex.
        cx.update(|_, cx| {
            cx.global_mut::<LiveCompileRegistry>()
                .enabled
                .insert(main.clone());
        });

        let editor = workspace
            .update_in(cx, |workspace, window, cx| {
                let path = workspace
                    .project()
                    .read(cx)
                    .find_project_path(&intro, cx)
                    .expect("the chapter is in the project");
                workspace.open_path(path, None, true, window, cx)
            })
            .await
            .expect("the chapter opens")
            .downcast::<Editor>()
            .expect("in an editor");
        editor.update_in(cx, |editor, window, cx| {
            editor.go_to_singleton_buffer_point(Point::new(2, 0), window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(window.is_action_available(&ShowInPdf, cx));
        });

        cx.dispatch_action(ShowInPdf);
        wait_until(cx, "the place in the PDF is highlighted", |cx| {
            cx.debug_bounds("pdf-source-highlight").is_some()
        });
        let viewer = workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.panes().len(), 2);
            workspace
                .item_of_type::<PdfViewer>(cx)
                .expect("the PDF is open")
        });
        viewer.read_with(cx, |viewer, cx| assert_eq!(viewer.pdf_path(cx), pdf));

        // A Cmd-click in the source does the same, even past the end of the
        // line and with the cursor elsewhere.
        let chapter_line = window_position_of(&editor, 2, cx);
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("pdf-source-highlight").is_none());
        command_click(chapter_line + gpui::point(px(400.0), px(0.0)), cx);
        wait_until(cx, "the clicked line is highlighted", |cx| {
            cx.debug_bounds("pdf-source-highlight").is_some()
        });
        assert_eq!(cursor_row(&editor, cx), 2);

        // On a link, it still follows the link.
        cx.executor().advance_clock(Duration::from_secs(2));
        let url = window_position_of(&editor, 4, cx) + gpui::point(px(40.0), px(0.0));
        command_click(url, cx);
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some("https://example.com"));

        // The first page's text comes from main.tex, which is not open.
        viewer.update(cx, |_, cx| {
            cx.emit(PdfViewEvent::SourceRequested {
                page_index: 0,
                x: 160.0,
                y: 150.0,
            });
        });
        wait_until(cx, "main.tex is open", |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_item(cx)
                    .and_then(|item| item.downcast::<Editor>())
                    .and_then(|editor| editor_file_path(editor.read(cx), cx))
                    == Some(main.clone())
            })
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _, cx| {
            assert_eq!(workspace.panes().len(), 2, "reuses the editor's pane");
            let editor = workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .expect("an editor");
            let row = editor.update(cx, |editor, cx| cursor_row_in(editor, cx));
            assert!((2..=3).contains(&row), "landed on row {row}");
            assert!(
                workspace
                    .pane_for(&viewer)
                    .and_then(|pane| pane.read(cx).active_item())
                    .is_some_and(|item| item.downcast::<PdfViewer>().is_some()),
                "the PDF stays visible"
            );
        });
    }

    #[gpui::test]
    async fn only_latex_files_offer_the_jump(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({ "a.typ": "", "a.tex": "" }))
            .await;
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        for (file, available) in [("/project/a.typ", false), ("/project/a.tex", true)] {
            workspace
                .update_in(cx, |workspace, window, cx| {
                    let path = workspace
                        .project()
                        .read(cx)
                        .find_project_path(file, cx)
                        .expect("in the project");
                    workspace.open_path(path, None, true, window, cx)
                })
                .await
                .expect("the file opens");
            cx.run_until_parked();
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                assert_eq!(window.is_action_available(&ShowInPdf, cx), available);
            });
        }
    }
}
