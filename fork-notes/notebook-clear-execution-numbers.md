# Clearing execution numbers in notebooks

Branch: `notebook-clear-execution-numbers`. Based on the fork's `main` at `38520fae0f`.

The number beside a code cell says in which order the kernel ran it. It used to stay after
the kernel restarted or the outputs were cleared, when it no longer meant anything.

| Action | Numbers | Outputs |
| --- | --- | --- |
| Restart Kernel (button, or `0 0`) | Cleared | Kept |
| Clear All Outputs | Cleared | Cleared |

Both leave the notebook with unsaved changes, because the numbers are saved in the file.

## What changed

| File | Change |
| --- | --- |
| `crates/repl/src/notebook/notebook_ui.rs` | `clear_outputs` and `restart_kernel` clear the numbers. One block marked `SUZURI:` holds the three helper methods. Two new tests. |
| `crates/repl/src/notebook/cell.rs` | `clear_execution_count` and `abandon_execution`, marked `SUZURI:`. |

## Details that are easy to break

- A cell such as `x = 1` has a number but no outputs. The Clear All Outputs button is
  therefore enabled when there are only numbers.
- A restart also forgets the runs sent to the old kernel. Otherwise a late message from it
  could number a cell again, and a cell that was running would show as running forever.

## Limits

- Choosing a different kernel keeps the numbers.

## Tests

```sh
cargo test -p repl --lib notebook
```

## Reapplying after a Suzuri update

Merging Suzuri into a branch that has this commit keeps the change. For a fresh copy:

```sh
git log --oneline --grep "Clear execution numbers with the outputs"
git cherry-pick <commit>
```
