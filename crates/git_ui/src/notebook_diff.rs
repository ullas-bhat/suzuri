//! SUZURI: Compares two versions of a Jupyter notebook cell by cell.
//!
//! This file only reads the two JSON texts and pairs their cells up.
//! `notebook_diff_view` draws the result.

use anyhow::{Context as _, Result, bail};
use collections::{HashMap, HashSet};
use serde_json::Value;
use std::hash::{Hash as _, Hasher as _};
use util::rel_path::RelPath;

/// Cells less alike than this are shown as one removed and one added cell.
const MIN_SIMILARITY: f32 = 0.5;

/// Comparing every old cell with every new one is quadratic. Beyond this many pairs, only
/// cells with the same id or the same text are paired up.
const MAX_COMPARED_PAIRS: usize = 250_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CellKind {
    Code,
    Markdown,
    Raw,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NotebookCell {
    pub(crate) kind: CellKind,
    pub(crate) source: String,
    /// The outputs as text, without what differs on every run.
    pub(crate) outputs: String,
    id: Option<String>,
    metadata: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Notebook {
    pub(crate) cells: Vec<NotebookCell>,
    /// The name of the language of the code cells, as the notebook gives it.
    pub(crate) language: Option<String>,
    metadata: Value,
}

/// A cell in the old version, in the new one, or in both. The numbers are indices into
/// [`Notebook::cells`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CellPair {
    Added(usize),
    Removed(usize),
    Kept {
        old: usize,
        new: usize,
        /// Whether the cell changed places with other cells, as opposed to having a new
        /// number because cells above it were added or removed.
        moved: bool,
    },
}

pub(crate) fn is_notebook(path: &RelPath) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("ipynb"))
}

impl Notebook {
    /// Reads the JSON leniently, so that a notebook which the notebook editor would refuse
    /// can still be compared.
    pub(crate) fn parse(text: &str) -> Result<Self> {
        // The side of an added or a deleted notebook that does not exist.
        if text.trim().is_empty() {
            return Ok(Self {
                cells: Vec::new(),
                language: None,
                metadata: Value::Null,
            });
        }

        let mut json: Value = serde_json::from_str(text).context("the notebook is not JSON")?;
        let Some(Value::Array(cells)) = json.get_mut("cells").map(Value::take) else {
            // Before version 4, cells were inside worksheets.
            bail!("the notebook has no list of cells");
        };
        let mut metadata = json
            .get_mut("metadata")
            .map(Value::take)
            .unwrap_or_default();
        let language = [
            metadata.pointer("/language_info/name"),
            metadata.pointer("/kernelspec/language"),
        ]
        .into_iter()
        .flatten()
        .find_map(Value::as_str)
        .map(ToOwned::to_owned);
        if let Some(metadata) = metadata.as_object_mut() {
            // Written by the kernel, and different for everyone who runs the notebook.
            metadata.remove("language_info");
        }

        Ok(Self {
            cells: cells.into_iter().map(NotebookCell::from_json).collect(),
            language,
            metadata,
        })
    }
}

impl NotebookCell {
    fn from_json(mut json: Value) -> Self {
        let kind = match json.get("cell_type").and_then(Value::as_str) {
            Some("code") => CellKind::Code,
            Some("markdown") => CellKind::Markdown,
            _ => CellKind::Raw,
        };
        let outputs = json
            .get("outputs")
            .and_then(Value::as_array)
            .map(|outputs| outputs_to_text(outputs))
            .unwrap_or_default();
        let mut metadata = json
            .get_mut("metadata")
            .map(Value::take)
            .unwrap_or_default();
        if let Some(metadata) = metadata.as_object_mut() {
            // When the cell last ran, and how Jupyter last displayed it.
            for key in ["execution", "ExecuteTime", "collapsed", "scrolled"] {
                metadata.remove(key);
            }
        }

        Self {
            kind,
            source: json.get("source").map(multiline_text).unwrap_or_default(),
            outputs,
            id: json
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            metadata,
        }
    }
}

/// Text in a notebook is either a string or a list of lines that keep their line breaks.
fn multiline_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(lines) => lines.iter().filter_map(Value::as_str).collect(),
        _ => String::new(),
    }
}

fn outputs_to_text(outputs: &[Value]) -> String {
    let mut text = String::new();
    let mut previous_stream = None;
    for output in outputs {
        let output_type = output.get("output_type").and_then(Value::as_str);
        let stream = (output_type == Some("stream"))
            .then(|| output.get("name").and_then(Value::as_str))
            .flatten();
        // One stream can arrive in several pieces, split at any character. How it was
        // split depends on timing.
        let continues_stream = stream.is_some() && stream == previous_stream;
        if !continues_stream && !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        previous_stream = stream;

        match output_type {
            Some("stream") => {
                text.push_str(&output.get("text").map(multiline_text).unwrap_or_default())
            }
            Some("error") => {
                let traceback = output
                    .get("traceback")
                    .and_then(Value::as_array)
                    .map(|lines| {
                        lines
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                if traceback.is_empty() {
                    let field = |name| output.get(name).and_then(Value::as_str).unwrap_or("");
                    text.push_str(&format!("{}: {}", field("ename"), field("evalue")));
                } else {
                    text.push_str(&traceback);
                }
            }
            _ => {
                if let Some(data) = output.get("data").and_then(Value::as_object) {
                    text.push_str(&rich_output_to_text(data));
                }
            }
        }
    }
    without_run_noise(&text).trim_end().to_owned()
}

/// An output usually comes in several formats, of which only the plain text can be compared
/// by eye. Images and the like get a line that differs when they do.
fn rich_output_to_text(data: &serde_json::Map<String, Value>) -> String {
    let plain_text = data.get("text/plain").map(multiline_text);
    let mut lines = Vec::new();
    for (mime_type, value) in data {
        let is_text = mime_type.starts_with("text/");
        // The HTML of a dataframe or a chart holds ids that are new on every run, so it
        // only counts when there is nothing else to go by.
        if mime_type == "text/plain" || (is_text && plain_text.is_some()) {
            continue;
        }
        let content = match value {
            Value::String(_) | Value::Array(_) if !mime_type.ends_with("json") => {
                multiline_text(value)
            }
            _ => value.to_string(),
        };
        // Some tools break base64 into lines and some do not.
        let content = content.trim_end().replace('\n', "");
        let mut hasher = collections::FxHasher::default();
        content.hash(&mut hasher);
        lines.push(format!(
            "[{mime_type}, {}, {:06x}]",
            util::size::format_file_size(content.len() as u64, true),
            hasher.finish() & 0xff_ffff
        ));
    }
    if let Some(plain_text) = plain_text {
        lines.insert(0, plain_text);
    }
    lines.join("\n")
}

/// Removes what changes from run to run without the result being different: terminal
/// colors, the earlier states of a progress bar, and memory addresses.
fn without_run_noise(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    let mut line_start = 0;
    while let Some(character) = characters.next() {
        match character {
            '\u{1b}' if characters.peek() == Some(&'[') => {
                characters.next();
                // A control sequence ends at its first character from `@` to `~`.
                while let Some(character) = characters.next() {
                    if ('@'..='~').contains(&character) {
                        break;
                    }
                }
            }
            // A carriage return starts the line over, unless it belongs to the line break.
            '\r' => {
                if !matches!(characters.peek(), Some('\n') | None) {
                    cleaned.truncate(line_start);
                }
            }
            '\n' => {
                cleaned.push('\n');
                line_start = cleaned.len();
            }
            // As in `<Figure at 0x10f3a2b50>`. Shorter numbers may be results.
            '0' if characters.peek() == Some(&'x') => {
                characters.next();
                let mut digits = String::new();
                while let Some(digit) = characters.next_if(|next| next.is_ascii_hexdigit()) {
                    digits.push(digit);
                }
                cleaned.push_str("0x");
                if digits.len() >= 8 && cleaned.ends_with(" at 0x") {
                    cleaned.push('…');
                } else {
                    cleaned.push_str(&digits);
                }
            }
            _ => cleaned.push(character),
        }
    }
    cleaned
}

/// Whether something changed that the cell-by-cell view does not show and that is not
/// merely the trace of a run: tags, run groups, the kernel.
pub(crate) fn metadata_changed(old: &Notebook, new: &Notebook, pairs: &[CellPair]) -> bool {
    // An added or deleted notebook is all new or all gone, which the view shows.
    if old.metadata.is_null() || new.metadata.is_null() {
        return false;
    }
    old.metadata != new.metadata
        || pairs.iter().any(|pair| match *pair {
            CellPair::Kept {
                old: old_ix,
                new: new_ix,
                ..
            } => old.cells[old_ix].metadata != new.cells[new_ix].metadata,
            CellPair::Added(_) | CellPair::Removed(_) => false,
        })
}

/// Pairs up the cells of two versions, in the order of the new one. Removed cells come
/// where they used to be.
pub(crate) fn pair_cells(old: &[NotebookCell], new: &[NotebookCell]) -> Vec<CellPair> {
    let mut new_to_old = vec![None; new.len()];
    let mut old_is_paired = vec![false; old.len()];

    // Notebooks since version 4.5 give each cell an id that stays when it is edited.
    let old_by_id = indices_by_unique_id(old);
    let new_by_id = indices_by_unique_id(new);
    for (id, &new_ix) in &new_by_id {
        if let Some(&old_ix) = old_by_id.get(id)
            && old[old_ix].kind == new[new_ix].kind
        {
            new_to_old[new_ix] = Some(old_ix);
            old_is_paired[old_ix] = true;
        }
    }

    // Older notebooks have no ids, and some tools write new ones each time.
    let unpaired_old = (0..old.len())
        .filter(|&ix| !old_is_paired[ix])
        .collect::<Vec<_>>();
    let unpaired_new = (0..new.len())
        .filter(|&ix| new_to_old[ix].is_none())
        .collect::<Vec<_>>();
    for (old_ix, new_ix) in align_by_similarity(old, &unpaired_old, new, &unpaired_new) {
        new_to_old[new_ix] = Some(old_ix);
        old_is_paired[old_ix] = true;
    }

    // Whatever is left with the same text elsewhere in the notebook was moved there.
    let mut old_by_source: HashMap<_, Vec<usize>> = HashMap::default();
    for (ix, cell) in old.iter().enumerate().rev() {
        if !old_is_paired[ix] && !cell.source.trim().is_empty() {
            old_by_source
                .entry((cell.kind, cell.source.as_str()))
                .or_default()
                .push(ix);
        }
    }
    for (new_ix, cell) in new.iter().enumerate() {
        if new_to_old[new_ix].is_none()
            && let Some(old_ix) = old_by_source
                .get_mut(&(cell.kind, cell.source.as_str()))
                .and_then(Vec::pop)
        {
            new_to_old[new_ix] = Some(old_ix);
            old_is_paired[old_ix] = true;
        }
    }

    // The most cells that can be said to have stayed in place are the longest run of pairs
    // in the same order on both sides. The others moved.
    let in_place =
        longest_increasing_subsequence(&new_to_old.iter().copied().flatten().collect::<Vec<_>>());

    // Each removed cell goes after the closest cell above it that stayed in place.
    let mut removed_after: HashMap<Option<usize>, Vec<usize>> = HashMap::default();
    let mut previous_in_place = None;
    for old_ix in 0..old.len() {
        if in_place.contains(&old_ix) {
            previous_in_place = Some(old_ix);
        } else if !old_is_paired[old_ix] {
            removed_after
                .entry(previous_in_place)
                .or_default()
                .push(old_ix);
        }
    }

    let mut pairs = Vec::new();
    let mut push_removed = |pairs: &mut Vec<CellPair>, after| {
        let removed = removed_after.remove(&after).unwrap_or_default();
        pairs.extend(removed.into_iter().map(CellPair::Removed));
    };
    push_removed(&mut pairs, None);
    for (new_ix, old_ix) in new_to_old.into_iter().enumerate() {
        match old_ix {
            None => pairs.push(CellPair::Added(new_ix)),
            Some(old_ix) => {
                let moved = !in_place.contains(&old_ix);
                pairs.push(CellPair::Kept {
                    old: old_ix,
                    new: new_ix,
                    moved,
                });
                if !moved {
                    push_removed(&mut pairs, Some(old_ix));
                }
            }
        }
    }
    pairs
}

/// Copying a cell in some editors copies its id too. Such ids say nothing.
fn indices_by_unique_id(cells: &[NotebookCell]) -> HashMap<&str, usize> {
    let mut indices = HashMap::default();
    let mut repeated = HashSet::default();
    for (ix, cell) in cells.iter().enumerate() {
        if let Some(id) = cell.id.as_deref()
            && indices.insert(id, ix).is_some()
        {
            repeated.insert(id);
        }
    }
    indices.retain(|id, _| !repeated.contains(id));
    indices
}

/// Finds the pairs with the greatest total similarity that keep both lists in order.
fn align_by_similarity(
    old: &[NotebookCell],
    old_indices: &[usize],
    new: &[NotebookCell],
    new_indices: &[usize],
) -> Vec<(usize, usize)> {
    let columns = new_indices.len() + 1;
    if old_indices.is_empty()
        || new_indices.is_empty()
        || old_indices.len().saturating_mul(new_indices.len()) > MAX_COMPARED_PAIRS
    {
        return Vec::new();
    }

    let old_words = old_indices
        .iter()
        .map(|&ix| word_counts(&old[ix].source))
        .collect::<Vec<_>>();
    let new_words = new_indices
        .iter()
        .map(|&ix| word_counts(&new[ix].source))
        .collect::<Vec<_>>();
    let similarity = |old_position: usize, new_position: usize| {
        let old_cell = &old[old_indices[old_position]];
        let new_cell = &new[new_indices[new_position]];
        if old_cell.kind != new_cell.kind {
            0.
        } else if old_cell.source == new_cell.source {
            1.
        } else {
            word_similarity(&old_words[old_position], &new_words[new_position])
        }
    };

    // `best[row * columns + column]` is the greatest total for the cells from that row and
    // column on.
    let mut best = vec![0f32; (old_indices.len() + 1) * columns];
    let mut similarities = vec![0f32; old_indices.len() * new_indices.len()];
    for row in (0..old_indices.len()).rev() {
        for column in (0..new_indices.len()).rev() {
            let similarity = similarity(row, column);
            similarities[row * new_indices.len() + column] = similarity;
            let mut total =
                best[(row + 1) * columns + column].max(best[row * columns + column + 1]);
            if similarity >= MIN_SIMILARITY {
                total = total.max(similarity + best[(row + 1) * columns + column + 1]);
            }
            best[row * columns + column] = total;
        }
    }

    let mut pairs = Vec::new();
    let (mut row, mut column) = (0, 0);
    while row < old_indices.len() && column < new_indices.len() {
        let total = best[row * columns + column];
        let similarity = similarities[row * new_indices.len() + column];
        if similarity >= MIN_SIMILARITY
            && total == similarity + best[(row + 1) * columns + column + 1]
        {
            pairs.push((old_indices[row], new_indices[column]));
            row += 1;
            column += 1;
        } else if total == best[(row + 1) * columns + column] {
            row += 1;
        } else {
            column += 1;
        }
    }
    pairs
}

fn word_counts(text: &str) -> HashMap<&str, usize> {
    let mut counts = HashMap::default();
    for word in text
        .split(|character: char| !character.is_alphanumeric() && character != '_')
        .filter(|word| !word.is_empty())
    {
        *counts.entry(word).or_default() += 1;
    }
    counts
}

/// The share of words that two texts have in common, from 0 to 1.
fn word_similarity(old: &HashMap<&str, usize>, new: &HashMap<&str, usize>) -> f32 {
    let total = old.values().sum::<usize>() + new.values().sum::<usize>();
    if total == 0 {
        return 0.;
    }
    let shared = old
        .iter()
        .filter_map(|(word, count)| Some(*count.min(new.get(word)?)))
        .sum::<usize>();
    2. * shared as f32 / total as f32
}

fn longest_increasing_subsequence(values: &[usize]) -> HashSet<usize> {
    // `tails[length]` is the position of the smallest value that ends an increasing
    // subsequence of `length + 1` values.
    let mut tails: Vec<usize> = Vec::new();
    let mut previous = vec![None; values.len()];
    for (position, value) in values.iter().enumerate() {
        let length = tails.partition_point(|&tail| values[tail] < *value);
        previous[position] = length.checked_sub(1).map(|length| tails[length]);
        if length == tails.len() {
            tails.push(position);
        } else {
            tails[length] = position;
        }
    }

    let mut result = HashSet::default();
    let mut next = tails.last().copied();
    while let Some(position) = next {
        result.insert(values[position]);
        next = previous[position];
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use CellPair::{Added, Kept, Removed};
    use serde_json::json;

    fn cell(id: Option<&str>, source: &str) -> NotebookCell {
        let mut json = json!({ "cell_type": "code", "source": source });
        if let Some(id) = id {
            json["id"] = id.into();
        }
        NotebookCell::from_json(json)
    }

    fn pair(old: &[(Option<&str>, &str)], new: &[(Option<&str>, &str)]) -> Vec<CellPair> {
        let cells = |cells: &[(Option<&str>, &str)]| {
            cells
                .iter()
                .map(|(id, source)| cell(*id, source))
                .collect::<Vec<_>>()
        };
        pair_cells(&cells(old), &cells(new))
    }

    fn kept(old: usize, new: usize) -> CellPair {
        Kept {
            old,
            new,
            moved: false,
        }
    }

    #[test]
    fn test_pairs_cells_by_id() {
        // The second cell is rewritten entirely, and is still the same cell.
        assert_eq!(
            pair(
                &[
                    (Some("a"), "import os"),
                    (Some("b"), "x = 1"),
                    (Some("c"), "y")
                ],
                &[
                    (Some("a"), "import os"),
                    (Some("n"), "new"),
                    (Some("b"), "plot()")
                ],
            ),
            [kept(0, 0), Added(1), kept(1, 2), Removed(2)]
        );
    }

    #[test]
    fn test_pairs_cells_by_similarity_without_ids() {
        assert_eq!(
            pair(
                &[
                    (None, "import pandas as pd"),
                    (None, "data = pd.read_csv('a.csv')"),
                    (None, "data.describe()"),
                ],
                &[
                    (None, "import pandas as pd"),
                    (None, "unrelated"),
                    (None, "data = pd.read_csv('b.csv')"),
                ],
            ),
            [kept(0, 0), Added(1), kept(1, 2), Removed(2)]
        );
    }

    #[test]
    fn test_reports_only_the_cell_that_moved() {
        let expected = [
            kept(1, 0),
            kept(2, 1),
            Kept {
                old: 0,
                new: 2,
                moved: true,
            },
        ];
        assert_eq!(
            pair(
                &[(Some("a"), "a"), (Some("b"), "b"), (Some("c"), "c")],
                &[(Some("b"), "b"), (Some("c"), "c"), (Some("a"), "a")],
            ),
            expected
        );
        assert_eq!(
            pair(
                &[(None, "a"), (None, "b"), (None, "c")],
                &[(None, "b"), (None, "c"), (None, "a")],
            ),
            expected
        );
    }

    #[test]
    fn test_ignores_repeated_ids() {
        assert_eq!(
            pair(
                &[(Some("a"), "first"), (Some("a"), "second")],
                &[(Some("a"), "second")],
            ),
            [Removed(0), kept(1, 0)]
        );
    }

    #[test]
    fn test_added_and_deleted_notebooks() {
        assert_eq!(pair(&[], &[(None, "a"), (None, "b")]), [Added(0), Added(1)]);
        assert_eq!(pair(&[(None, "a")], &[]), [Removed(0)]);
        assert_eq!(Notebook::parse("").unwrap().cells, []);
        assert!(Notebook::parse("<<<<<<< HEAD\n{}").is_err());
        assert!(Notebook::parse(r#"{"worksheets": [], "nbformat": 3}"#).is_err());
    }

    #[test]
    fn test_running_a_notebook_again_changes_nothing() {
        let notebook = |count: usize, time: &str, address: &str, chunks: &[&str]| {
            let mut outputs = chunks
                .iter()
                .map(|chunk| json!({ "output_type": "stream", "name": "stdout", "text": chunk }))
                .collect::<Vec<_>>();
            outputs.push(json!({
                "output_type": "execute_result",
                "execution_count": count,
                "metadata": {},
                "data": {
                    "text/plain": [format!("<Axes at {address}>")],
                    "text/html": format!("<div id=\"{address}\">"),
                },
            }));
            json!({
                "cells": [{
                    "cell_type": "code",
                    "execution_count": count,
                    "metadata": { "execution": { "iopub.execute_input": time } },
                    "source": ["plot()"],
                    "outputs": outputs,
                }],
                "metadata": { "language_info": { "name": "python", "version": time } },
            })
            .to_string()
        };
        let old = Notebook::parse(&notebook(1, "3.12", "0x10f3a2b50", &["10%\r100%\ndone\n"]));
        let new = Notebook::parse(&notebook(
            7,
            "3.13",
            "0x7f11aa220",
            &["55%\r100%\ndo", "ne\n"],
        ));
        assert_eq!(old.unwrap(), new.unwrap());
    }

    #[test]
    fn test_outputs_as_text() {
        let output = |data| json!({ "output_type": "display_data", "data": data });
        let image = |content: &str| {
            outputs_to_text(&[output(json!({
                "text/plain": "<Figure size 640x480>",
                "image/png": content,
            }))])
        };
        assert!(image("aGVsbG8=").starts_with("<Figure size 640x480>\n[image/png, "));
        assert_eq!(image("aGVsbG8="), image("aGVs\nbG8=\n"));
        assert_ne!(image("aGVsbG8="), image("aGVsbG9="));

        assert_eq!(
            outputs_to_text(&[json!({
                "output_type": "error",
                "ename": "ValueError",
                "evalue": "no",
                "traceback": ["\u{1b}[0;31mValueError\u{1b}[0m: no"],
            })]),
            "ValueError: no"
        );
        // A result in hexadecimal is not an address.
        assert_eq!(without_run_noise("0xdeadbeef00"), "0xdeadbeef00");
    }

    #[test]
    fn test_reports_changed_metadata() {
        let notebook = |tags: Value| {
            let json = json!({
                "cells": [{ "cell_type": "code", "source": "a", "metadata": { "tags": tags } }],
                "metadata": {},
            });
            Notebook::parse(&json.to_string()).unwrap()
        };
        let old = notebook(json!([]));
        let new = notebook(json!(["parameters"]));
        assert!(metadata_changed(
            &old,
            &new,
            &pair_cells(&old.cells, &new.cells)
        ));
        assert!(!metadata_changed(
            &old,
            &old,
            &pair_cells(&old.cells, &old.cells)
        ));
    }
}
