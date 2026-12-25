//! Gives interactive outputs what they need from the notebook they are in: its
//! directory, its Python environment, and whether it is trusted.

use super::*;
use crate::{notebook::CodeCell, outputs::Output};
use project::trusted_worktrees::TrustedWorktrees;
use web_output::OutputContext;

impl NotebookEditor {
    pub(super) fn prepare_web_outputs(&self, cell: &Entity<CodeCell>, cx: &mut Context<Self>) {
        let outputs: Vec<_> = cell
            .read(cx)
            .output_views()
            .filter_map(|output| match output {
                Output::Web { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        if outputs.is_empty() {
            return;
        }
        let context = self.web_output_context(cx);
        for output in outputs {
            output.update(cx, |output, cx| output.set_context(context.clone(), cx));
        }
    }

    fn web_output_context(&self, cx: &mut Context<Self>) -> OutputContext {
        let is_local = self.project.read(cx).is_local();
        let python = match &self.kernel_specification {
            Some(KernelSpecification::PythonEnv(environment)) => Some(environment.path.clone()),
            Some(KernelSpecification::Jupyter(kernel)) => {
                kernel.kernelspec.argv.first().map(PathBuf::from)
            }
            _ => None,
        };
        let worktree_store = self.project.read(cx).worktree_store();
        let trusted = TrustedWorktrees::try_get_global(cx).is_none_or(|trusted_worktrees| {
            trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                trusted_worktrees.require_trust(&worktree_store, self.worktree_id, cx)
            })
        });
        OutputContext {
            directory: is_local.then(|| self.kernel_working_directory(cx)),
            python: python.filter(|_| is_local),
            trusted,
        }
    }
}
