use codex_context_fragments::set_annotated_content;
use codex_context_fragments::to_annotated_content;
use codex_history::ResponseItemEnvelope;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use uuid::Uuid;

use crate::context::ContextualUserFragment;
use crate::context::UnsupportedMedia;
use crate::util::error_or_panic;
use tracing::info;

// Changing this value would change model-visible IDs and invalidate prompt caches.
const SYNTHETIC_OUTPUT_ID_NAMESPACE: Uuid = Uuid::from_u128(0x90d38d3e_6a5b_4d52_bfe2_2f1e634bfac4);

// Call IDs are scoped to their output kind. Local shell calls use function outputs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PairKey<'a> {
    Function(&'a str),
    Custom(&'a str),
    Search(&'a str),
}

fn call_key(item: &ResponseItem) -> Option<PairKey<'_>> {
    match item {
        ResponseItem::FunctionCall { call_id, .. }
        | ResponseItem::LocalShellCall {
            call_id: Some(call_id),
            ..
        } => Some(PairKey::Function(call_id)),
        ResponseItem::CustomToolCall { call_id, .. } => Some(PairKey::Custom(call_id)),
        ResponseItem::ToolSearchCall {
            call_id: Some(call_id),
            ..
        } => Some(PairKey::Search(call_id)),
        _ => None,
    }
}

fn output_key(item: &ResponseItem) -> Option<PairKey<'_>> {
    match item {
        ResponseItem::FunctionCallOutput {
            call_id: Some(call_id),
            ..
        } => Some(PairKey::Function(call_id)),
        ResponseItem::CustomToolCallOutput { call_id, .. } => Some(PairKey::Custom(call_id)),
        ResponseItem::ToolSearchOutput {
            call_id: Some(call_id),
            ..
        } => Some(PairKey::Search(call_id)),
        _ => None,
    }
}

// Index borrowed IDs by kind so each hash table stores only strings.
#[derive(Default)]
struct PairIndex<'a> {
    functions: HashSet<&'a str>,
    custom: HashSet<&'a str>,
    searches: HashSet<&'a str>,
}

impl<'a> FromIterator<PairKey<'a>> for PairIndex<'a> {
    fn from_iter<T: IntoIterator<Item = PairKey<'a>>>(keys: T) -> Self {
        let mut result = Self::default();
        for key in keys {
            match key {
                PairKey::Function(id) => result.functions.insert(id),
                PairKey::Custom(id) => result.custom.insert(id),
                PairKey::Search(id) => result.searches.insert(id),
            };
        }
        result
    }
}

impl PairIndex<'_> {
    fn contains(&self, key: PairKey<'_>) -> bool {
        match key {
            PairKey::Function(id) => self.functions.contains(id),
            PairKey::Custom(id) => self.custom.contains(id),
            PairKey::Search(id) => self.searches.contains(id),
        }
    }
}

/// Summary of malformed tool pairs removed while reconstructing a persisted thread.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ToolPairRepairReport {
    pub(crate) dropped_calls: Vec<String>,
    pub(crate) dropped_outputs: Vec<String>,
}

impl ToolPairRepairReport {
    pub(crate) fn is_empty(&self) -> bool {
        self.dropped_calls.is_empty() && self.dropped_outputs.is_empty()
    }

    pub(crate) fn warning_message(&self) -> String {
        let mut parts = Vec::new();
        if !self.dropped_calls.is_empty() {
            parts.push(format!("{} tool call(s)", self.dropped_calls.len()));
        }
        if !self.dropped_outputs.is_empty() {
            parts.push(format!("{} tool output(s)", self.dropped_outputs.len()));
        }
        let ids = self
            .dropped_calls
            .iter()
            .chain(self.dropped_outputs.iter())
            .filter(|id| id.as_str() != "<missing-id>")
            .take(8)
            .cloned()
            .collect::<Vec<_>>();
        let suffix = if ids.is_empty() {
            String::new()
        } else {
            format!(" Affected call ids: {}.", ids.join(", "))
        };
        format!(
            "Repaired malformed tool history while loading this thread: dropped {}. \
             These tool calls/results are not visible to the model.{suffix}",
            parts.join(" and ")
        )
    }
}

pub(crate) fn ensure_call_outputs_present(
    items: &mut Vec<ResponseItemEnvelope>,
    restored_through_sequence: u64,
) {
    // Forks and recovered sessions can inherit a call before its output was written.
    let may_be_unfinished = |envelope: &ResponseItemEnvelope| {
        envelope.metadata.as_ref().is_some_and(|metadata| {
            metadata.inherited_user_message
                || metadata
                    .history_sequence
                    .is_some_and(|sequence| sequence <= restored_through_sequence)
        })
    };
    let outputs = items
        .iter()
        .filter_map(|entry| output_key(&entry.item))
        .collect::<PairIndex>();
    let mut missing = Vec::new();
    for (index, envelope) in items.iter().enumerate() {
        let Some(key) = call_key(&envelope.item) else {
            continue;
        };
        if outputs.contains(key) {
            continue;
        }

        let id = envelope.item.id().map(ResponseItemId::as_str);
        let output = match key {
            PairKey::Function(call_id) => {
                if matches!(envelope.item, ResponseItem::LocalShellCall { .. }) {
                    if !may_be_unfinished(envelope) {
                        error_or_panic(format!(
                            "Local shell call output is missing for call id: {call_id}"
                        ));
                    }
                } else {
                    info!("Function call output is missing for call id: {call_id}");
                }
                ResponseItem::FunctionCallOutput {
                    id: synthetic_output_id("fco", id),
                    call_id: Some(call_id.to_owned()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("aborted".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                }
            }
            PairKey::Custom(call_id) => {
                if !may_be_unfinished(envelope) {
                    error_or_panic(format!(
                        "Custom tool call output is missing for call id: {call_id}"
                    ));
                }
                ResponseItem::CustomToolCallOutput {
                    id: synthetic_output_id("ctco", id),
                    call_id: call_id.to_owned(),
                    name: None,
                    output: FunctionCallOutputPayload::from_text("aborted".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                }
            }
            PairKey::Search(call_id) => {
                info!("Tool search output is missing for call id: {call_id}");
                ResponseItem::ToolSearchOutput {
                    id: synthetic_output_id("tso", id),
                    call_id: Some(call_id.to_owned()),
                    status: "completed".to_string(),
                    execution: "client".to_string(),
                    tools: Vec::new(),
                    internal_chat_message_metadata_passthrough: None,
                }
            }
        };
        missing.push((index, ResponseItemEnvelope::new(output)));
    }

    // Insert in reverse so each index still refers to the original call.
    for (index, output) in missing.into_iter().rev() {
        items.insert(index + 1, output);
    }
}

/// Derives a stable ID for a prompt-only output from its source call's item ID.
///
/// Prompt normalization can run repeatedly without persisting its synthetic
/// outputs, so the namespace and name format must remain stable across retries
/// and resumes to preserve prompt-cache reuse. Returning `None` when the source
/// call has no ID preserves the legacy behavior for older history items.
pub(crate) fn synthetic_output_id(prefix: &str, item_id: Option<&str>) -> Option<ResponseItemId> {
    let source_id = item_id.filter(|id| !id.is_empty())?;
    let name = format!("{prefix}:{source_id}");
    Some(ResponseItemId::with_suffix(
        prefix,
        Uuid::new_v5(&SYNTHETIC_OUTPUT_ID_NAMESPACE, name.as_bytes()),
    ))
}

pub(super) fn orphan_outputs(
    items: &[ResponseItemEnvelope],
) -> impl Iterator<Item = (usize, PairKey<'_>)> {
    let calls = items
        .iter()
        .filter_map(|entry| call_key(&entry.item))
        .collect::<PairIndex>();
    items.iter().enumerate().filter_map(move |(position, envelope)| {
        let key = output_key(&envelope.item)?;
        if calls.contains(key)
            || matches!(&envelope.item, ResponseItem::ToolSearchOutput { execution, .. } if execution == "server")
        {
            return None;
        }
        Some((position, key))
    })
}

/// Repair histories where an output is not adjacent to its call batch.
///
/// Sessions written before the tool-pair write barrier existed (and races it could not cover)
/// can contain user context, reasoning, another tool call, or a sibling output between a call
/// and its recorded output. Chat and Anthropic tool protocols require every result to follow
/// its call message immediately, so normalization relocates already-recorded outputs back to
/// their call's block instead of dropping or duplicating them:
/// - the first output of a contiguous call batch seals the assistant message; any other output
///   for that batch moves into the contiguous output block after the first output. This covers
///   partial parallel batches where one sibling output arrives before the others,
/// - a call batch keeps its original call order, and outputs keep their original relative order,
/// - already-adjacent call/output blocks and the context after them are untouched, so unchanged
///   prompt prefixes keep their cache hit,
/// - duplicate outputs for one call id collapse to the first occurrence,
/// - calls without any output and outputs without any call are left to
///   `ensure_call_outputs_present` / `remove_orphan_outputs`.
///
/// Runs before `ensure_call_outputs_present` so a call whose only output was relocated is not
/// given a second synthetic result.
pub(crate) fn reorder_delayed_tool_outputs_after_calls(items: &mut Vec<ResponseItemEnvelope>) {
    // Pair each output with the nearest preceding call of the same id, scoped per call
    // occurrence so reused/synthetic call ids across turns (e.g. `call_0`) stay paired with
    // their own turn instead of collapsing into turn 1's call. Duplicate outputs for the
    // same call occurrence are dropped.
    let mut latest_call_by_id: HashMap<String, usize> = HashMap::new();
    let mut matched_output_for_call: HashMap<usize, usize> = HashMap::new();
    let mut output_positions: Vec<Option<usize>> = vec![None; items.len()];
    let mut dropped_positions: HashSet<usize> = HashSet::new();

    for (index, envelope) in items.iter().enumerate() {
        if let Some(call_id) = tool_call_id(&envelope.item) {
            latest_call_by_id.insert(call_id.to_string(), index);
            continue;
        }
        let Some(call_id) = output_call_id(&envelope.item) else {
            continue;
        };
        if let Some(&call_index) = latest_call_by_id.get(call_id) {
            if matched_output_for_call.insert(call_index, index).is_some() {
                dropped_positions.insert(index);
            } else {
                output_positions[index] = Some(call_index);
            }
        }
    }
    if latest_call_by_id.is_empty() {
        return;
    }

    let mut move_target: HashMap<usize, usize> = HashMap::new();

    // A call batch is a contiguous assistant run of calls and coalescing assistant items
    // (reasoning / assistant messages). Skipping straight past the full assistant block ensures
    // inner calls in a parallel batch are never re-processed as separate sub-batches (which
    // would scramble already-adjacent `[call-a, call-b, out-a, out-b]` outputs).
    let mut start = 0;
    while start < items.len() {
        if tool_call_id(&items[start].item).is_none() {
            start += 1;
            continue;
        }
        let mut batch_call_indices: HashSet<usize> = HashSet::new();
        let mut cursor = start;
        while cursor < items.len() {
            if tool_call_id(&items[cursor].item).is_some() {
                batch_call_indices.insert(cursor);
                cursor += 1;
            } else if is_assistant_coalescing_item(&items[cursor].item) {
                cursor += 1;
            } else {
                break;
            }
        }
        let assistant_block_end = cursor - 1;
        let output_indices: Vec<usize> = (0..items.len())
            .filter(|index| {
                output_positions[*index]
                    .is_some_and(|call_index| batch_call_indices.contains(&call_index))
            })
            .collect();
        if let Some(&first_output) = output_indices.first() {
            let mut contiguous_end = first_output;
            while contiguous_end + 1 < items.len()
                && output_positions[contiguous_end + 1]
                    .is_some_and(|call_index| batch_call_indices.contains(&call_index))
            {
                contiguous_end += 1;
            }
            if first_output > assistant_block_end + 1 {
                // User/developer context, compaction, or another batch split the assistant message
                // from its output. Move the whole output block ahead of the splitter.
                for index in output_indices {
                    move_target.insert(index, assistant_block_end);
                }
            } else {
                // Keep the first output block in place and move only late outputs into it.
                for index in output_indices {
                    if index > contiguous_end {
                        move_target.insert(index, contiguous_end);
                    }
                }
            }
        }
        start = cursor;
    }

    let mut movable: Vec<(usize, usize)> = Vec::new();
    for (index, _) in items.iter().enumerate() {
        if dropped_positions.contains(&index) {
            continue;
        }
        let Some(insert_after) = move_target.get(&index) else {
            continue;
        };
        movable.push((index, *insert_after));
    }
    if movable.is_empty() && dropped_positions.is_empty() {
        return;
    }

    // Group every moved output after the contiguous output block it belongs to, keeping the
    // original relative order of the moved outputs.
    let mut moved_positions: HashSet<usize> = movable.iter().map(|(index, _)| *index).collect();
    let mut outputs_after_block: HashMap<usize, Vec<ResponseItemEnvelope>> = HashMap::new();
    for (index, insert_after) in &movable {
        outputs_after_block
            .entry(*insert_after)
            .or_default()
            .push(items[*index].clone());
    }

    let original = std::mem::take(items);
    let mut rebuilt: Vec<ResponseItemEnvelope> = Vec::with_capacity(original.len());
    for (index, envelope) in original.into_iter().enumerate() {
        if moved_positions.remove(&index) || dropped_positions.remove(&index) {
            continue;
        }
        rebuilt.push(envelope);
        if let Some(outputs) = outputs_after_block.remove(&index) {
            rebuilt.extend(outputs);
        }
    }
    // Defensive: an insertion point that never matched keeps its outputs at the end rather than
    // dropping them; orphan removal and output synthesis still run afterwards.
    for (_, outputs) in outputs_after_block {
        rebuilt.extend(outputs);
    }
    *items = rebuilt;
}

/// Remove malformed tool calls/outputs from a replayed history.
///
/// Replayed history is repaired conservatively: a call/output that cannot form a valid
/// adjacent pair is dropped instead of being moved or synthesized. The returned report is
/// surfaced to the UI so the user knows the model did not see those calls/results.
pub(crate) fn repair_replayed_tool_pairs(
    items: &mut Vec<ResponseItemEnvelope>,
) -> ToolPairRepairReport {
    let mut report = ToolPairRepairReport::default();
    let mut keep = vec![true; items.len()];
    let mut valid_call_indices: HashSet<usize> = HashSet::new();
    let mut valid_outputs: HashSet<usize> = HashSet::new();

    // Find each assistant tool-call block and the contiguous output block that follows it.
    let mut index = 0;
    while index < items.len() {
        if !is_tool_call_item(&items[index].item) {
            index += 1;
            continue;
        }
        let mut block_call_indices = Vec::new();
        let mut cursor = index;
        while cursor < items.len() {
            if is_tool_call_item(&items[cursor].item) {
                block_call_indices.push(cursor);
                cursor += 1;
            } else if matches!(&items[cursor].item, ResponseItem::Message { role, .. } if role == "assistant")
                || matches!(&items[cursor].item, ResponseItem::Reasoning { .. })
            {
                cursor += 1;
            } else {
                break;
            }
        }
        let mut block_output_indices = Vec::new();
        while cursor < items.len() {
            let Some(call_id) = output_call_id(&items[cursor].item) else {
                break;
            };
            if !block_call_indices
                .iter()
                .any(|call_index| tool_call_id(&items[*call_index].item) == Some(call_id))
            {
                break;
            }
            block_output_indices.push(cursor);
            cursor += 1;
        }
        let mut seen_outputs = HashSet::new();
        let mut block_valid_calls = HashSet::new();
        for call_index in block_call_indices {
            let Some(call_id) = tool_call_id(&items[call_index].item) else {
                keep[call_index] = false;
                report.dropped_calls.push("<missing-id>".to_string());
                continue;
            };
            if call_id.is_empty() {
                keep[call_index] = false;
                report.dropped_calls.push("<empty-id>".to_string());
                continue;
            }
            let has_valid_output = block_output_indices
                .iter()
                .any(|output_index| output_call_id(&items[*output_index].item) == Some(call_id));
            if has_valid_output && block_valid_calls.insert(call_id.to_string()) {
                valid_call_indices.insert(call_index);
            } else {
                keep[call_index] = false;
                report.dropped_calls.push(call_id.to_string());
            }
        }
        for output_index in block_output_indices {
            let Some(call_id) = output_call_id(&items[output_index].item) else {
                continue;
            };
            if !block_valid_calls.contains(call_id) {
                keep[output_index] = false;
                report.dropped_outputs.push(call_id.to_string());
            } else if !seen_outputs.insert(call_id.to_string()) {
                keep[output_index] = false;
                report.dropped_outputs.push(call_id.to_string());
            } else {
                valid_outputs.insert(output_index);
            }
        }
        index = cursor.max(index + 1);
    }

    // Drop outputs that are not the first output in a valid block, including late outputs and
    // outputs whose call was dropped.
    for (item_index, envelope) in items.iter().enumerate() {
        if !is_tool_output_item(&envelope.item) || is_standalone_tool_output(&envelope.item) {
            continue;
        }
        if valid_outputs.contains(&item_index) {
            continue;
        }
        keep[item_index] = false;
        if let Some(call_id) = output_call_id(&envelope.item) {
            report.dropped_outputs.push(call_id.to_string());
        } else {
            report.dropped_outputs.push("<missing-id>".to_string());
        }
    }

    // Drop every call that was not paired with an output in its block.
    for (item_index, envelope) in items.iter().enumerate() {
        if !is_tool_call_item(&envelope.item) {
            continue;
        }
        if valid_call_indices.contains(&item_index) {
            continue;
        }
        let call_id = tool_call_id(&envelope.item);
        keep[item_index] = false;
        report.dropped_calls.push(
            call_id
                .filter(|id| !id.is_empty())
                .unwrap_or("<missing-id>")
                .to_string(),
        );
    }

    report.dropped_calls.sort();
    report.dropped_calls.dedup();
    report.dropped_outputs.sort();
    report.dropped_outputs.dedup();
    let mut index = 0;
    items.retain(|_| {
        let retain = keep[index];
        index += 1;
        retain
    });
    report
}

fn is_assistant_coalescing_item(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, .. } if role == "assistant")
        || matches!(item, ResponseItem::Reasoning { .. })
}

fn is_tool_call_item(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::FunctionCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::LocalShellCall { .. }
    )
}

fn is_tool_output_item(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::FunctionCallOutput { .. }
            | ResponseItem::CustomToolCallOutput { .. }
            | ResponseItem::ToolSearchOutput { .. }
    )
}

fn is_standalone_tool_output(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::FunctionCallOutput { call_id: None, .. })
        || matches!(
            item,
            ResponseItem::ToolSearchOutput { execution, .. } if execution == "server"
        )
}

fn tool_call_id(item: &ResponseItem) -> Option<&str> {
    match item {
        ResponseItem::FunctionCall { call_id, .. }
        | ResponseItem::CustomToolCall { call_id, .. }
        | ResponseItem::ToolSearchCall {
            call_id: Some(call_id),
            ..
        }
        | ResponseItem::LocalShellCall {
            call_id: Some(call_id),
            ..
        } => Some(call_id.as_str()),
        _ => None,
    }
}

fn output_call_id(item: &ResponseItem) -> Option<&str> {
    match item {
        ResponseItem::FunctionCallOutput {
            call_id: Some(call_id),
            ..
        }
        | ResponseItem::ToolSearchOutput {
            call_id: Some(call_id),
            ..
        }
        | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id.as_str()),
        _ => None,
    }
}

pub(crate) fn remove_orphan_outputs(items: &mut Vec<ResponseItemEnvelope>) {
    let mut orphan_positions = Vec::new();
    for (position, key) in orphan_outputs(items) {
        let (kind, call_id) = match key {
            PairKey::Function(id) => ("function call", id),
            PairKey::Custom(id) => ("custom tool call", id),
            PairKey::Search(id) => ("tool search", id),
        };
        error_or_panic(format!("Orphan {kind} output for call id: {call_id}"));
        orphan_positions.push(position);
    }

    if !orphan_positions.is_empty() {
        let mut orphan_positions = orphan_positions.into_iter().peekable();
        let mut position = 0;
        items.retain(|_| {
            let retain = orphan_positions.peek() != Some(&position);
            if !retain {
                orphan_positions.next();
            }
            position += 1;
            retain
        });
    }
}

pub(crate) fn remove_corresponding_for(items: &mut Vec<ResponseItemEnvelope>, item: &ResponseItem) {
    if let Some(key) = call_key(item) {
        remove_first_matching(items, |candidate| output_key(candidate) == Some(key));
    } else if let Some(key) = output_key(item) {
        // If both share an ID, a function output belongs to the function call first.
        if let PairKey::Function(id) = key
            && let Some(position) = items.iter().position(|entry| {
                matches!(&entry.item, ResponseItem::FunctionCall { call_id, .. } if call_id == id)
            })
        {
            items.remove(position);
            return;
        }
        remove_first_matching(items, |candidate| call_key(candidate) == Some(key));
    }
}

fn remove_first_matching<F>(items: &mut Vec<ResponseItemEnvelope>, predicate: F)
where
    F: Fn(&ResponseItem) -> bool,
{
    if let Some(pos) = items.iter().position(|envelope| predicate(&envelope.item)) {
        items.remove(pos);
    }
}

/// Replace unsupported media in place, keeping message annotations aligned with their content.
pub(crate) fn strip_unsupported_media(
    input_modalities: &[InputModality],
    items: &mut [ResponseItemEnvelope],
) {
    let supports_images = input_modalities.contains(&InputModality::Image);
    let supports_audio = input_modalities.contains(&InputModality::Audio);
    if supports_images && supports_audio {
        return;
    }

    for envelope in items {
        match &mut envelope.item {
            ResponseItem::Message { .. } => {
                let Some(mut content) = to_annotated_content(&mut envelope.item) else {
                    continue;
                };
                for part in &mut content {
                    let replacement = match part.content() {
                        ContentItem::InputImage { .. } if !supports_images => {
                            UnsupportedMedia::IMAGE
                        }
                        ContentItem::InputAudio { .. } if !supports_audio => {
                            UnsupportedMedia::AUDIO
                        }
                        _ => continue,
                    };
                    *part = replacement.render_fragment().into_parts().1;
                }
                let _ = set_annotated_content(&mut envelope.item, content);
            }
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                let Some(content) = output.content_items_mut() else {
                    continue;
                };
                for part in content {
                    let replacement = match part {
                        FunctionCallOutputContentItem::InputImage { .. } if !supports_images => {
                            UnsupportedMedia::IMAGE
                        }
                        FunctionCallOutputContentItem::InputAudio { .. } if !supports_audio => {
                            UnsupportedMedia::AUDIO
                        }
                        _ => continue,
                    };
                    *part = replacement.render().into();
                }
            }
            ResponseItem::ImageGenerationCall { result, .. } if !supports_images => {
                *result = Arc::default();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::models::ContentItem;
    use codex_protocol::models::ReasoningItemContent;
    use pretty_assertions::assert_eq;

    fn call(call_id: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::FunctionCall {
            id: None,
            name: "shell".to_string(),
            namespace: None,
            arguments: "{}".to_string(),
            encrypted_function_args: None,
            call_id: call_id.to_string(),
            status: None,
            encrypted_content: None,
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn output(call_id: &str, text: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::FunctionCallOutput {
            id: None,
            call_id: Some(call_id.to_string()),
            name: None,
            namespace: None,
            output: FunctionCallOutputPayload::from_text(text.to_string()),
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn user_msg(text: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::Message {
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: text.to_string(),
            }],
            status: None,
            encrypted_content: None,
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn reasoning(text: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::Reasoning {
            id: None,
            summary: Vec::new(),
            content: Some(vec![ReasoningItemContent::ReasoningText {
                text: text.to_string(),
            }]),
            encrypted_content: None,
            internal_chat_message_metadata_passthrough: None,
        })
    }

    #[test]
    fn reorder_leaves_adjacent_parallel_tool_outputs_in_original_order() {
        let original = vec![
            call("call-a"),
            call("call-b"),
            output("call-a", "a"),
            output("call-b", "b"),
        ];
        let mut items = original.clone();
        reorder_delayed_tool_outputs_after_calls(&mut items);
        assert_eq!(items, original);
    }

    #[test]
    fn reorder_treats_reasoning_between_parallel_calls_as_one_batch() {
        let original = vec![
            call("call-a"),
            reasoning("thinking"),
            call("call-b"),
            output("call-a", "a"),
            output("call-b", "b"),
        ];
        let mut items = original.clone();
        reorder_delayed_tool_outputs_after_calls(&mut items);
        assert_eq!(items, original);
    }

    #[test]
    fn reorder_preserves_reused_call_ids_across_turns() {
        let original = vec![
            call("call_0"),
            output("call_0", "turn-1"),
            user_msg("next"),
            call("call_0"),
            output("call_0", "turn-2"),
        ];
        let mut items = original.clone();
        reorder_delayed_tool_outputs_after_calls(&mut items);
        assert_eq!(items, original);
    }

    #[test]
    fn repair_replayed_tool_pairs_deduplicates_duplicate_call_ids_in_same_block() {
        let mut items = vec![call("call-dup"), call("call-dup"), output("call-dup", "ok")];
        let report = repair_replayed_tool_pairs(&mut items);
        assert_eq!(report.dropped_calls, vec!["call-dup"]);
        assert!(report.dropped_outputs.is_empty());
        assert_eq!(items, vec![call("call-dup"), output("call-dup", "ok")]);
    }
}
