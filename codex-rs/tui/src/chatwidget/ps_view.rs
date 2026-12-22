//! Interactive `/ps` process picker and real-time output viewer.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use codex_utils_elapsed::format_duration;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Widget;
use tokio::sync::watch;
use unicode_segmentation::UnicodeSegmentation;

use super::ChatWidget;
use super::StatusCopyFeedback;
use super::clipboard::CopyNotice;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::BottomPaneView;
use crate::bottom_pane::CancellationEvent;
use crate::bottom_pane::RenderedRows;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionRowDisplay;
use crate::bottom_pane::SelectionViewParams;
use crate::bottom_pane::menu_surface_padding_height;
use crate::bottom_pane::popup_content_width;
use crate::bottom_pane::render_menu_surface;
use crate::bottom_pane::render_scroll_indicators;
use crate::clipboard_copy::CopyFormat;
use crate::exec_cell::PendingLine;
use crate::exec_cell::plain_output_text;
use crate::key_hint;
use crate::keymap::KeymapContext;
use crate::keymap::KeymapContextSet;
use crate::keymap::ListAction;
use crate::keymap::ListKeymap;
use crate::live_wrap::take_prefix_by_width;
use crate::render::renderable::Renderable;
use crate::style::accent_color;
use crate::style::selection_style;
use crate::text_selection::SelectionUnit;
use crate::text_selection::click_count;
use crate::text_selection::is_copy_key;
use crate::width::display_width;
use crate::wrapping::RtOptions;
use crate::wrapping::adaptive_wrap_lines;

pub(super) const PS_LIST_VIEW_ID: &str = "ps-process-list";
pub(super) const PS_OUTPUT_VIEW_ID: &str = "ps-process-output";

const MAX_PS_OUTPUT_LINES: usize = 1_000;
const MAX_RECENT_EXITED: usize = 16;
const MIN_OUTPUT_BODY_ROWS: u16 = 6;
const MAX_OUTPUT_BODY_ROWS: u16 = 20;
const DEFAULT_MAX_CMD_HEADER_ROWS: u16 = 6;
const FALLBACK_SCREEN_HEIGHT: u16 = 24;
const FOOTER_ROWS: u16 = 2;
const WHEEL_SCROLL_LINES: usize = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PsProcessKind {
    Terminal,
    Scheduled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PsProcessStatus {
    Running,
    Exited {
        exit_code: Option<i32>,
        duration_ms: Option<i64>,
    },
}

impl PsProcessStatus {
    fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }
}

#[derive(Clone, Debug)]
struct PsProcessRecord {
    key: String,
    call_id: String,
    command_display: String,
    kind: PsProcessKind,
    status: PsProcessStatus,
    started_at: Instant,
    output_lines: VecDeque<String>,
    pending: PendingLine,
    total_lines_received: usize,
}

impl PsProcessRecord {
    fn new(key: String, call_id: String, command_display: String, kind: PsProcessKind) -> Self {
        Self {
            key,
            call_id,
            command_display,
            kind,
            status: PsProcessStatus::Running,
            started_at: Instant::now(),
            output_lines: VecDeque::new(),
            pending: PendingLine::default(),
            total_lines_received: 0,
        }
    }

    fn push_chunk(&mut self, chunk: &str) {
        let lines: Vec<String> = self.pending.push_lines(chunk).collect();
        for raw_line in lines {
            let line = plain_output_text(raw_line);
            self.push_completed_line(line);
        }
    }

    fn push_completed_line(&mut self, line: String) {
        self.total_lines_received = self.total_lines_received.saturating_add(1);
        if self.output_lines.len() >= MAX_PS_OUTPUT_LINES {
            self.output_lines.pop_front();
        }
        self.output_lines.push_back(line);
    }

    fn backfill_aggregated_output(&mut self, aggregated_output: &str) {
        if !self.output_lines.is_empty() || !self.pending_line_text().is_empty() {
            return;
        }
        if aggregated_output.is_empty() {
            return;
        }
        let mut pending = PendingLine::default();
        for raw_line in pending.push_lines(aggregated_output) {
            self.push_completed_line(plain_output_text(raw_line));
        }
        let trailing = plain_output_text(pending.render());
        if !trailing.is_empty() {
            self.push_completed_line(trailing);
        }
    }

    fn pending_line_text(&self) -> String {
        plain_output_text(self.pending.clone().render())
    }

    fn latest_non_empty_line(&self) -> Option<String> {
        let pending = self.pending_line_text();
        if !pending.trim().is_empty() {
            return Some(pending);
        }
        self.output_lines
            .iter()
            .rev()
            .find(|line| !line.trim().is_empty())
            .cloned()
    }

    fn rendered_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.output_lines.iter().cloned().collect();
        let pending = self.pending_line_text();
        if !pending.is_empty() {
            lines.push(pending);
        }
        lines
    }

    fn elapsed_label(&self) -> String {
        match self.status {
            PsProcessStatus::Running => format_duration(self.started_at.elapsed()),
            PsProcessStatus::Exited {
                duration_ms: Some(ms),
                ..
            } => format_duration(Duration::from_millis(ms.max(0) as u64)),
            PsProcessStatus::Exited {
                duration_ms: None, ..
            } => format_duration(self.started_at.elapsed()),
        }
    }

    fn status_icon(&self) -> Span<'static> {
        match (self.kind, self.status) {
            (PsProcessKind::Scheduled, PsProcessStatus::Running) => "⏱".cyan(),
            (PsProcessKind::Terminal, PsProcessStatus::Running) => "●".green(),
            (
                _,
                PsProcessStatus::Exited {
                    exit_code: Some(0), ..
                },
            ) => "✓".dim(),
            (
                _,
                PsProcessStatus::Exited {
                    exit_code: Some(_), ..
                },
            ) => "✗".red(),
            (
                _,
                PsProcessStatus::Exited {
                    exit_code: None, ..
                },
            ) => "○".dim(),
        }
    }

    fn status_label(&self) -> String {
        match (self.kind, self.status) {
            (PsProcessKind::Scheduled, PsProcessStatus::Running) => "scheduled".to_string(),
            (PsProcessKind::Terminal, PsProcessStatus::Running) => "running".to_string(),
            (PsProcessKind::Scheduled, PsProcessStatus::Exited { .. }) => "ended".to_string(),
            (
                PsProcessKind::Terminal,
                PsProcessStatus::Exited {
                    exit_code: Some(code),
                    ..
                },
            ) => {
                format!("exited ({code})")
            }
            (
                PsProcessKind::Terminal,
                PsProcessStatus::Exited {
                    exit_code: None, ..
                },
            ) => "exited".to_string(),
        }
    }

    fn list_item(&self) -> SelectionItem {
        let key = self.key.clone();
        let id_label = if self.kind == PsProcessKind::Terminal {
            format!("pid {}", self.key)
        } else {
            self.key.clone()
        };
        let name = format!(
            "{id_label} · {} · {}",
            self.status_label(),
            self.elapsed_label()
        );
        let command = sanitize_single_line(&self.command_display);
        let mut description = if command.is_empty() {
            "(command unavailable)".to_string()
        } else {
            command.clone()
        };
        if let Some(latest) = self.latest_non_empty_line() {
            let single_line = sanitize_single_line(&latest);
            let (snippet, remainder, _) = take_prefix_by_width(&single_line, 72);
            if remainder.is_empty() {
                description.push_str(&format!("  ↳ {snippet}"));
            } else {
                description.push_str(&format!("  ↳ {snippet}…"));
            }
        } else if self.kind == PsProcessKind::Terminal && self.status.is_running() {
            description.push_str("  ↳ waiting for output");
        }

        SelectionItem {
            name,
            name_prefix_spans: vec![self.status_icon(), " ".into()],
            description: Some(description),
            actions: vec![Box::new(move |tx| {
                tx.send(AppEvent::OpenPsProcessOutput { key: key.clone() });
            })],
            dismiss_on_select: false,
            search_value: Some(format!("{command} {}", self.key)),
            ..Default::default()
        }
    }
}

#[derive(Default)]
struct PsSharedState {
    active: Vec<PsProcessRecord>,
    recent_exited: VecDeque<PsProcessRecord>,
}

impl PsSharedState {
    fn on_process_begin(
        &mut self,
        key: String,
        call_id: String,
        command_display: String,
        kind: PsProcessKind,
    ) {
        self.recent_exited.retain(|record| record.key != key);
        if let Some(existing) = self.active.iter_mut().find(|record| record.key == key) {
            existing.call_id = call_id;
            existing.command_display = command_display;
            existing.kind = kind;
            existing.status = PsProcessStatus::Running;
            if kind == PsProcessKind::Terminal {
                existing.output_lines.clear();
                existing.pending = PendingLine::default();
                existing.total_lines_received = 0;
                existing.started_at = Instant::now();
            }
        } else {
            self.active
                .push(PsProcessRecord::new(key, call_id, command_display, kind));
        }
    }

    fn on_output_delta(&mut self, call_id: &str, chunk: &str) -> bool {
        if let Some(record) = self
            .active
            .iter_mut()
            .find(|record| record.call_id == call_id)
        {
            record.push_chunk(chunk);
            return true;
        }
        if let Some(record) = self
            .recent_exited
            .iter_mut()
            .find(|record| record.call_id == call_id)
        {
            record.push_chunk(chunk);
            return true;
        }
        false
    }

    fn on_process_end(
        &mut self,
        key: &str,
        call_id: &str,
        exit_code: Option<i32>,
        duration_ms: Option<i64>,
        aggregated_output: Option<&str>,
    ) -> bool {
        let Some(pos) = self
            .active
            .iter()
            .position(|record| record.key == key || record.call_id == call_id)
        else {
            return false;
        };
        let mut record = self.active.remove(pos);
        record.status = PsProcessStatus::Exited {
            exit_code,
            duration_ms,
        };
        if let Some(output) = aggregated_output {
            record.backfill_aggregated_output(output);
        }
        self.recent_exited
            .retain(|existing| existing.key != record.key);
        self.recent_exited.push_front(record);
        while self.recent_exited.len() > MAX_RECENT_EXITED {
            self.recent_exited.pop_back();
        }
        true
    }

    fn on_stop_all(&mut self) {
        let drained: Vec<PsProcessRecord> = self.active.drain(..).collect();
        for mut record in drained.into_iter().rev() {
            record.status = PsProcessStatus::Exited {
                exit_code: None,
                duration_ms: None,
            };
            self.recent_exited
                .retain(|existing| existing.key != record.key);
            self.recent_exited.push_front(record);
        }
        while self.recent_exited.len() > MAX_RECENT_EXITED {
            self.recent_exited.pop_back();
        }
    }

    fn clear_all(&mut self) {
        self.active.clear();
        self.recent_exited.clear();
    }

    fn all_keys_in_display_order(&self) -> Vec<String> {
        self.active
            .iter()
            .chain(self.recent_exited.iter())
            .map(|record| record.key.clone())
            .collect()
    }

    fn get(&self, key: &str) -> Option<&PsProcessRecord> {
        self.active
            .iter()
            .find(|record| record.key == key)
            .or_else(|| self.recent_exited.iter().find(|record| record.key == key))
    }

    fn list_params(&self, selected: Option<usize>) -> SelectionViewParams {
        let active_count = self.active.len();
        let exited_count = self.recent_exited.len();
        let mut items = Vec::with_capacity(active_count + exited_count + 1);
        for record in &self.active {
            items.push(record.list_item());
        }
        for record in &self.recent_exited {
            items.push(record.list_item());
        }
        if items.is_empty() {
            items.push(SelectionItem {
                name: "No background terminals running".to_string(),
                description: Some(
                    "Running background commands and scheduled tasks appear here.".to_string(),
                ),
                is_disabled: true,
                ..Default::default()
            });
        }
        let subtitle = match (active_count, exited_count) {
            (0, 0) => "No active or recent background processes".to_string(),
            (a, 0) => format!("{a} running · Enter to watch live output · /stop to close all"),
            (0, e) => format!("0 running · {e} recently exited · Enter to inspect output"),
            (a, e) => format!("{a} running · {e} recently exited · Enter to watch live output"),
        };
        let total_items = active_count + exited_count;
        SelectionViewParams {
            view_id: Some(PS_LIST_VIEW_ID),
            title: Some("Background processes".to_string()),
            subtitle: Some(subtitle),
            items,
            initial_selected_idx: selected,
            is_searchable: total_items > 8,
            search_placeholder: Some("Search background processes".to_string()),
            row_display: SelectionRowDisplay::SingleLine,
            ..Default::default()
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct PsState {
    shared: Arc<Mutex<PsSharedState>>,
}

impl PsState {
    pub(super) fn on_process_begin(
        &self,
        key: String,
        call_id: String,
        command_display: String,
        kind: PsProcessKind,
    ) {
        if let Ok(mut state) = self.shared.lock() {
            state.on_process_begin(key, call_id, command_display, kind);
        }
    }

    pub(super) fn on_output_delta(&self, call_id: &str, chunk: &str) -> bool {
        self.shared
            .lock()
            .is_ok_and(|mut state| state.on_output_delta(call_id, chunk))
    }

    pub(super) fn on_process_end(
        &self,
        key: &str,
        call_id: &str,
        exit_code: Option<i32>,
        duration_ms: Option<i64>,
        aggregated_output: Option<&str>,
    ) -> bool {
        self.shared.lock().is_ok_and(|mut state| {
            state.on_process_end(key, call_id, exit_code, duration_ms, aggregated_output)
        })
    }

    pub(super) fn on_stop_all(&self) {
        if let Ok(mut state) = self.shared.lock() {
            state.on_stop_all();
        }
    }

    pub(super) fn clear_all(&self) {
        if let Ok(mut state) = self.shared.lock() {
            state.clear_all();
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.shared
            .lock()
            .is_ok_and(|state| state.get(key).is_some())
    }

    fn list_params(&self, selected: Option<usize>) -> SelectionViewParams {
        self.shared
            .lock()
            .map(|state| state.list_params(selected))
            .unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct TextPoint {
    row: usize,
    byte: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PsTextSelection {
    anchor: TextPoint,
    head: TextPoint,
    unit: SelectionUnit,
    dragging: bool,
}

struct PsOutputView {
    shared: Arc<Mutex<PsSharedState>>,
    selected_key: String,
    tx: AppEventSender,
    keys: ListKeymap,
    feedback: StatusCopyFeedback,
    notice: watch::Receiver<CopyNotice>,
    scroll_offset: Cell<usize>,
    follow: Cell<bool>,
    command_expanded: Cell<bool>,
    command_can_expand: Cell<bool>,
    last_body_height: Cell<usize>,
    last_total_wrapped: Cell<usize>,
    view_area: Cell<Rect>,
    body_area: Cell<Rect>,
    rendered_rows: RefCell<Vec<String>>,
    has_real_output: Cell<bool>,
    selection: RefCell<Option<PsTextSelection>>,
    last_click: RefCell<Option<(Instant, u16, u16, u8)>>,
    done: bool,
}

impl PsOutputView {
    fn new(
        shared: Arc<Mutex<PsSharedState>>,
        selected_key: String,
        tx: AppEventSender,
        keys: ListKeymap,
    ) -> Self {
        let (feedback, notice) = watch::channel(None);
        Self {
            shared,
            selected_key,
            tx,
            keys,
            feedback,
            notice,
            scroll_offset: Cell::new(0),
            follow: Cell::new(true),
            command_expanded: Cell::new(false),
            command_can_expand: Cell::new(false),
            last_body_height: Cell::new(usize::from(MIN_OUTPUT_BODY_ROWS)),
            last_total_wrapped: Cell::new(0),
            view_area: Cell::new(Rect::default()),
            body_area: Cell::new(Rect::default()),
            rendered_rows: RefCell::new(Vec::new()),
            has_real_output: Cell::new(false),
            selection: RefCell::new(None),
            last_click: RefCell::new(None),
            done: false,
        }
    }

    fn snapshot_record(&self) -> Option<(PsProcessRecord, usize, usize)> {
        let state = self.shared.lock().ok()?;
        let keys = state.all_keys_in_display_order();
        let total = keys.len();
        let position = keys
            .iter()
            .position(|key| key == &self.selected_key)
            .unwrap_or(0);
        let record = state.get(&self.selected_key)?.clone();
        Some((record, position, total))
    }

    fn switch_process(&mut self, delta: isize) {
        let Ok(state) = self.shared.lock() else {
            return;
        };
        let keys = state.all_keys_in_display_order();
        if keys.len() <= 1 {
            return;
        }
        let current = keys
            .iter()
            .position(|key| key == &self.selected_key)
            .unwrap_or(0);
        let next = (current as isize + delta).rem_euclid(keys.len() as isize) as usize;
        self.selected_key = keys[next].clone();
        self.scroll_offset.set(0);
        self.follow.set(true);
        self.command_expanded.set(false);
        self.command_can_expand.set(false);
        self.clear_selection();
    }

    fn max_scroll_offset(&self) -> usize {
        self.last_total_wrapped
            .get()
            .saturating_sub(self.last_body_height.get())
    }

    fn scroll_up(&self, lines: usize) {
        self.follow.set(false);
        self.scroll_offset
            .set(self.scroll_offset.get().saturating_sub(lines));
    }

    fn scroll_down(&self, lines: usize) {
        let max_offset = self.max_scroll_offset();
        let next = self
            .scroll_offset
            .get()
            .saturating_add(lines)
            .min(max_offset);
        self.scroll_offset.set(next);
        if next >= max_offset && !self.has_selection() {
            self.follow.set(true);
        }
    }

    fn jump_top(&self) {
        self.follow.set(false);
        self.scroll_offset.set(0);
    }

    fn jump_bottom(&self) {
        self.follow.set(true);
        self.scroll_offset.set(self.max_scroll_offset());
    }

    fn toggle_follow(&self) {
        if self.follow.get() {
            self.follow.set(false);
        } else {
            self.clear_selection();
            self.jump_bottom();
        }
    }

    fn has_selection(&self) -> bool {
        self.selected_text().is_some()
    }

    fn clear_selection(&self) {
        self.selection.borrow_mut().take();
    }

    fn show_local_notice(&self, message: String) {
        let duration = Duration::from_secs(3);
        let _ = self
            .feedback
            .send(Some((Instant::now() + duration, Line::from(message.dim()))));
    }

    fn copy_text(&self, text: String, label: String) {
        self.tx.send(AppEvent::CopySelection {
            text: text.into(),
            label,
            format: CopyFormat::PlainText,
            feedback: Some(self.feedback.clone()),
        });
    }

    fn copy_output_or_selection(&self) {
        if let Some(selected) = self.selected_text() {
            self.copy_text(selected, "selection".to_string());
            return;
        }
        let Some((record, _, _)) = self.snapshot_record() else {
            return;
        };
        let text = record.rendered_lines().join("\n");
        if text.is_empty() {
            self.show_local_notice("No output to copy".to_string());
            return;
        }
        self.copy_text(text, format!("process {} output", record.key));
    }

    fn copy_command_or_selection(&self) {
        if let Some(selected) = self.selected_text() {
            self.copy_text(selected, "selection".to_string());
            return;
        }
        let Some((record, _, _)) = self.snapshot_record() else {
            return;
        };
        if record.command_display.is_empty() {
            self.show_local_notice("No command to copy".to_string());
            return;
        }
        self.copy_text(record.command_display, "command".to_string());
    }

    fn screen_height(&self, fallback_height: Option<u16>) -> u16 {
        #[cfg(test)]
        {
            fallback_height.unwrap_or(FALLBACK_SCREEN_HEIGHT)
        }
        #[cfg(not(test))]
        {
            crossterm::terminal::size()
                .map(|(_, rows)| rows)
                .ok()
                .filter(|&rows| rows > 0)
                .or(fallback_height)
                .unwrap_or(FALLBACK_SCREEN_HEIGHT)
        }
    }

    fn max_cmd_header_rows(&self, fallback_height: Option<u16>) -> u16 {
        if !self.command_expanded.get() {
            return DEFAULT_MAX_CMD_HEADER_ROWS;
        }
        let screen_height = self.screen_height(fallback_height);
        ((u32::from(screen_height) * 2) / 3).max(u32::from(DEFAULT_MAX_CMD_HEADER_ROWS)) as u16
    }

    fn toggle_command_expanded(&self) {
        if self.command_expanded.get() {
            self.command_expanded.set(false);
        } else if self.command_can_expand.get() {
            self.command_expanded.set(true);
        }
    }

    fn wrapped_command_lines(
        &self,
        record: &PsProcessRecord,
        width: u16,
        max_rows: u16,
    ) -> (Vec<Line<'static>>, bool) {
        let normalized = record
            .command_display
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let trimmed = normalized.trim();
        let raw_lines: Vec<Line<'static>> = if trimmed.is_empty() {
            vec![Line::from("(command unavailable)")]
        } else {
            trimmed
                .lines()
                .map(|line| Line::from(line.to_string()))
                .collect()
        };
        let prefix = "$ ";
        let indent = "  ";
        let wrap_width = usize::from(width.max(4))
            .saturating_sub(prefix.len())
            .max(1);
        let wrapped = adaptive_wrap_lines(raw_lines, RtOptions::new(wrap_width));
        let total = wrapped.len();
        let can_expand = total > usize::from(DEFAULT_MAX_CMD_HEADER_ROWS);
        let max_rows = usize::from(max_rows.max(1));
        let mut out = Vec::with_capacity(total.min(max_rows));
        for (idx, line) in wrapped.into_iter().take(max_rows).enumerate() {
            let lead = if idx == 0 { prefix } else { indent };
            let mut spans = vec![lead.dim()];
            let content = line_plain_text(&line);
            if idx + 1 == max_rows && total > max_rows {
                let budget = wrap_width.saturating_sub(1);
                let (clipped, _, _) = take_prefix_by_width(&content, budget);
                spans.push(clipped.to_string().fg(accent_color()));
                spans.push("…".dim());
            } else {
                spans.push(content.fg(accent_color()));
            }
            out.push(Line::from(spans));
        }
        if out.is_empty() {
            out.push(Line::from(vec![prefix.dim()]));
        }
        (out, can_expand)
    }

    fn wrapped_output_lines(
        &self,
        record: &PsProcessRecord,
        width: u16,
    ) -> (Vec<Line<'static>>, bool) {
        let raw_lines = record.rendered_lines();
        if raw_lines.is_empty() {
            let placeholder = match (record.kind, record.status) {
                (PsProcessKind::Scheduled, PsProcessStatus::Running) => {
                    "Scheduled task is active. Output is reported when it fires."
                }
                (PsProcessKind::Scheduled, PsProcessStatus::Exited { .. }) => {
                    "Scheduled task has ended."
                }
                (PsProcessKind::Terminal, PsProcessStatus::Running) => "Waiting for output...",
                (PsProcessKind::Terminal, PsProcessStatus::Exited { .. }) => "No output captured.",
            };
            return (vec![Line::from(placeholder.dim().italic())], false);
        }
        let wrap_width = usize::from(width.max(1));
        let mut lines = Vec::new();
        if record.total_lines_received > MAX_PS_OUTPUT_LINES {
            let omitted = record
                .total_lines_received
                .saturating_sub(record.output_lines.len());
            lines.push(Line::from(
                format!("… {omitted} earlier lines omitted (showing latest {MAX_PS_OUTPUT_LINES})")
                    .dim()
                    .italic(),
            ));
        }
        let wrapped = adaptive_wrap_lines(
            raw_lines.into_iter().map(Line::from),
            RtOptions::new(wrap_width),
        );
        lines.extend(wrapped);
        (lines, true)
    }

    fn hit_test_body(&self, column: u16, row: u16, clamp: bool) -> Option<TextPoint> {
        let body = self.body_area.get();
        if body.is_empty() {
            return None;
        }
        if !clamp && !body.contains((column, row).into()) {
            return None;
        }
        let rows = self.rendered_rows.borrow();
        if rows.is_empty() {
            return None;
        }
        let clamped_row = row.clamp(body.top(), body.bottom().saturating_sub(1));
        let relative_row = usize::from(clamped_row.saturating_sub(body.top()));
        let visual_row = self
            .scroll_offset
            .get()
            .saturating_add(relative_row)
            .min(rows.len().saturating_sub(1));
        let line_text = &rows[visual_row];
        let byte = if column < body.left() {
            0
        } else if column >= body.right() {
            line_text.len()
        } else {
            column_to_byte_offset(line_text, usize::from(column.saturating_sub(body.left())))
        };
        Some(TextPoint {
            row: visual_row,
            byte,
        })
    }

    fn ordered_selection_bounds(&self, rows: &[String]) -> Option<(TextPoint, TextPoint)> {
        let selection = self.selection.borrow();
        let selection = selection.as_ref()?;
        if rows.is_empty() {
            return None;
        }
        let clamp_point = |point: TextPoint| {
            let row = point.row.min(rows.len().saturating_sub(1));
            let line = &rows[row];
            let byte = line.floor_char_boundary(point.byte.min(line.len()));
            TextPoint { row, byte }
        };
        let anchor = clamp_point(selection.anchor);
        let head = clamp_point(selection.head);
        let (start, end) = if anchor <= head {
            (anchor, head)
        } else {
            (head, anchor)
        };
        match selection.unit {
            SelectionUnit::Character => (start != end).then_some((start, end)),
            SelectionUnit::Word => {
                let start_range = SelectionUnit::Word.range(&rows[start.row], start.byte);
                let end_range = SelectionUnit::Word.range(&rows[end.row], end.byte);
                let resolved_start = TextPoint {
                    row: start.row,
                    byte: start_range.start,
                };
                let resolved_end = TextPoint {
                    row: end.row,
                    byte: end_range.end,
                };
                (resolved_start != resolved_end).then_some((resolved_start, resolved_end))
            }
            SelectionUnit::Line => {
                let resolved_start = TextPoint {
                    row: start.row,
                    byte: 0,
                };
                let resolved_end = TextPoint {
                    row: end.row,
                    byte: rows[end.row].len(),
                };
                Some((resolved_start, resolved_end))
            }
        }
    }

    fn selected_text(&self) -> Option<String> {
        let rows = self.rendered_rows.borrow();
        let (start, end) = self.ordered_selection_bounds(&rows)?;
        if start.row == end.row {
            let slice = &rows[start.row][start.byte..end.byte];
            return (!slice.is_empty()).then(|| slice.to_string());
        }
        let mut parts = Vec::with_capacity(end.row - start.row + 1);
        parts.push(&rows[start.row][start.byte..]);
        for row in (start.row + 1)..end.row {
            parts.push(rows[row].as_str());
        }
        parts.push(&rows[end.row][..end.byte]);
        let joined = parts.join("\n");
        (!joined.is_empty()).then_some(joined)
    }

    fn footer_hints(&self, total_processes: usize) -> Line<'static> {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut push_hint = |key: &str, label: &str| {
            if !spans.is_empty() {
                spans.push(" · ".dim());
            }
            spans.extend(key_hint::key_label_spans(key));
            spans.push(" ".dim());
            spans.push(label.to_string().dim());
        };
        push_hint("↑/↓", "scroll");
        push_hint("f", if self.follow.get() { "pause" } else { "follow" });
        if total_processes > 1 {
            push_hint("←/→", "switch");
        }
        if self.command_expanded.get() || self.command_can_expand.get() {
            push_hint(
                "e",
                if self.command_expanded.get() {
                    "collapse"
                } else {
                    "expand"
                },
            );
        }
        if self.has_selection() {
            push_hint("c", "copy sel");
        } else {
            push_hint("c", "copy");
            push_hint("C", "cmd");
        }
        push_hint(
            "Esc",
            if self.has_selection() {
                "clear"
            } else {
                "back"
            },
        );
        Line::from(spans)
    }
}

impl BottomPaneView for PsOutputView {
    fn view_id(&self) -> Option<&'static str> {
        Some(PS_OUTPUT_VIEW_ID)
    }

    fn keymap_contexts(&self) -> KeymapContextSet {
        KeymapContextSet::new(KeymapContext::List)
    }

    fn accepts_input_when_disconnected(&self) -> bool {
        true
    }

    fn next_frame_delay(&self) -> Option<Duration> {
        let notice_delay = self
            .notice
            .borrow()
            .as_ref()
            .and_then(|(expiry, _)| expiry.checked_duration_since(Instant::now()));
        let running_delay = self
            .snapshot_record()
            .is_some_and(|(record, _, _)| record.status.is_running())
            .then_some(Duration::from_secs(1));
        match (notice_delay, running_delay) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent, copy_on_select: bool) -> bool {
        let pos = (event.column, event.row).into();
        match event.kind {
            MouseEventKind::ScrollUp => {
                if self.view_area.get().contains(pos) {
                    self.scroll_up(WHEEL_SCROLL_LINES);
                    return true;
                }
                false
            }
            MouseEventKind::ScrollDown => {
                if self.view_area.get().contains(pos) {
                    self.scroll_down(WHEEL_SCROLL_LINES);
                    return true;
                }
                false
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.has_real_output.get()
                    && let Some(point) = self.hit_test_body(event.column, event.row, false)
                {
                    let clicks =
                        click_count(&mut self.last_click.borrow_mut(), event.column, event.row);
                    let unit = SelectionUnit::from_clicks(clicks);
                    self.follow.set(false);
                    *self.selection.borrow_mut() = Some(PsTextSelection {
                        anchor: point,
                        head: point,
                        unit,
                        dragging: true,
                    });
                    return true;
                }
                if self.view_area.get().contains(pos) {
                    self.clear_selection();
                    return true;
                }
                false
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let is_dragging = self.selection.borrow().as_ref().is_some_and(|s| s.dragging);
                if !is_dragging {
                    return false;
                }
                let body = self.body_area.get();
                if event.row < body.top() {
                    self.scroll_up(1);
                } else if event.row >= body.bottom() {
                    self.scroll_down(1);
                }
                if let Some(point) = self.hit_test_body(event.column, event.row, true)
                    && let Some(selection) = self.selection.borrow_mut().as_mut()
                {
                    selection.head = point;
                }
                true
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let was_dragging = self
                    .selection
                    .borrow_mut()
                    .as_mut()
                    .is_some_and(|selection| {
                        let dragging = selection.dragging;
                        selection.dragging = false;
                        dragging
                    });
                if !was_dragging {
                    return false;
                }
                if let Some(selected) = self.selected_text() {
                    if copy_on_select {
                        self.copy_text(selected, "selection".to_string());
                    }
                } else {
                    self.clear_selection();
                }
                true
            }
            _ => false,
        }
    }

    fn handle_key_event(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
            return;
        }
        if is_copy_key(key) {
            if key.kind == KeyEventKind::Press {
                self.copy_output_or_selection();
            }
            return;
        }
        let page_step = self.last_body_height.get().saturating_sub(1).max(1);
        let half_page = (page_step / 2).max(1);
        match self.keys.action_for(key) {
            Some(ListAction::MoveUp) => self.scroll_up(1),
            Some(ListAction::MoveDown) => self.scroll_down(1),
            Some(ListAction::PageUp) => self.scroll_up(page_step),
            Some(ListAction::PageDown) => self.scroll_down(page_step),
            Some(ListAction::JumpTop) => self.jump_top(),
            Some(ListAction::JumpBottom) => self.jump_bottom(),
            Some(ListAction::MoveLeft) => self.switch_process(-1),
            Some(ListAction::MoveRight) => self.switch_process(1),
            Some(ListAction::Cancel) => {
                if self.has_selection() {
                    self.clear_selection();
                } else {
                    self.done = true;
                }
            }
            Some(ListAction::Accept) => {
                if key.kind == KeyEventKind::Press && self.has_selection() {
                    self.copy_output_or_selection();
                }
            }
            None => match (key.code, key.modifiers) {
                (KeyCode::Char('u'), KeyModifiers::CONTROL) => self.scroll_up(half_page),
                (KeyCode::Char('d'), KeyModifiers::CONTROL) => self.scroll_down(half_page),
                (KeyCode::Char('f'), KeyModifiers::NONE) => self.toggle_follow(),
                (KeyCode::Char('e'), KeyModifiers::NONE) => {
                    if key.kind == KeyEventKind::Press {
                        self.toggle_command_expanded();
                    }
                }
                (KeyCode::Char('g'), KeyModifiers::NONE) | (KeyCode::Home, _) => self.jump_top(),
                (KeyCode::Char('G'), KeyModifiers::SHIFT | KeyModifiers::NONE)
                | (KeyCode::End, _) => self.jump_bottom(),
                (KeyCode::Char('['), KeyModifiers::NONE) => self.switch_process(-1),
                (KeyCode::Char(']'), KeyModifiers::NONE) | (KeyCode::Tab, KeyModifiers::NONE) => {
                    self.switch_process(1);
                }
                (KeyCode::BackTab, _) => self.switch_process(-1),
                (KeyCode::Char('c' | 'y'), KeyModifiers::NONE) => {
                    if key.kind == KeyEventKind::Press {
                        self.copy_output_or_selection();
                    }
                }
                (KeyCode::Char('C'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                    if key.kind == KeyEventKind::Press {
                        self.copy_command_or_selection();
                    }
                }
                (KeyCode::Char('q'), KeyModifiers::NONE) => self.done = true,
                _ => {}
            },
        }
    }

    fn prefer_esc_to_handle_key_event(&self) -> bool {
        true
    }

    fn on_ctrl_c(&mut self) -> CancellationEvent {
        if self.has_selection() {
            self.copy_output_or_selection();
            self.clear_selection();
            return CancellationEvent::Handled;
        }
        self.done = true;
        CancellationEvent::Handled
    }

    fn is_complete(&self) -> bool {
        self.done
    }
}

impl Renderable for PsOutputView {
    fn desired_height(&self, width: u16) -> u16 {
        let inner_width = popup_content_width(width).max(1);
        let screen_height = self.screen_height(/*fallback_height*/ None);
        let max_cmd_rows = self.max_cmd_header_rows(Some(screen_height));
        let (cmd_rows, content_rows) = self
            .snapshot_record()
            .map(|(record, _, _)| {
                let (cmd_lines, can_expand) =
                    self.wrapped_command_lines(&record, inner_width, max_cmd_rows);
                self.command_can_expand.set(can_expand);
                let (wrapped, _) = self.wrapped_output_lines(&record, inner_width);
                (cmd_lines.len(), wrapped.len())
            })
            .unwrap_or((1, 1));
        let header_rows = 1u16
            .saturating_add(u16::try_from(cmd_rows).unwrap_or(max_cmd_rows))
            .saturating_add(1);
        let chrome_rows = header_rows
            .saturating_add(FOOTER_ROWS)
            .saturating_add(menu_surface_padding_height());
        let max_body_rows = screen_height
            .saturating_sub(chrome_rows)
            .clamp(2, MAX_OUTPUT_BODY_ROWS);
        let min_body_rows = MIN_OUTPUT_BODY_ROWS.min(max_body_rows);
        let body_rows = u16::try_from(content_rows)
            .unwrap_or(max_body_rows)
            .clamp(min_body_rows, max_body_rows);
        body_rows.saturating_add(chrome_rows)
    }

    fn render(&self, area: Rect, buf: &mut Buffer) {
        self.view_area.set(area);
        if area.is_empty() {
            self.body_area.set(Rect::default());
            return;
        }
        let padded = render_menu_surface(area, buf);
        let inner = if padded.width > 0 && padded.height > 0 {
            padded
        } else {
            area
        };
        if inner.height < 3 || inner.width == 0 {
            self.body_area.set(Rect::default());
            return;
        }

        let Some((record, position, total_processes)) = self.snapshot_record() else {
            self.body_area.set(Rect::default());
            Line::from("Process is no longer available.".dim())
                .render(Rect { height: 1, ..inner }, buf);
            return;
        };

        // Row 0: status badge + pid + elapsed + follow/notice right-aligned.
        let header_row = Rect { height: 1, ..inner };
        let mut title_spans = vec![
            record.status_icon(),
            " ".into(),
            if record.kind == PsProcessKind::Scheduled {
                record.key.clone().bold()
            } else {
                format!("pid {}", record.key).bold()
            },
            " · ".dim(),
            if record.status.is_running() {
                record.status_label().green()
            } else {
                record.status_label().dim()
            },
            " · ".dim(),
            record.elapsed_label().dim(),
        ];
        if total_processes > 1 {
            title_spans.push(" · ".dim());
            title_spans.push(format!("{}/{}", position + 1, total_processes).dim());
        }
        let title_line = Line::from(title_spans);

        let notice_line = self
            .notice
            .borrow()
            .as_ref()
            .filter(|(expiry, _)| *expiry > Instant::now())
            .map(|(_, line)| line.clone());
        let has_notice = notice_line.is_some();
        let follow_badge = if let Some(notice) = notice_line {
            notice
        } else if self.follow.get() {
            Line::from("LIVE".fg(accent_color()).bold())
        } else {
            Line::from("PAUSED".yellow().bold())
        };
        if title_line.width() + 2 + follow_badge.width() <= usize::from(header_row.width) {
            title_line.render(header_row, buf);
            follow_badge.right_aligned().render(header_row, buf);
        } else if has_notice {
            follow_badge.render(header_row, buf);
        } else {
            title_line.render(header_row, buf);
        }

        // Rows 1..: wrapped command display (default up to 6 rows; press `e` to expand up to 2/3 screen height).
        let footer_height = if inner.height >= 5 { FOOTER_ROWS } else { 1 };
        let screen_cmd_cap = self.max_cmd_header_rows(Some(buf.area.height));
        let max_cmd_budget = inner
            .height
            .saturating_sub(1 + footer_height + 2)
            .min(screen_cmd_cap)
            .max(1);
        let (cmd_lines, can_expand) =
            self.wrapped_command_lines(&record, inner.width, max_cmd_budget);
        self.command_can_expand.set(can_expand);
        let visible_cmd_rows = u16::try_from(cmd_lines.len())
            .unwrap_or(max_cmd_budget)
            .min(max_cmd_budget);
        for (idx, cmd_line) in cmd_lines
            .iter()
            .take(usize::from(visible_cmd_rows))
            .enumerate()
        {
            let cmd_row = Rect {
                y: inner.y + 1 + idx as u16,
                height: 1,
                ..inner
            };
            Widget::render(cmd_line, cmd_row, buf);
        }

        let spacer_row = u16::from(
            inner.height >= 1 + visible_cmd_rows + 1 + footer_height + 1 && visible_cmd_rows > 0,
        );
        let header_height = 1u16
            .saturating_add(visible_cmd_rows)
            .saturating_add(spacer_row);
        let body_y = inner.y.saturating_add(header_height);
        let body_height = inner
            .height
            .saturating_sub(header_height)
            .saturating_sub(footer_height);
        let body_rect = Rect::new(inner.x, body_y, inner.width, body_height);
        self.body_area.set(body_rect);

        let (wrapped, has_real_output) = self.wrapped_output_lines(&record, inner.width);
        self.has_real_output.set(has_real_output);
        let plain_rows: Vec<String> = wrapped.iter().map(line_plain_text).collect();
        let total_wrapped = wrapped.len();
        let body_rows = usize::from(body_height);
        self.last_body_height.set(body_rows.max(1));
        self.last_total_wrapped.set(total_wrapped);

        let max_offset = total_wrapped.saturating_sub(body_rows);
        let offset = if self.follow.get() {
            max_offset
        } else {
            self.scroll_offset.get().min(max_offset)
        };
        self.scroll_offset.set(offset);

        let selection_bounds = if has_real_output {
            self.ordered_selection_bounds(&plain_rows)
        } else {
            None
        };
        *self.rendered_rows.borrow_mut() = plain_rows;

        let rows_ref = self.rendered_rows.borrow();
        for (idx, line) in wrapped.iter().skip(offset).take(body_rows).enumerate() {
            let visual_row = offset + idx;
            let y = body_y + idx as u16;
            let row = Rect::new(inner.x, y, inner.width, 1);
            Widget::render(line, row, buf);

            if let Some((start, end)) = selection_bounds
                && visual_row >= start.row
                && visual_row <= end.row
                && let Some(row_text) = rows_ref.get(visual_row)
            {
                let start_byte = if visual_row == start.row {
                    start.byte.min(row_text.len())
                } else {
                    0
                };
                let end_byte = if visual_row == end.row {
                    end.byte.min(row_text.len())
                } else {
                    row_text.len()
                };
                if start_byte < end_byte {
                    let col_start =
                        u16::try_from(display_width(&row_text[..start_byte])).unwrap_or(u16::MAX);
                    let col_end =
                        u16::try_from(display_width(&row_text[..end_byte])).unwrap_or(u16::MAX);
                    let x0 = inner.x.saturating_add(col_start).min(inner.right());
                    let x1 = inner.x.saturating_add(col_end).min(inner.right());
                    if x1 > x0 {
                        buf.set_style(Rect::new(x0, y, x1 - x0, 1), selection_style());
                    }
                }
            }
        }
        drop(rows_ref);

        let gutter_width = area.right().saturating_sub(inner.right());
        if gutter_width > 0 && body_height > 0 {
            let gutter = Rect::new(inner.right(), body_y, gutter_width, body_height);
            render_scroll_indicators(
                gutter,
                buf,
                RenderedRows {
                    has_above: offset > 0,
                    has_below: offset + body_rows < total_wrapped,
                    ..Default::default()
                },
            );
        }

        let footer_y = inner.bottom().saturating_sub(1);
        let footer_row = Rect::new(inner.x, footer_y, inner.width, 1);
        let hints = self.footer_hints(total_processes);
        let line_count = record.rendered_lines().len();
        let count_text = if total_wrapped > body_rows && body_rows > 0 {
            let end_row = (offset + body_rows).min(total_wrapped);
            format!("{}-{end_row}/{total_wrapped}", offset + 1)
        } else {
            format!(
                "{line_count} {}",
                if line_count == 1 { "line" } else { "lines" }
            )
        };
        let count_line = Line::from(count_text.dim());
        if hints.width() + 2 + count_line.width() <= usize::from(footer_row.width) {
            hints.render(footer_row, buf);
            count_line.right_aligned().render(footer_row, buf);
        } else {
            hints.render(footer_row, buf);
        }
    }
}

fn line_plain_text(line: &Line<'_>) -> String {
    let mut text = String::new();
    for span in &line.spans {
        text.push_str(span.content.as_ref());
    }
    text
}

fn column_to_byte_offset(text: &str, target_col: usize) -> usize {
    let mut col = 0usize;
    for (byte_idx, grapheme) in text.grapheme_indices(/*is_extended*/ true) {
        let width = display_width(grapheme);
        if col + width > target_col {
            return byte_idx;
        }
        col = col.saturating_add(width);
    }
    text.len()
}

fn sanitize_single_line(text: &str) -> String {
    text.replace("\r\n", " ↵ ")
        .replace(['\n', '\r'], " ↵ ")
        .trim()
        .to_string()
}

impl ChatWidget {
    pub(crate) fn open_ps_view(&mut self) {
        let selected = self
            .bottom_pane
            .selected_index_for_present_view(PS_LIST_VIEW_ID);
        let params = self.ps_state.list_params(selected);
        if !self
            .bottom_pane
            .replace_selection_view_if_present(PS_LIST_VIEW_ID, params)
        {
            self.bottom_pane
                .show_selection_view(self.ps_state.list_params(/*selected*/ None));
        }
        self.request_redraw();
    }

    pub(crate) fn open_ps_process_output(&mut self, key: &str) {
        if !self.ps_state.contains(key) {
            self.add_error_message(format!(
                "Background process '{key}' is no longer available."
            ));
            return;
        }
        let view = PsOutputView::new(
            Arc::clone(&self.ps_state.shared),
            key.to_string(),
            self.app_event_tx.clone(),
            self.bottom_pane.list_keymap(),
        );
        self.bottom_pane.show_view(Box::new(view));
        self.request_redraw();
    }

    pub(super) fn refresh_ps_views(&mut self) {
        let mut updated = false;
        if let Some(selected) = self
            .bottom_pane
            .selected_index_for_present_view(PS_LIST_VIEW_ID)
            .or_else(|| (self.bottom_pane.active_view_id() == Some(PS_LIST_VIEW_ID)).then_some(0))
        {
            updated |= self.bottom_pane.replace_selection_view_if_present(
                PS_LIST_VIEW_ID,
                self.ps_state.list_params(Some(selected)),
            );
        }
        if self.bottom_pane.active_view_id() == Some(PS_OUTPUT_VIEW_ID) {
            updated = true;
        }
        if updated {
            self.request_redraw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chatwidget::tests::make_chatwidget_manual_with_sender;
    use crate::render::renderable::Renderable;
    use pretty_assertions::assert_eq;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use tokio::sync::mpsc::unbounded_channel;

    fn render_view_to_string(view: &dyn Renderable, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| {
                let area = frame.area();
                view.render(area, frame.buffer_mut());
            })
            .expect("draw");
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            let mut line = String::new();
            for x in 0..width {
                line.push_str(buf[(x, y)].symbol());
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }

    #[test]
    fn ps_output_view_streams_live_and_scrolls_and_switches() {
        let state = PsState::default();
        state.on_process_begin(
            "101".to_string(),
            "call-101".to_string(),
            "cargo test --workspace".to_string(),
            PsProcessKind::Terminal,
        );
        state.on_process_begin(
            "102".to_string(),
            "call-102".to_string(),
            "npm run dev".to_string(),
            PsProcessKind::Terminal,
        );
        for i in 1..=12 {
            state.on_output_delta("call-101", &format!("line {i}\n"));
        }
        state.on_output_delta("call-102", "dev server listening on :3000\n");

        let (tx_raw, mut rx) = unbounded_channel();
        let tx = AppEventSender::new(tx_raw);
        let mut view = PsOutputView::new(
            Arc::clone(&state.shared),
            "101".to_string(),
            tx,
            crate::keymap::RuntimeKeymap::default_list(),
        );

        let initial = render_view_to_string(&view, 80, 14);
        assert!(initial.contains("pid 101"), "got:\n{initial}");
        assert!(initial.contains("LIVE"), "got:\n{initial}");
        assert!(initial.contains("line 12"), "got:\n{initial}");

        // Streaming a new line while in LIVE follow mode appears immediately.
        state.on_output_delta("call-101", "line 13 live!\n");
        let streamed = render_view_to_string(&view, 80, 14);
        assert!(streamed.contains("line 13 live!"), "got:\n{streamed}");

        // Scrolling up pauses follow mode.
        view.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        let paused = render_view_to_string(&view, 80, 14);
        assert!(paused.contains("PAUSED"), "got:\n{paused}");

        // Jumping to top shows line 1.
        view.handle_key_event(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        let at_top = render_view_to_string(&view, 80, 14);
        assert!(at_top.contains("line 1"), "got:\n{at_top}");

        // Pressing 'f' re-enables follow and jumps to latest line.
        view.handle_key_event(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        let resumed = render_view_to_string(&view, 80, 14);
        assert!(resumed.contains("LIVE"), "got:\n{resumed}");
        assert!(resumed.contains("line 13 live!"), "got:\n{resumed}");

        // Switching process with Right arrow displays pid 102.
        view.handle_key_event(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        let switched = render_view_to_string(&view, 80, 14);
        assert!(switched.contains("pid 102"), "got:\n{switched}");
        assert!(
            switched.contains("dev server listening on :3000"),
            "got:\n{switched}"
        );

        // Copying sends AppEvent::CopySelection with full captured output.
        view.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        let event = rx.try_recv().expect("copy event");
        match event {
            AppEvent::CopySelection { text, .. } => {
                assert_eq!(text.as_ref(), "dev server listening on :3000");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Shift+C copies the full command line.
        view.handle_key_event(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SHIFT));
        let cmd_event = rx.try_recv().expect("copy command event");
        match cmd_event {
            AppEvent::CopySelection { text, label, .. } => {
                assert_eq!(text.as_ref(), "npm run dev");
                assert_eq!(label, "command");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Process exit keeps output readable and flips status to exited.
        state.on_process_end("102", "call-102", Some(0), Some(4200), None);
        let exited = render_view_to_string(&view, 80, 14);
        assert!(exited.contains("exited (0)"), "got:\n{exited}");
        assert!(
            exited.contains("dev server listening on :3000"),
            "got:\n{exited}"
        );

        // Esc dismisses output view.
        view.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(view.is_complete());
    }

    #[test]
    fn ps_output_view_supports_mouse_selection_copy_and_full_wrapped_command() {
        let state = PsState::default();
        let long_cmd = "python3 train.py --learning-rate 1e-4 --batch-size 64 --dataset /data/corpus/v2 --checkpoint-dir /tmp/runs/exp-42";
        state.on_process_begin(
            "202".to_string(),
            "call-202".to_string(),
            long_cmd.to_string(),
            PsProcessKind::Terminal,
        );
        state.on_output_delta("call-202", "alpha beta gamma\nsecond output line\n");

        let (tx_raw, mut rx) = unbounded_channel();
        let tx = AppEventSender::new(tx_raw);
        let mut view = PsOutputView::new(
            Arc::clone(&state.shared),
            "202".to_string(),
            tx,
            crate::keymap::RuntimeKeymap::default_list(),
        );

        let rendered = render_view_to_string(&view, 60, 16);
        assert!(
            rendered.contains("--checkpoint-dir")
                && rendered.contains("/tmp/runs/")
                && rendered.contains("exp-42"),
            "expected full wrapped command arguments in header, got:\n{rendered}"
        );

        let body = view.body_area.get();
        // Drag across "beta" on the first output row ("alpha beta gamma").
        assert!(view.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: body.x + 6,
                row: body.y,
                modifiers: KeyModifiers::NONE,
            },
            /*copy_on_select*/ true,
        ));
        assert!(view.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: body.x + 10,
                row: body.y,
                modifiers: KeyModifiers::NONE,
            },
            /*copy_on_select*/ true,
        ));
        assert!(view.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: body.x + 10,
                row: body.y,
                modifiers: KeyModifiers::NONE,
            },
            /*copy_on_select*/ true,
        ));

        let auto_copied = rx.try_recv().expect("auto copy on mouse release");
        match auto_copied {
            AppEvent::CopySelection { text, label, .. } => {
                assert_eq!(text.as_ref(), "beta");
                assert_eq!(label, "selection");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Cmd+C while selection is active copies the selected text.
        view.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::SUPER));
        let cmd_c = rx.try_recv().expect("cmd+c copies selection");
        match cmd_c {
            AppEvent::CopySelection { text, .. } => assert_eq!(text.as_ref(), "beta"),
            other => panic!("unexpected event: {other:?}"),
        }

        // First Esc clears selection instead of closing the view.
        view.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!view.is_complete());
        assert!(!view.has_selection());
    }

    #[tokio::test]
    async fn ps_command_opens_picker_and_streams_into_output_view_while_idle() {
        let (mut chat, _tx, mut rx, _op_rx) = make_chatwidget_manual_with_sender().await;
        let long_cmd = "tail -f /var/log/my-service/production.log --lines=200 --retry --follow=name --sleep-interval=1";
        chat.track_unified_exec_process_begin("call-bg", Some("77"), long_cmd);
        chat.on_exec_command_output_delta("call-bg", "booting...\n");

        chat.open_ps_view();
        assert_eq!(chat.bottom_pane.active_view_id(), Some(PS_LIST_VIEW_ID));
        let list_rendered = render_view_to_string(&chat.bottom_pane, 60, 14);
        assert!(
            list_rendered.contains("pid 77") && !list_rendered.contains("--sleep-interval=1"),
            "expected /ps picker rows to stay single-line without wrapping, got:\n{list_rendered}"
        );

        // Pressing Enter on the picker emits OpenPsProcessOutput.
        chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let open_key = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|ev| match ev {
                AppEvent::OpenPsProcessOutput { key } => Some(key),
                _ => None,
            })
            .expect("expected OpenPsProcessOutput event");
        assert_eq!(open_key, "77");

        chat.open_ps_process_output(&open_key);
        assert_eq!(chat.bottom_pane.active_view_id(), Some(PS_OUTPUT_VIEW_ID));

        // New output arrives while no turn is active (idle) and updates live state.
        assert!(!chat.bottom_pane.is_task_running());
        chat.on_exec_command_output_delta("call-bg", "ready on port 8080\n");

        let rendered = render_view_to_string(&chat.bottom_pane, 60, 16);
        assert!(
            rendered.contains("--lines=200")
                && rendered.contains("--retry")
                && rendered.contains("--follow=name")
                && rendered.contains("interval=1"),
            "expected full wrapped command in output view, got:\n{rendered}"
        );
        assert!(rendered.contains("booting..."), "got:\n{rendered}");
        assert!(rendered.contains("ready on port 8080"), "got:\n{rendered}");

        // Esc closes output view and returns to the /ps process list.
        chat.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(chat.bottom_pane.active_view_id(), Some(PS_LIST_VIEW_ID));
    }

    #[tokio::test]
    async fn ps_tracks_scheduled_tasks_stop_and_aggregated_output_backfill() {
        let (mut chat, _tx, _rx, _op_rx) = make_chatwidget_manual_with_sender().await;

        // 1. Scheduled task appears in /ps and updates when ended.
        chat.on_terminal_interaction(
            "sched:1".to_string(),
            "\0schedule_started\0[cron */5 * * * *] check CI".to_string(),
        );
        chat.open_ps_process_output("sched:1");
        let sched_view = render_view_to_string(&chat.bottom_pane, 90, 14);
        assert!(sched_view.contains("sched:1"), "got:\n{sched_view}");
        assert!(sched_view.contains("scheduled"), "got:\n{sched_view}");

        chat.on_terminal_interaction("sched:1".to_string(), "\0schedule_ended\0".to_string());
        let sched_ended = render_view_to_string(&chat.bottom_pane, 90, 14);
        assert!(sched_ended.contains("ended"), "got:\n{sched_ended}");

        // 2. Process without deltas backfills aggregated_output upon completion.
        chat.track_unified_exec_process_begin("call-late", Some("88"), "echo hello");
        chat.track_unified_exec_process_end_with_details(
            "call-late",
            Some("88"),
            Some(0),
            Some(1500),
            Some("hello from aggregated output\n"),
        );
        chat.open_ps_process_output("88");
        let backfilled = render_view_to_string(&chat.bottom_pane, 90, 14);
        assert!(
            backfilled.contains("hello from aggregated output"),
            "got:\n{backfilled}"
        );
        assert!(backfilled.contains("exited (0)"), "got:\n{backfilled}");

        // 3. /stop preserves buffered output while transitioning running processes to exited.
        chat.track_unified_exec_process_begin("call-stop", Some("99"), "tail -f server.log");
        chat.on_exec_command_output_delta("call-stop", "server started\n");
        chat.open_ps_process_output("99");
        chat.stop_background_terminals_locally();
        let stopped = render_view_to_string(&chat.bottom_pane, 90, 14);
        assert!(stopped.contains("exited"), "got:\n{stopped}");
        assert!(stopped.contains("server started"), "got:\n{stopped}");
    }

    #[test]
    fn ps_output_view_defaults_to_six_command_rows_and_toggles_expand_with_e() {
        let state = PsState::default();
        let multiline_cmd = (1..=30)
            .map(|i| format!("echo step_{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        state.on_process_begin(
            "303".to_string(),
            "call-303".to_string(),
            multiline_cmd,
            PsProcessKind::Terminal,
        );
        state.on_output_delta("call-303", "live body output\n");

        let (tx_raw, _rx) = unbounded_channel();
        let tx = AppEventSender::new(tx_raw);
        let mut view = PsOutputView::new(
            Arc::clone(&state.shared),
            "303".to_string(),
            tx,
            crate::keymap::RuntimeKeymap::default_list(),
        );

        // Default state caps command header at 6 rows and advertises `e expand`.
        let collapsed = render_view_to_string(&view, 80, 30);
        assert!(collapsed.contains("echo step_01"), "got:\n{collapsed}");
        assert!(collapsed.contains("echo step_06"), "got:\n{collapsed}");
        assert!(!collapsed.contains("echo step_07"), "got:\n{collapsed}");
        assert!(collapsed.contains("…"), "got:\n{collapsed}");
        assert!(collapsed.contains("expand"), "got:\n{collapsed}");
        assert!(collapsed.contains("live body output"), "got:\n{collapsed}");

        // Pressing `e` expands up to 2/3 of the 30-row screen (20 rows) and shows `collapse`.
        view.handle_key_event(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        let expanded = render_view_to_string(&view, 80, 30);
        assert!(expanded.contains("echo step_01"), "got:\n{expanded}");
        assert!(expanded.contains("echo step_15"), "got:\n{expanded}");
        assert!(expanded.contains("echo step_20"), "got:\n{expanded}");
        assert!(!expanded.contains("echo step_21"), "got:\n{expanded}");
        assert!(expanded.contains("…"), "got:\n{expanded}");
        assert!(expanded.contains("collapse"), "got:\n{expanded}");
        assert!(expanded.contains("live body output"), "got:\n{expanded}");

        // Pressing `e` again collapses back to 6 rows.
        view.handle_key_event(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        let recollapsed = render_view_to_string(&view, 80, 30);
        assert!(recollapsed.contains("echo step_06"), "got:\n{recollapsed}");
        assert!(!recollapsed.contains("echo step_07"), "got:\n{recollapsed}");
        assert!(recollapsed.contains("expand"), "got:\n{recollapsed}");
    }
}
