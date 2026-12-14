//! VS Code-compatible line editing, clipboard, commenting, and multi-cursor commands.

use crate::state::TylosAppView;
use gpui_kit::component::input::{Position, Rope, RopeExt as _};
use gpui_kit::{ClipboardItem, Context, Window};
use std::ops::Range;

/// Normalized 0-based inclusive line span `(start_row, end_row)` for the given selection.
/// Follows VS Code convention: if a non-empty selection ends at column 0 of `end_row > start_row`,
/// `end_row` itself is excluded.
pub fn effective_line_span(rope: &Rope, range: Range<usize>) -> (usize, usize) {
    let start_pos = rope.offset_to_position(range.start);
    let end_pos = rope.offset_to_position(range.end);
    let start_row = start_pos.line as usize;
    let mut end_row = end_pos.line as usize;
    if range.end > range.start && end_pos.character == 0 && end_row > start_row {
        end_row -= 1;
    }
    let max_row = rope.lines_len().saturating_sub(1);
    (start_row.min(max_row), end_row.min(max_row))
}

/// Returns `(line_text_always_ending_with_newline, delete_byte_range)` for `row` (`0`-based).
pub fn line_copy_and_delete_range(rope: &Rope, row: usize) -> (String, Range<usize>) {
    let total_lines = rope.lines_len().max(1);
    let row = row.min(total_lines - 1);
    let start = rope.line_start_offset(row);
    let content_end = rope.line_end_offset(row);
    let len = rope.len();

    let mut line_text = rope.slice(start..content_end).to_string();
    if !line_text.ends_with('\n') {
        line_text.push('\n');
    }

    let delete_range = if content_end < len {
        // Not the last line: delete through the trailing '\n'
        start..(content_end + 1)
    } else if start > 0 {
        // Last line with a preceding '\n': delete from the preceding '\n' to EOF
        (start - 1)..len
    } else {
        // Single-line buffer: clear content
        0..len
    };

    (line_text, delete_range)
}

/// Returns the byte range to delete for an inclusive line range `start_row..=end_row`.
pub fn lines_delete_range(rope: &Rope, start_row: usize, end_row: usize) -> Range<usize> {
    let total_lines = rope.lines_len().max(1);
    let start_row = start_row.min(total_lines - 1);
    let end_row = end_row.clamp(start_row, total_lines - 1);
    let start = rope.line_start_offset(start_row);
    let end_content = rope.line_end_offset(end_row);
    let len = rope.len();

    if end_content < len {
        start..(end_content + 1)
    } else if start > 0 {
        (start - 1)..len
    } else {
        0..len
    }
}

/// Computes the byte range `(block_start, block_end)` covering `start_row..=end_row`
/// (excluding trailing `\n` of `end_row`).
fn lines_content_range(rope: &Rope, start_row: usize, end_row: usize) -> Range<usize> {
    let start = rope.line_start_offset(start_row);
    let end = rope.line_end_offset(end_row);
    start..end
}

/// Leading whitespace prefix (`' '` and `'\t'`) of a line.
fn leading_indent(line: &str) -> String {
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

/// Language-specific line comment delimiters `(prefix, suffix)`.
pub fn comment_delimiters(language: &str) -> (&'static str, &'static str) {
    match language {
        "python" | "ruby" | "bash" | "yaml" | "toml" | "cmake" | "make" | "graphql" => ("#", ""),
        "sql" | "lua" => ("--", ""),
        "html" | "svelte" | "astro" => ("<!--", "-->"),
        "css" => ("/*", "*/"),
        _ => ("//", ""),
    }
}

/// Toggles line comments over `lines` and returns the new joined text.
pub fn toggle_comments_for_lines(lines: &[String], language: &str) -> Vec<String> {
    let (prefix, suffix) = comment_delimiters(language);
    let non_empty: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() {
        return lines.to_vec();
    }

    let all_commented = non_empty.iter().all(|l| {
        let trimmed = l.trim_start();
        let has_prefix = trimmed.starts_with(prefix);
        let has_suffix = suffix.is_empty() || trimmed.trim_end().ends_with(suffix);
        has_prefix && has_suffix
    });

    if all_commented {
        lines
            .iter()
            .map(|l| {
                if l.trim().is_empty() {
                    return l.clone();
                }
                let indent_len = l.len() - l.trim_start().len();
                let indent = &l[..indent_len];
                let mut rest = &l[indent_len + prefix.len()..];
                if let Some(after_sp) = rest.strip_prefix(' ') {
                    rest = after_sp;
                }
                if !suffix.is_empty() {
                    let trimmed_end = rest.trim_end();
                    if let Some(without_suf) = trimmed_end.strip_suffix(suffix) {
                        let clean = without_suf.strip_suffix(' ').unwrap_or(without_suf);
                        return format!("{indent}{clean}");
                    }
                }
                format!("{indent}{rest}")
            })
            .collect()
    } else {
        let min_indent = non_empty
            .iter()
            .map(|l| l.len() - l.trim_start().len())
            .min()
            .unwrap_or(0);

        lines
            .iter()
            .map(|l| {
                if l.trim().is_empty() {
                    return l.clone();
                }
                let split_at = min_indent.min(l.len());
                let (indent, rest) = l.split_at(split_at);
                if suffix.is_empty() {
                    format!("{indent}{prefix} {rest}")
                } else {
                    format!("{indent}{prefix} {rest} {suffix}")
                }
            })
            .collect()
    }
}

/// Finds the next occurrence of `needle` in `haystack` starting at `search_from` (wrapping once),
/// excluding ranges already present in `existing`.
pub fn find_next_occurrence(
    haystack: &str,
    needle: &str,
    search_from: usize,
    existing: &[Range<usize>],
) -> Option<Range<usize>> {
    if needle.is_empty() || haystack.is_empty() {
        return None;
    }
    let len = needle.len();
    let start_pos = search_from.min(haystack.len());

    // Search forward from `start_pos`, then wrap around from `0`.
    let mut candidates = Vec::new();
    let mut offset = 0usize;
    while let Some(pos) = haystack[offset..].find(needle) {
        let abs_start = offset + pos;
        let abs_end = abs_start + len;
        candidates.push(abs_start..abs_end);
        offset = abs_end;
    }

    for cand in candidates
        .iter()
        .filter(|r| r.start >= start_pos)
        .chain(candidates.iter().filter(|r| r.start < start_pos))
    {
        if !existing.iter().any(|e| e == cand) {
            return Some(cand.clone());
        }
    }
    None
}

/// Finds all non-overlapping occurrences of `needle` in `haystack`.
pub fn find_all_occurrences(haystack: &str, needle: &str) -> Vec<Range<usize>> {
    if needle.is_empty() || haystack.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut offset = 0usize;
    while let Some(pos) = haystack[offset..].find(needle) {
        let abs_start = offset + pos;
        let abs_end = abs_start + needle.len();
        out.push(abs_start..abs_end);
        offset = abs_end;
    }
    out
}

impl TylosAppView {
    pub fn editor_copy_line_or_selection(&mut self, cx: &mut Context<Self>) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        let (clip_text, is_line_copy) = state.read(cx).pipe_or_extract(|ed| {
            let sels = ed.selections();
            let has_non_empty = sels.iter().any(|(r, _)| !r.is_empty());
            let rope = ed.text();
            if has_non_empty {
                let parts: Vec<String> = sels
                    .into_iter()
                    .filter(|(r, _)| !r.is_empty())
                    .map(|(r, _)| rope.slice(r).to_string())
                    .collect();
                (parts.join("\n"), false)
            } else {
                let row = ed.cursor_position().line as usize;
                let (line_txt, _) = line_copy_and_delete_range(rope, row);
                (line_txt, true)
            }
        });

        if is_line_copy {
            self.last_line_clipboard = Some(clip_text.clone());
        } else {
            self.last_line_clipboard = None;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(clip_text));
    }

    pub fn editor_cut_line_or_selection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        let (clip_text, is_line_cut) = state.update(cx, |ed, cx| {
            let sels = ed.selections();
            let has_non_empty = sels.iter().any(|(r, _)| !r.is_empty());
            if has_non_empty {
                let rope = ed.text();
                let parts: Vec<String> = sels
                    .into_iter()
                    .filter(|(r, _)| !r.is_empty())
                    .map(|(r, _)| rope.slice(r).to_string())
                    .collect();
                let joined = parts.join("\n");
                ed.replace("", window, cx);
                (joined, false)
            } else {
                let pos = ed.cursor_position();
                let row = pos.line as usize;
                let (line_txt, del_range) = line_copy_and_delete_range(ed.text(), row);
                ed.set_selected_range(del_range, cx);
                ed.replace("", window, cx);
                let max_row = ed.text().lines_len().saturating_sub(1);
                let target_row = row.min(max_row);
                let line_len = ed.text().slice_line(target_row).chars().count() as u32;
                ed.set_cursor_position(
                    Position::new(target_row as u32, pos.character.min(line_len)),
                    window,
                    cx,
                );
                (line_txt, true)
            }
        });

        if is_line_cut {
            self.last_line_clipboard = Some(clip_text.clone());
        } else {
            self.last_line_clipboard = None;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(clip_text));
    }

    pub fn editor_paste_smart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        let Some(clip) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let is_line_paste = self.last_line_clipboard.as_deref() == Some(clip.as_str())
            && state
                .read(cx)
                .selections()
                .iter()
                .all(|(r, _)| r.is_empty());

        state.update(cx, |ed, cx| {
            if is_line_paste {
                let pos = ed.cursor_position();
                let row = pos.line as usize;
                let line_start = ed.text().line_start_offset(row);
                ed.set_selected_range(line_start..line_start, cx);
                ed.replace(&clip, window, cx);
                let target_row = row + 1;
                let line_len = ed.text().slice_line(target_row).chars().count() as u32;
                ed.set_cursor_position(
                    Position::new(target_row as u32, pos.character.min(line_len)),
                    window,
                    cx,
                );
            } else {
                ed.replace(&clip, window, cx);
            }
        });
    }

    pub fn editor_delete_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        state.update(cx, |ed, cx| {
            let pos = ed.cursor_position();
            let (start_row, end_row) = effective_line_span(ed.text(), ed.selected_range());
            let del_range = lines_delete_range(ed.text(), start_row, end_row);
            ed.set_selected_range(del_range, cx);
            ed.replace("", window, cx);
            let max_row = ed.text().lines_len().saturating_sub(1);
            let target_row = start_row.min(max_row);
            let line_len = ed.text().slice_line(target_row).chars().count() as u32;
            ed.set_cursor_position(
                Position::new(target_row as u32, pos.character.min(line_len)),
                window,
                cx,
            );
        });
    }

    pub fn editor_duplicate_line(
        &mut self,
        down: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        state.update(cx, |ed, cx| {
            let pos = ed.cursor_position();
            let (start_row, end_row) = effective_line_span(ed.text(), ed.selected_range());
            let block_range = lines_content_range(ed.text(), start_row, end_row);
            let block_text = ed.text().slice(block_range.clone()).to_string();
            let span_lines = end_row - start_row + 1;

            if down {
                let insert_at = block_range.end;
                let payload = format!("\n{block_text}");
                ed.set_selected_range(insert_at..insert_at, cx);
                ed.replace(&payload, window, cx);
                ed.set_cursor_position(
                    Position::new(pos.line + span_lines as u32, pos.character),
                    window,
                    cx,
                );
            } else {
                let insert_at = block_range.start;
                let payload = format!("{block_text}\n");
                ed.set_selected_range(insert_at..insert_at, cx);
                ed.replace(&payload, window, cx);
                ed.set_cursor_position(pos, window, cx);
            }
        });
    }

    pub fn editor_move_line(&mut self, up: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        state.update(cx, |ed, cx| {
            let total_lines = ed.text().lines_len();
            let pos = ed.cursor_position();
            let sel = ed.selected_range();
            let was_empty = sel.is_empty();
            let (start_row, end_row) = effective_line_span(ed.text(), sel);

            if up {
                if start_row == 0 {
                    return;
                }
                let prev_row = start_row - 1;
                let prev_text = ed.text().slice_line(prev_row).to_string();
                let block_range = lines_content_range(ed.text(), start_row, end_row);
                let block_text = ed.text().slice(block_range.clone()).to_string();
                let swap_range = ed.text().line_start_offset(prev_row)..block_range.end;
                let replacement = format!("{block_text}\n{prev_text}");
                ed.set_selected_range(swap_range, cx);
                ed.replace(&replacement, window, cx);
                if was_empty {
                    ed.set_cursor_position(Position::new(pos.line - 1, pos.character), window, cx);
                } else {
                    let new_start = ed.text().line_start_offset(start_row - 1);
                    let new_end = ed.text().line_end_offset(end_row - 1);
                    ed.set_selected_range(new_start..new_end, cx);
                }
            } else {
                if end_row + 1 >= total_lines {
                    return;
                }
                let next_row = end_row + 1;
                let next_text = ed.text().slice_line(next_row).to_string();
                let block_range = lines_content_range(ed.text(), start_row, end_row);
                let block_text = ed.text().slice(block_range.clone()).to_string();
                let swap_range = block_range.start..ed.text().line_end_offset(next_row);
                let replacement = format!("{next_text}\n{block_text}");
                ed.set_selected_range(swap_range, cx);
                ed.replace(&replacement, window, cx);
                if was_empty {
                    ed.set_cursor_position(Position::new(pos.line + 1, pos.character), window, cx);
                } else {
                    let new_start = ed.text().line_start_offset(start_row + 1);
                    let new_end = ed.text().line_end_offset(end_row + 1);
                    ed.set_selected_range(new_start..new_end, cx);
                }
            }
        });
    }

    pub fn editor_toggle_line_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, lang, state)) = self.focused_editor_context() else {
            return;
        };
        state.update(cx, |ed, cx| {
            let pos = ed.cursor_position();
            let sel = ed.selected_range();
            let was_empty = sel.is_empty();
            let (start_row, end_row) = effective_line_span(ed.text(), sel);
            let lines: Vec<String> = (start_row..=end_row)
                .map(|r| ed.text().slice_line(r).to_string())
                .collect();
            let updated = toggle_comments_for_lines(&lines, lang);
            let target_range = lines_content_range(ed.text(), start_row, end_row);
            let joined = updated.join("\n");
            ed.set_selected_range(target_range, cx);
            ed.replace(&joined, window, cx);

            if was_empty {
                let line_len = ed.text().slice_line(start_row).chars().count() as u32;
                ed.set_cursor_position(
                    Position::new(pos.line, pos.character.min(line_len)),
                    window,
                    cx,
                );
            } else {
                let new_start = ed.text().line_start_offset(start_row);
                let new_end = ed.text().line_end_offset(end_row);
                ed.set_selected_range(new_start..new_end, cx);
            }
        });
    }

    pub fn editor_insert_line_below(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        state.update(cx, |ed, cx| {
            let row = ed.cursor_position().line as usize;
            let line_str = ed.text().slice_line(row).to_string();
            let indent = leading_indent(&line_str);
            let eol = ed.text().line_end_offset(row);
            let payload = format!("\n{indent}");
            ed.set_selected_range(eol..eol, cx);
            ed.replace(&payload, window, cx);
            ed.set_cursor_position(
                Position::new((row + 1) as u32, indent.chars().count() as u32),
                window,
                cx,
            );
        });
    }

    pub fn editor_insert_line_above(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        state.update(cx, |ed, cx| {
            let row = ed.cursor_position().line as usize;
            let line_str = ed.text().slice_line(row).to_string();
            let indent = leading_indent(&line_str);
            let sol = ed.text().line_start_offset(row);
            let payload = format!("{indent}\n");
            ed.set_selected_range(sol..sol, cx);
            ed.replace(&payload, window, cx);
            ed.set_cursor_position(
                Position::new(row as u32, indent.chars().count() as u32),
                window,
                cx,
            );
        });
    }

    pub fn editor_select_line(&mut self, cx: &mut Context<Self>) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        state.update(cx, |ed, cx| {
            let rope = ed.text();
            let sel = ed.selected_range();
            let total_lines = rope.lines_len();
            let start_pos = rope.offset_to_position(sel.start);
            let end_pos = rope.offset_to_position(sel.end);
            let start_off = rope.line_start_offset(start_pos.line as usize);
            let mut next_row = end_pos.line as usize;
            if sel.is_empty() || end_pos.character > 0 || end_pos.line == start_pos.line {
                next_row += 1;
            } else {
                // Already ending at col 0 of a subsequent line -> extend one more line
                next_row += 1;
            }
            let end_off = if next_row < total_lines {
                rope.line_start_offset(next_row)
            } else {
                rope.len()
            };
            ed.set_selected_range(start_off..end_off, cx);
        });
    }

    pub fn editor_add_next_occurrence(&mut self, cx: &mut Context<Self>) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        state.update(cx, |ed, cx| {
            let sels = ed.selections();
            let active = ed.selected_range();
            if active.is_empty() {
                if let Some(word_range) = ed.text().word_range(active.start)
                    && !word_range.is_empty()
                {
                    ed.set_selected_range(word_range, cx);
                }
                return;
            }
            let rope = ed.text();
            let needle = rope.slice(active.clone()).to_string();
            let full_text = rope.to_string();
            let existing: Vec<Range<usize>> = sels.into_iter().map(|(r, _)| r).collect();
            let search_from = existing.iter().map(|r| r.end).max().unwrap_or(active.end);
            if let Some(next_range) =
                find_next_occurrence(&full_text, &needle, search_from, &existing)
            {
                ed.add_selection(next_range, cx);
            }
        });
    }

    pub fn editor_select_all_occurrences(&mut self, cx: &mut Context<Self>) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        state.update(cx, |ed, cx| {
            let mut active = ed.selected_range();
            if active.is_empty() {
                if let Some(word_range) = ed.text().word_range(active.start)
                    && !word_range.is_empty()
                {
                    active = word_range;
                } else {
                    return;
                }
            }
            let rope = ed.text();
            let needle = rope.slice(active).to_string();
            let full_text = rope.to_string();
            let ranges = find_all_occurrences(&full_text, &needle);
            if !ranges.is_empty() {
                let selections: Vec<(Range<usize>, bool)> =
                    ranges.into_iter().map(|r| (r, false)).collect();
                ed.set_selections(selections, cx);
            }
        });
    }
}

trait PipeExtract {
    fn pipe_or_extract<R>(&self, f: impl FnOnce(&Self) -> R) -> R;
}

impl<T> PipeExtract for T {
    fn pipe_or_extract<R>(&self, f: impl FnOnce(&Self) -> R) -> R {
        f(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_copy_and_delete_handles_middle_and_last_lines() {
        let rope = Rope::from("alpha\nbeta\ngamma");
        let (c0, d0) = line_copy_and_delete_range(&rope, 0);
        assert_eq!(c0, "alpha\n");
        assert_eq!(d0, 0..6);

        let (c2, d2) = line_copy_and_delete_range(&rope, 2);
        assert_eq!(c2, "gamma\n");
        assert_eq!(d2, 10..16);

        let single = Rope::from("only");
        let (cs, ds) = line_copy_and_delete_range(&single, 0);
        assert_eq!(cs, "only\n");
        assert_eq!(ds, 0..4);
    }

    #[test]
    fn effective_line_span_excludes_trailing_col_zero() {
        let rope = Rope::from("one\ntwo\nthree\n");
        assert_eq!(effective_line_span(&rope, 0..4), (0, 0));
        assert_eq!(effective_line_span(&rope, 0..5), (0, 1));
    }

    #[test]
    fn toggles_comments_preserving_indentation() {
        let lines = vec![
            "    let a = 1;".to_string(),
            "      let b = 2;".to_string(),
            "".to_string(),
        ];
        let commented = toggle_comments_for_lines(&lines, "rust");
        assert_eq!(
            commented,
            vec![
                "    // let a = 1;",
                "    //   let b = 2;",
                "",
            ]
        );
        let uncommented = toggle_comments_for_lines(&commented, "rust");
        assert_eq!(uncommented, lines);

        let html = vec!["  <div>hi</div>".to_string()];
        let html_c = toggle_comments_for_lines(&html, "html");
        assert_eq!(html_c, vec!["  <!-- <div>hi</div> -->"]);
        assert_eq!(toggle_comments_for_lines(&html_c, "html"), html);
    }

    #[test]
    fn finds_next_occurrence_with_wrap_around() {
        let text = "foo bar foo baz foo";
        let first = 16..19;
        let next = find_next_occurrence(text, "foo", 19, &[first.clone()]);
        assert_eq!(next, Some(0..3));
        let all = find_all_occurrences(text, "foo");
        assert_eq!(all, vec![0..3, 8..11, 16..19]);
    }
}
