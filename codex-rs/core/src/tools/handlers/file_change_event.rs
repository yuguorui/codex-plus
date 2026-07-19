use codex_apply_patch::AppliedPatchChange;
use codex_apply_patch::AppliedPatchDelta;
use codex_apply_patch::AppliedPatchFileChange;
use codex_protocol::protocol::FileChange;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use similar::ChangeTag;
use similar::TextDiff;
use std::collections::HashMap;
use std::fmt::Write;
use std::path::PathBuf;
use std::time::Duration;

pub(super) const MAX_FILE_CHANGE_DIFF_INPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_OVERSIZED_EVENT_PREVIEW_BYTES: usize = 64 * 1024;
const OVERSIZED_DIFF_TIMEOUT: Duration = Duration::from_millis(100);

pub(super) struct FileChangeEvent {
    pub changes: HashMap<PathBuf, FileChange>,
    pub delta: Option<AppliedPatchDelta>,
}

pub(super) fn file_change_event(
    path: &PathUri,
    original: Option<&str>,
    updated: &str,
    context_radius: usize,
) -> FileChangeEvent {
    let event_path = path_event_key(path);
    let diff_input_bytes = original
        .map(str::len)
        .unwrap_or_default()
        .saturating_add(updated.len());
    let change = if diff_input_bytes > MAX_FILE_CHANGE_DIFF_INPUT_BYTES {
        match original {
            None => FileChange::Add {
                content: bounded_excerpt(updated, MAX_OVERSIZED_EVENT_PREVIEW_BYTES),
            },
            Some(original) => FileChange::Update {
                unified_diff: oversized_unified_diff(original, updated, context_radius),
                move_path: None,
            },
        }
    } else {
        match original {
            Some(original) => FileChange::Update {
                unified_diff: TextDiff::from_lines(original, updated)
                    .unified_diff()
                    .context_radius(context_radius)
                    .to_string(),
                move_path: None,
            },
            None => FileChange::Add {
                content: updated.to_string(),
            },
        }
    };
    let committed_change = match original {
        Some(original) => AppliedPatchFileChange::Update {
            move_path: None,
            old_content: original.to_string(),
            overwritten_move_content: None,
            new_content: updated.to_string(),
        },
        None => AppliedPatchFileChange::Add {
            content: updated.to_string(),
            overwritten_content: None,
        },
    };
    let delta = AppliedPatchDelta::from_exact_changes(vec![AppliedPatchChange {
        path: path.clone(),
        change: committed_change,
    }]);
    FileChangeEvent {
        changes: HashMap::from([(event_path, change)]),
        delta: Some(delta),
    }
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut i = index.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(text: &str, index: usize) -> usize {
    let mut i = index.min(text.len());
    while i < text.len() && !text.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn bounded_excerpt(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let head_budget = max_bytes / 2;
    let tail_budget = max_bytes.saturating_sub(head_budget);
    let mut head_end = floor_char_boundary(text, head_budget);
    if let Some(newline_pos) = text[..head_end].rfind('\n')
        && newline_pos >= head_budget / 2
    {
        head_end = newline_pos + 1;
    }
    let raw_tail_start = ceil_char_boundary(text, text.len().saturating_sub(tail_budget));
    let mut tail_start = raw_tail_start.max(head_end);
    if let Some(newline_offset) = text[tail_start..].find('\n') {
        let candidate = tail_start + newline_offset + 1;
        if text.len().saturating_sub(candidate) >= tail_budget / 2 {
            tail_start = candidate;
        }
    }
    let omitted_bytes = tail_start.saturating_sub(head_end);
    let omitted_lines = text[head_end..tail_start]
        .bytes()
        .filter(|&byte| byte == b'\n')
        .count();
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    let mut out = String::with_capacity(head.len() + tail.len() + 128);
    out.push_str(head);
    if !head.is_empty() && !head.ends_with('\n') {
        out.push('\n');
    }
    let _ = writeln!(
        out,
        "... <truncated {omitted_bytes} bytes ({omitted_lines} lines) of {} total bytes> ...",
        text.len()
    );
    out.push_str(tail);
    out
}

fn oversized_unified_diff(original: &str, updated: &str, context_radius: usize) -> String {
    let old_lines: Vec<&str> = original.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = updated.split_inclusive('\n').collect();

    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_lines.len() - prefix
        && suffix < new_lines.len() - prefix
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    if prefix == old_lines.len() && prefix == new_lines.len() {
        return String::new();
    }

    let start = prefix.saturating_sub(context_radius);
    let old_end = (old_lines.len() - suffix + context_radius).min(old_lines.len());
    let new_end = (new_lines.len() - suffix + context_radius).min(new_lines.len());
    let old_slice = &old_lines[start..old_end];
    let new_slice = &new_lines[start..new_end];

    let slice_bytes = old_slice
        .iter()
        .chain(new_slice.iter())
        .map(|line| line.len())
        .sum::<usize>();
    if slice_bytes <= MAX_FILE_CHANGE_DIFF_INPUT_BYTES {
        let old_region = old_slice.concat();
        let new_region = new_slice.concat();
        let mut config = TextDiff::configure();
        config.timeout(OVERSIZED_DIFF_TIMEOUT);
        let diff = config.diff_lines(&old_region, &new_region);
        let mut out = String::new();
        for group in diff.grouped_ops(context_radius) {
            let (Some(first), Some(last)) = (group.first(), group.last()) else {
                continue;
            };
            let old_len = last.old_range().end - first.old_range().start;
            let new_len = last.new_range().end - first.new_range().start;
            let old_start = if old_len == 0 {
                start + first.old_range().start
            } else {
                start + first.old_range().start + 1
            };
            let new_start = if new_len == 0 {
                start + first.new_range().start
            } else {
                start + first.new_range().start + 1
            };
            let _ = writeln!(out, "@@ -{old_start},{old_len} +{new_start},{new_len} @@");
            for op in group {
                for change in diff.iter_changes(&op) {
                    let sign = match change.tag() {
                        ChangeTag::Delete => '-',
                        ChangeTag::Insert => '+',
                        ChangeTag::Equal => ' ',
                    };
                    out.push(sign);
                    out.push_str(change.value());
                    if !change.value().ends_with('\n') {
                        out.push('\n');
                    }
                }
            }
        }
        return bounded_excerpt(&out, MAX_OVERSIZED_EVENT_PREVIEW_BYTES);
    }

    let old_start = if old_slice.is_empty() {
        start
    } else {
        start + 1
    };
    let new_start = if new_slice.is_empty() {
        start
    } else {
        start + 1
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "@@ -{old_start},{} +{new_start},{} @@",
        old_slice.len(),
        new_slice.len()
    );
    let side_budget = MAX_OVERSIZED_EVENT_PREVIEW_BYTES / 2;
    append_bounded_diff_lines(&mut out, '-', old_slice, side_budget);
    append_bounded_diff_lines(&mut out, '+', new_slice, side_budget);
    out
}

fn append_bounded_diff_lines(out: &mut String, sign: char, lines: &[&str], budget: usize) {
    let mut written = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        if written.saturating_add(line.len() + 2) > budget && idx > 0 {
            let remaining_lines = lines.len() - idx;
            let remaining_bytes: usize = lines[idx..].iter().map(|l| l.len()).sum();
            let _ = writeln!(
                out,
                "{sign}... <truncated {remaining_bytes} bytes ({remaining_lines} lines)> ..."
            );
            return;
        }
        out.push(sign);
        if line.len() > budget {
            let end = floor_char_boundary(line, budget);
            out.push_str(&line[..end]);
            let _ = writeln!(
                out,
                " ... <truncated {} bytes on line>",
                line.len().saturating_sub(end)
            );
            written = budget;
        } else {
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push('\n');
            }
            written = written.saturating_add(line.len() + 1);
        }
    }
}

pub(super) fn path_event_key(path: &PathUri) -> PathBuf {
    path.to_abs_path()
        .map(AbsolutePathBuf::into_path_buf)
        .unwrap_or_else(|_| PathBuf::from(path.inferred_native_path_string()))
}
