use crate::function_tool::FunctionCallError;
use crate::tools::handlers::file_path::summarize_tool_argument;
use crate::tools::handlers::file_state::normalize_file_content;

pub(super) const MAX_EDIT_FILE_SIZE: u64 = 512 * 1024 * 1024;

pub(super) struct EditContentRequest<'a> {
    pub old_string: &'a str,
    pub new_string: &'a str,
    pub replace_all: bool,
}

pub(super) struct PreparedEdit {
    pub updated_content: String,
}

pub(super) fn prepare_edit(
    request: EditContentRequest<'_>,
    original: Option<&str>,
) -> Result<PreparedEdit, FunctionCallError> {
    if request.new_string.len() > MAX_EDIT_FILE_SIZE as usize {
        return Err(FunctionCallError::RespondToModel(format!(
            "Replacement content is too large ({} bytes). Maximum editable file size is {MAX_EDIT_FILE_SIZE} bytes.",
            request.new_string.len()
        )));
    }
    let Some(original) = original else {
        if request.old_string.is_empty() {
            return Ok(PreparedEdit {
                updated_content: request.new_string.to_string(),
            });
        }
        return Err(FunctionCallError::RespondToModel(
            "File does not exist.".to_string(),
        ));
    };

    if request.old_string.is_empty() {
        if !normalize_file_content(original).trim().is_empty() {
            return Err(FunctionCallError::RespondToModel(
                "Cannot create new file - file already exists.".to_string(),
            ));
        }
        return Ok(PreparedEdit {
            updated_content: request.new_string.to_string(),
        });
    }

    let actual_old_string = find_actual_string(original, request.old_string).ok_or_else(|| {
        let old_string = summarize_tool_argument(request.old_string);
        FunctionCallError::RespondToModel(format!(
            "String to replace not found in file.\nString: {old_string}"
        ))
    })?;
    let matches = original.matches(&actual_old_string).count();
    if matches > 1 && !request.replace_all {
        let old_string = summarize_tool_argument(request.old_string);
        return Err(FunctionCallError::RespondToModel(format!(
            "Found {matches} matches of the string to replace, but replace_all is false. To replace all occurrences, set replace_all to true. To replace only one occurrence, please provide more context to uniquely identify the instance.\nString: {old_string}"
        )));
    }

    let file_uses_crlf = detect_file_uses_crlf(original);
    let actual_new_string = preserve_line_endings(
        file_uses_crlf,
        &preserve_quote_style(request.old_string, &actual_old_string, request.new_string),
    );
    let strip_trailing_newline = actual_new_string.is_empty()
        && !actual_old_string.ends_with('\n')
        && original
            .match_indices(&actual_old_string)
            .all(|(start, matched)| {
                let at_line_start = start == 0 || original.as_bytes()[start - 1] == b'\n';
                let after = &original[start + matched.len()..];
                at_line_start && (after.starts_with("\r\n") || after.starts_with('\n'))
            });
    let updated_content = if strip_trailing_newline {
        let mut result = String::with_capacity(original.len());
        let mut last = 0;
        let max_replacements = if request.replace_all { usize::MAX } else { 1 };
        for (start, matched) in original
            .match_indices(&actual_old_string)
            .take(max_replacements)
        {
            result.push_str(&original[last..start]);
            let after_start = start + matched.len();
            let newline_len = if original[after_start..].starts_with("\r\n") {
                2
            } else {
                1
            };
            last = after_start + newline_len;
        }
        result.push_str(&original[last..]);
        result
    } else if request.replace_all {
        validate_updated_size(
            original.len(),
            actual_old_string.len(),
            actual_new_string.len(),
            original.matches(&actual_old_string).count(),
        )?;
        original.replace(&actual_old_string, &actual_new_string)
    } else {
        validate_updated_size(
            original.len(),
            actual_old_string.len(),
            actual_new_string.len(),
            1,
        )?;
        original.replacen(&actual_old_string, &actual_new_string, 1)
    };
    if updated_content == original {
        return Err(FunctionCallError::RespondToModel(
            "No changes to make: the requested replacement leaves the file unchanged.".to_string(),
        ));
    }
    Ok(PreparedEdit { updated_content })
}

fn validate_updated_size(
    original_size: usize,
    search_size: usize,
    replacement_size: usize,
    replacement_count: usize,
) -> Result<(), FunctionCallError> {
    let removed_size = search_size.checked_mul(replacement_count);
    let added_size = replacement_size.checked_mul(replacement_count);
    let updated_size = removed_size
        .and_then(|removed_size| original_size.checked_sub(removed_size))
        .and_then(|remaining_size| {
            added_size.and_then(|added_size| remaining_size.checked_add(added_size))
        });
    if updated_size.is_none_or(|size| size > MAX_EDIT_FILE_SIZE as usize) {
        return Err(FunctionCallError::RespondToModel(format!(
            "The edited file would exceed the maximum editable file size of {MAX_EDIT_FILE_SIZE} bytes. Use smaller replacements or another editing strategy."
        )));
    }
    Ok(())
}

fn find_actual_string(file_content: &str, search_string: &str) -> Option<String> {
    if file_content.contains(search_string) {
        return Some(search_string.to_string());
    }

    let search_string = if file_content.contains("\r\n") {
        search_string.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        search_string.to_string()
    };
    if file_content.contains(&search_string) {
        return Some(search_string);
    }

    let normalized_search = normalize_quotes(&search_string);
    let normalized_file = normalize_quotes(file_content);
    let start_byte = normalized_file.find(&normalized_search)?;
    let start_char = normalized_file[..start_byte].chars().count();
    let char_count = normalized_search.chars().count();
    Some(
        file_content
            .chars()
            .skip(start_char)
            .take(char_count)
            .collect(),
    )
}

fn detect_file_uses_crlf(content: &str) -> bool {
    let mut crlf_count = 0usize;
    let mut lf_count = 0usize;
    let bytes = content.as_bytes();
    for (idx, &byte) in bytes.iter().enumerate() {
        if byte == b'\n' {
            if idx > 0 && bytes[idx - 1] == b'\r' {
                crlf_count += 1;
            } else {
                lf_count += 1;
            }
        }
    }
    crlf_count > 0 && crlf_count >= lf_count
}

fn preserve_line_endings(file_uses_crlf: bool, new_string: &str) -> String {
    if file_uses_crlf {
        new_string.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        new_string.to_string()
    }
}

fn normalize_quotes(value: &str) -> String {
    value.replace(['‘', '’'], "'").replace(['“', '”'], "\"")
}

fn preserve_quote_style(old_string: &str, actual_old_string: &str, new_string: &str) -> String {
    if old_string == actual_old_string {
        return new_string.to_string();
    }

    let use_curly_double = actual_old_string.contains(['“', '”']);
    let use_curly_single = actual_old_string.contains(['‘', '’']);
    new_string
        .chars()
        .enumerate()
        .map(|(index, character)| match character {
            '\"' if use_curly_double && is_opening_quote(new_string, index) => '“',
            '\"' if use_curly_double => '”',
            '\'' if use_curly_single && is_opening_quote(new_string, index) => '‘',
            '\'' if use_curly_single => '’',
            _ => character,
        })
        .collect()
}

fn is_opening_quote(value: &str, char_index: usize) -> bool {
    if char_index == 0 {
        return true;
    }
    value.chars().nth(char_index - 1).is_some_and(|character| {
        character.is_whitespace() || matches!(character, '(' | '[' | '{' | '—' | '–')
    })
}

#[cfg(test)]
#[path = "file_edit_content_tests.rs"]
mod tests;

#[cfg(test)]
mod regression_tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn deleting_midline_suffix_does_not_consume_trailing_newline() {
        let edit = prepare_edit(
            EditContentRequest {
                old_string: "bar",
                new_string: "",
                replace_all: false,
            },
            Some("foo bar\nbaz\n"),
        )
        .expect("prepare mid-line deletion");

        assert_eq!(edit.updated_content, "foo \nbaz\n");
    }

    #[test]
    fn replace_all_deletion_does_not_skip_matches_without_trailing_newline() {
        let mixed_midline = prepare_edit(
            EditContentRequest {
                old_string: "foo",
                new_string: "",
                replace_all: true,
            },
            Some("foo\nfoo bar\nfoo\n"),
        )
        .expect("replace_all with mid-line match");
        assert_eq!(mixed_midline.updated_content, "\n bar\n\n");

        let eof_no_newline = prepare_edit(
            EditContentRequest {
                old_string: "beta",
                new_string: "",
                replace_all: true,
            },
            Some("alpha\nbeta\nbeta"),
        )
        .expect("replace_all with match at EOF without newline");
        assert_eq!(eof_no_newline.updated_content, "alpha\n\n");

        let all_whole_lines = prepare_edit(
            EditContentRequest {
                old_string: "beta",
                new_string: "",
                replace_all: true,
            },
            Some("beta\nalpha\nbeta\n"),
        )
        .expect("replace_all where every match is a whole line");
        assert_eq!(all_whole_lines.updated_content, "alpha\n");
    }

    #[test]
    fn curly_quote_search_with_crlf_does_not_double_cr() {
        let edit = prepare_edit(
            EditContentRequest {
                old_string: "The \"old\"\r\nvalue",
                new_string: "The \"new\"\r\nvalue",
                replace_all: false,
            },
            Some("The “old”\r\nvalue\r\n"),
        )
        .expect("prepare curly-quote CRLF edit");

        assert_eq!(edit.updated_content, "The “new”\r\nvalue\r\n");
    }

    #[test]
    fn single_line_to_multiline_replacement_preserves_file_crlf() {
        let edit = prepare_edit(
            EditContentRequest {
                old_string: "beta",
                new_string: "BETA1\nBETA2\r\nBETA3",
                replace_all: false,
            },
            Some("alpha\r\nbeta\r\ngamma\r\n"),
        )
        .expect("prepare single-line to multiline CRLF edit");

        assert_eq!(
            edit.updated_content,
            "alpha\r\nBETA1\r\nBETA2\r\nBETA3\r\ngamma\r\n"
        );
    }
}
