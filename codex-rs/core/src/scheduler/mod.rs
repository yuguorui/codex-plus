//! Session-scoped reactive event bus and task scheduler (one-shot timers and
//! recurring cron schedules with optional zero-token condition prechecks).

pub(crate) mod cron;

use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::DateTime;
use chrono::Local;
use chrono::Utc;
use rand::Rng;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::scheduler::cron::CronSchedule;
use crate::session::reactive_notifications::ReactiveNotification;
use crate::session::session::Session;

use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TerminalInteractionEvent;

pub(crate) const MAX_ONE_SHOT_DURATION_SECONDS: u64 = 24 * 60 * 60;
pub(crate) const SCHEDULE_STARTED_MARKER: &str = "\0schedule_started\0";
pub(crate) const SCHEDULE_ENDED_MARKER: &str = "\0schedule_ended\0";

pub(crate) fn format_schedule_display(snapshot: &ScheduledTaskSnapshot) -> String {
    let prompt_preview = snapshot.prompt.lines().next().unwrap_or("").trim();
    let prompt_preview = if prompt_preview.chars().count() > 60 {
        let end = prompt_preview
            .char_indices()
            .nth(60)
            .map(|(i, _)| i)
            .unwrap_or(prompt_preview.len());
        format!("{}…", &prompt_preview[..end])
    } else {
        prompt_preview.to_string()
    };
    match &snapshot.watch_cmd {
        Some(watch) => format!(
            "[{} {} | watch: {}] {}",
            snapshot.kind, snapshot.schedule_spec, watch, prompt_preview
        ),
        None => format!(
            "[{} {}] {}",
            snapshot.kind, snapshot.schedule_spec, prompt_preview
        ),
    }
}

async fn emit_schedule_started(session: &Session, snapshot: &ScheduledTaskSnapshot) {
    let display = format_schedule_display(snapshot);
    session
        .send_event_raw(Event {
            id: snapshot.task_id.clone(),
            msg: EventMsg::TerminalInteraction(TerminalInteractionEvent {
                call_id: snapshot.task_id.clone(),
                process_id: snapshot.task_id.clone(),
                stdin: format!("{SCHEDULE_STARTED_MARKER}{display}"),
            }),
        })
        .await;
}

async fn emit_schedule_ended(session: &Session, task_id: &str) {
    session
        .send_event_raw(Event {
            id: task_id.to_string(),
            msg: EventMsg::TerminalInteraction(TerminalInteractionEvent {
                call_id: task_id.to_string(),
                process_id: task_id.to_string(),
                stdin: SCHEDULE_ENDED_MARKER.to_string(),
            }),
        })
        .await;
}
const MAX_ACTIVE_SCHEDULES: usize = 64;
const WATCH_CMD_TIMEOUT: Duration = Duration::from_secs(30);
const WATCH_CMD_MAX_OUTPUT_BYTES: usize = 8 * 1024;
const MAX_JITTER_SECONDS: u64 = 15;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReactiveEventKind {
    CommandExited {
        process_id: i32,
        exit_code: Option<i32>,
    },
    CommandStillRunning {
        process_id: i32,
    },
    SubagentCompleted {
        thread_id: String,
    },
    SubagentMessage {
        sender: String,
    },
    ScheduleFired {
        schedule_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReactiveEvent {
    pub(crate) sender_id: String,
    pub(crate) aliases: Vec<String>,
    pub(crate) kind: ReactiveEventKind,
}

impl ReactiveEvent {
    pub(crate) fn matches_sender(&self, target: &str) -> bool {
        let target = target.trim();
        self.sender_id == target || self.aliases.iter().any(|alias| alias == target)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TimerCondition {
    Never,
    Any,
    Sender(String),
}

impl TimerCondition {
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("never") => Self::Never,
            Some("any") => Self::Any,
            Some(sender) => Self::Sender(sender.to_string()),
        }
    }

    pub(crate) fn as_label(&self) -> String {
        match self {
            Self::Never => "never".to_string(),
            Self::Any => "any".to_string(),
            Self::Sender(sender) => sender.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WatchMode {
    #[default]
    OnChange,
    OnSuccess,
    OnFailure,
}

impl WatchMode {
    pub(crate) fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("on_change") => Ok(Self::OnChange),
            Some("on_success") => Ok(Self::OnSuccess),
            Some("on_failure") => Ok(Self::OnFailure),
            Some(other) => Err(format!(
                "invalid watch_mode {other:?}: expected \"on_change\", \"on_success\", or \"on_failure\""
            )),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::OnChange => "on_change",
            Self::OnSuccess => "on_success",
            Self::OnFailure => "on_failure",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WatchSpec {
    pub(crate) command: String,
    pub(crate) mode: WatchMode,
    pub(crate) cwd: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub(crate) struct OneShotScheduleRequest {
    pub(crate) duration_seconds: u64,
    pub(crate) prompt: String,
    pub(crate) timer_condition: TimerCondition,
    pub(crate) watch: Option<WatchSpec>,
}

#[derive(Clone, Debug)]
pub(crate) struct CronScheduleRequest {
    pub(crate) cron_expression: String,
    pub(crate) prompt: String,
    pub(crate) max_iterations: Option<u64>,
    pub(crate) exact_timing: bool,
    pub(crate) is_daemon: bool,
    pub(crate) watch: Option<WatchSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScheduledTaskSnapshot {
    pub(crate) task_id: String,
    pub(crate) kind: String,
    pub(crate) schedule_spec: String,
    pub(crate) prompt: String,
    pub(crate) is_daemon: bool,
    pub(crate) next_fire_iso: Option<String>,
    pub(crate) iterations_fired: u64,
    pub(crate) max_iterations: Option<u64>,
    pub(crate) watch_cmd: Option<String>,
    pub(crate) last_status: String,
}

struct ScheduledEntry {
    task_id: String,
    kind: String,
    schedule_spec: String,
    prompt: String,
    is_daemon: bool,
    next_fire_iso: Option<String>,
    iterations_fired: u64,
    max_iterations: Option<u64>,
    watch_cmd: Option<String>,
    last_status: String,
    cancel: CancellationToken,
    session: Weak<Session>,
    handle: Option<JoinHandle<()>>,
}

impl ScheduledEntry {
    fn snapshot(&self) -> ScheduledTaskSnapshot {
        ScheduledTaskSnapshot {
            task_id: self.task_id.clone(),
            kind: self.kind.clone(),
            schedule_spec: self.schedule_spec.clone(),
            prompt: self.prompt.clone(),
            is_daemon: self.is_daemon,
            next_fire_iso: self.next_fire_iso.clone(),
            iterations_fired: self.iterations_fired,
            max_iterations: self.max_iterations,
            watch_cmd: self.watch_cmd.clone(),
            last_status: self.last_status.clone(),
        }
    }
}

pub(crate) struct ReactiveDeliveryGuard {
    in_flight: Arc<AtomicUsize>,
}

impl Drop for ReactiveDeliveryGuard {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::Release);
    }
}

pub(crate) struct TaskScheduler {
    reactive_events: broadcast::Sender<ReactiveEvent>,
    entries: Arc<Mutex<BTreeMap<String, ScheduledEntry>>>,
    next_id: AtomicU64,
    in_flight_deliveries: Arc<AtomicUsize>,
}

impl Default for TaskScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskScheduler {
    pub(crate) fn new() -> Self {
        let (reactive_events, _) = broadcast::channel(128);
        Self {
            reactive_events,
            entries: Arc::new(Mutex::new(BTreeMap::new())),
            next_id: AtomicU64::new(1),
            in_flight_deliveries: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn begin_reactive_delivery(&self) -> ReactiveDeliveryGuard {
        self.in_flight_deliveries.fetch_add(1, Ordering::AcqRel);
        ReactiveDeliveryGuard {
            in_flight: Arc::clone(&self.in_flight_deliveries),
        }
    }

    pub(crate) fn has_in_flight_deliveries(&self) -> bool {
        self.in_flight_deliveries.load(Ordering::Acquire) > 0
    }

    pub(crate) fn has_non_daemon_schedules(&self) -> bool {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.values().any(|entry| !entry.is_daemon)
    }

    pub(crate) fn publish_event(&self, event: ReactiveEvent) {
        let _ = self.reactive_events.send(event);
    }

    pub(crate) fn subscribe_events(&self) -> broadcast::Receiver<ReactiveEvent> {
        self.reactive_events.subscribe()
    }

    pub(crate) fn schedule_one_shot(
        self: &Arc<Self>,
        session: Arc<Session>,
        request: OneShotScheduleRequest,
    ) -> Result<ScheduledTaskSnapshot, String> {
        if request.duration_seconds == 0 || request.duration_seconds > MAX_ONE_SHOT_DURATION_SECONDS
        {
            return Err(format!(
                "duration_seconds must be between 1 and {MAX_ONE_SHOT_DURATION_SECONDS}"
            ));
        }
        if request.prompt.trim().is_empty() {
            return Err("prompt must not be empty".to_string());
        }
        self.ensure_capacity()?;

        let id = self.allocate_id();
        let cancel = CancellationToken::new();
        let fire_at = Local::now() + chrono::Duration::seconds(request.duration_seconds as i64);
        let next_fire_iso = Some(fire_at.to_rfc3339());
        let schedule_spec = format!(
            "in {}s (cancel_on={})",
            request.duration_seconds,
            request.timer_condition.as_label()
        );

        let entry = ScheduledEntry {
            task_id: id.clone(),
            kind: "timer".to_string(),
            schedule_spec,
            prompt: request.prompt.clone(),
            is_daemon: false,
            next_fire_iso,
            iterations_fired: 0,
            max_iterations: Some(1),
            watch_cmd: request.watch.as_ref().map(|w| w.command.clone()),
            last_status: "scheduled".to_string(),
            cancel: cancel.clone(),
            session: Arc::downgrade(&session),
            handle: None,
        };
        let snapshot = entry.snapshot();
        {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.insert(id.clone(), entry);
        }

        let scheduler = Arc::clone(self);
        let task_id = id.clone();
        let initial_snapshot = snapshot.clone();
        let handle = tokio::spawn(async move {
            emit_schedule_started(&session, &initial_snapshot).await;
            let mut event_rx = scheduler.subscribe_events();
            let sleep = tokio::time::sleep(Duration::from_secs(request.duration_seconds));
            tokio::pin!(sleep);

            let fired = loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break false,
                    () = &mut sleep => break true,
                    received = event_rx.recv(), if request.timer_condition != TimerCondition::Never => {
                        match received {
                            Ok(event) => {
                                let should_cancel = match &request.timer_condition {
                                    TimerCondition::Never => false,
                                    TimerCondition::Any => true,
                                    TimerCondition::Sender(target) => event.matches_sender(target),
                                };
                                if should_cancel {
                                    break false;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                if request.timer_condition == TimerCondition::Any {
                                    break false;
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => break false,
                        }
                    }
                }
            };

            let _delivery_guard = fired.then(|| scheduler.begin_reactive_delivery());
            scheduler.remove_entry(&task_id);
            emit_schedule_ended(&session, &task_id).await;
            if !fired {
                return;
            }

            let mut final_prompt = request.prompt;
            if let Some(watch) = request.watch {
                match evaluate_watch(&watch, None).await {
                    WatchOutcome::Trigger { summary, .. } => {
                        final_prompt = format!("{final_prompt}\n\n{summary}");
                    }
                    WatchOutcome::Skip { .. } => return,
                }
            }

            session
                .deliver_reactive_notification(ReactiveNotification::schedule_one_shot(
                    task_id,
                    final_prompt,
                ))
                .await;
        });

        self.attach_handle(&id, handle);
        Ok(snapshot)
    }

    pub(crate) fn schedule_cron(
        self: &Arc<Self>,
        session: Arc<Session>,
        request: CronScheduleRequest,
    ) -> Result<ScheduledTaskSnapshot, String> {
        if request.prompt.trim().is_empty() {
            return Err("prompt must not be empty".to_string());
        }
        if request.max_iterations == Some(0) {
            return Err("max_iterations must be at least 1 when set".to_string());
        }
        let parsed = CronSchedule::parse(&request.cron_expression)?;
        let first_fire = parsed.next_fire_after_now().ok_or_else(|| {
            format!(
                "cron expression {:?} has no upcoming fire time",
                request.cron_expression
            )
        })?;
        self.ensure_capacity()?;

        let id = self.allocate_id();
        let cancel = CancellationToken::new();
        let entry = ScheduledEntry {
            task_id: id.clone(),
            kind: "cron".to_string(),
            schedule_spec: parsed.raw().to_string(),
            prompt: request.prompt.clone(),
            is_daemon: request.is_daemon,
            next_fire_iso: Some(first_fire.to_rfc3339()),
            iterations_fired: 0,
            max_iterations: request.max_iterations,
            watch_cmd: request.watch.as_ref().map(|w| w.command.clone()),
            last_status: "scheduled".to_string(),
            cancel: cancel.clone(),
            session: Arc::downgrade(&session),
            handle: None,
        };
        let snapshot = entry.snapshot();
        {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.insert(id.clone(), entry);
        }

        let scheduler = Arc::clone(self);
        let task_id = id.clone();
        let initial_snapshot = snapshot.clone();
        let handle = tokio::spawn(async move {
            emit_schedule_started(&session, &initial_snapshot).await;
            let mut next_fire = first_fire;
            let mut iterations_fired: u64 = 0;
            let mut last_watch_hash: Option<u64> = None;

            loop {
                let wait_duration = compute_wait_duration(next_fire, request.exact_timing);
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep(wait_duration) => {}
                }

                if session.is_closing() {
                    break;
                }

                let mut body = request.prompt.clone();
                let mut should_deliver = true;
                let mut status_note = "fired".to_string();

                if let Some(watch) = request.watch.as_ref() {
                    match evaluate_watch(watch, last_watch_hash).await {
                        WatchOutcome::Trigger { hash, summary } => {
                            last_watch_hash = Some(hash);
                            body = format!("{body}\n\n{summary}");
                            status_note = "watch triggered".to_string();
                        }
                        WatchOutcome::Skip { hash, reason } => {
                            last_watch_hash = Some(hash);
                            should_deliver = false;
                            status_note = reason;
                        }
                    }
                }

                if should_deliver {
                    iterations_fired += 1;
                    session
                        .deliver_reactive_notification(ReactiveNotification::schedule_cron(
                            task_id.clone(),
                            Utc::now().to_rfc3339(),
                            body,
                            iterations_fired,
                            request.max_iterations,
                        ))
                        .await;
                }

                if request
                    .max_iterations
                    .is_some_and(|max| iterations_fired >= max)
                {
                    break;
                }

                let now = Local::now();
                let anchor = if now > next_fire { now } else { next_fire };
                let Some(upcoming) = parsed.next_fire_after(anchor) else {
                    break;
                };
                next_fire = upcoming;
                scheduler.update_entry(&task_id, |entry| {
                    entry.iterations_fired = iterations_fired;
                    entry.next_fire_iso = Some(next_fire.to_rfc3339());
                    entry.last_status = status_note;
                });
            }

            scheduler.remove_entry(&task_id);
            emit_schedule_ended(&session, &task_id).await;
        });

        self.attach_handle(&id, handle);
        Ok(snapshot)
    }

    pub(crate) fn list(&self) -> Vec<ScheduledTaskSnapshot> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.values().map(ScheduledEntry::snapshot).collect()
    }

    pub(crate) fn status(&self, task_id: &str) -> Option<ScheduledTaskSnapshot> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.get(task_id).map(ScheduledEntry::snapshot)
    }

    pub(crate) fn cancel(&self, task_id: &str) -> bool {
        let removed = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.remove(task_id)
        };
        if let Some(entry) = removed {
            entry.cancel.cancel();
            if let Some(handle) = entry.handle {
                handle.abort();
            }
            if let Some(session) = entry.session.upgrade() {
                let id = entry.task_id;
                tokio::spawn(async move {
                    emit_schedule_ended(&session, &id).await;
                });
            }
            true
        } else {
            false
        }
    }

    pub(crate) fn shutdown_all(&self) {
        let removed: Vec<ScheduledEntry> = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *entries).into_values().collect()
        };
        for entry in removed {
            entry.cancel.cancel();
            if let Some(handle) = entry.handle {
                handle.abort();
            }
        }
    }

    fn allocate_id(&self) -> String {
        let num = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("sched:{num}")
    }

    fn ensure_capacity(&self) -> Result<(), String> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.len() >= MAX_ACTIVE_SCHEDULES {
            return Err(format!(
                "maximum active schedules ({MAX_ACTIVE_SCHEDULES}) reached; cancel existing schedules with manage_task first"
            ));
        }
        Ok(())
    }

    fn attach_handle(&self, task_id: &str, handle: JoinHandle<()>) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.get_mut(task_id) {
            entry.handle = Some(handle);
        } else {
            handle.abort();
        }
    }

    fn update_entry(&self, task_id: &str, update: impl FnOnce(&mut ScheduledEntry)) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.get_mut(task_id) {
            update(entry);
        }
    }

    fn remove_entry(&self, task_id: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.remove(task_id);
    }
}

fn compute_wait_duration(target: DateTime<Local>, exact_timing: bool) -> Duration {
    let base_secs = (target - Local::now()).num_milliseconds().max(0) as u64;
    let base = Duration::from_millis(base_secs);
    if exact_timing || base.is_zero() {
        return base;
    }
    let max_jitter_ms = (base_secs / 10).min(MAX_JITTER_SECONDS * 1000);
    if max_jitter_ms == 0 {
        return base;
    }
    let jitter_ms = rand::rng().random_range(0..=max_jitter_ms);
    base + Duration::from_millis(jitter_ms)
}

enum WatchOutcome {
    Trigger { hash: u64, summary: String },
    Skip { hash: u64, reason: String },
}

async fn evaluate_watch(spec: &WatchSpec, previous_hash: Option<u64>) -> WatchOutcome {
    let mut cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("cmd");
        c.args(["/C", &spec.command]);
        c
    } else {
        let mut c = tokio::process::Command::new("/bin/sh");
        c.args(["-c", &spec.command]);
        c
    };
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    cmd.stdin(std::process::Stdio::null());
    cmd.kill_on_drop(true);

    let output = match tokio::time::timeout(WATCH_CMD_TIMEOUT, cmd.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(err)) => {
            let text = format!("watch_cmd failed to spawn: {err}");
            let hash = hash_watch_state(None, &text);
            return WatchOutcome::Trigger {
                hash,
                summary: format!("[watch_cmd error]\n{text}"),
            };
        }
        Err(_) => {
            let text = format!("watch_cmd timed out after {}s", WATCH_CMD_TIMEOUT.as_secs());
            let hash = hash_watch_state(None, &text);
            return WatchOutcome::Trigger {
                hash,
                summary: format!("[watch_cmd timeout]\n{text}"),
            };
        }
    };

    let exit_code = output.status.code();
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    if combined.len() > WATCH_CMD_MAX_OUTPUT_BYTES {
        let start = combined.floor_char_boundary(combined.len() - WATCH_CMD_MAX_OUTPUT_BYTES);
        combined = format!("...[truncated]\n{}", &combined[start..]);
    }
    let trimmed = combined.trim().to_string();
    let hash = hash_watch_state(exit_code, &trimmed);

    let should_trigger = match spec.mode {
        WatchMode::OnChange => previous_hash != Some(hash),
        WatchMode::OnSuccess => exit_code == Some(0),
        WatchMode::OnFailure => exit_code != Some(0),
    };

    if should_trigger {
        let code_display = exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        let summary = if trimmed.is_empty() {
            format!(
                "[watch_cmd triggered ({}, exit_code={code_display})]: `{}` (no output)",
                spec.mode.as_str(),
                spec.command
            )
        } else {
            format!(
                "[watch_cmd triggered ({}, exit_code={code_display})]: `{}`\n{trimmed}",
                spec.mode.as_str(),
                spec.command
            )
        };
        WatchOutcome::Trigger { hash, summary }
    } else {
        WatchOutcome::Skip {
            hash,
            reason: format!(
                "skipped ({}; exit_code={})",
                spec.mode.as_str(),
                exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_string())
            ),
        }
    }
}

fn hash_watch_state(exit_code: Option<i32>, text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    exit_code.hash(&mut hasher);
    text.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn reactive_event_matches_primary_id_and_aliases() {
        let event = ReactiveEvent {
            sender_id: "cmd:1001".to_string(),
            aliases: vec!["1001".to_string()],
            kind: ReactiveEventKind::CommandExited {
                process_id: 1001,
                exit_code: Some(0),
            },
        };
        assert!(event.matches_sender("cmd:1001"));
        assert!(event.matches_sender("1001"));
        assert!(!event.matches_sender("cmd:1002"));
    }

    #[tokio::test]
    async fn watch_on_change_skips_identical_output_and_triggers_on_diff() {
        let spec = WatchSpec {
            command: "echo steady".to_string(),
            mode: WatchMode::OnChange,
            cwd: None,
        };
        let first = evaluate_watch(&spec, None).await;
        let first_hash = match first {
            WatchOutcome::Trigger { hash, summary } => {
                assert!(summary.contains("steady"));
                hash
            }
            WatchOutcome::Skip { .. } => panic!("first watch tick should trigger"),
        };
        let second = evaluate_watch(&spec, Some(first_hash)).await;
        assert!(matches!(second, WatchOutcome::Skip { .. }));
    }

    #[tokio::test]
    async fn watch_on_success_and_on_failure_filter_by_exit_code() {
        let fail_spec = WatchSpec {
            command: "exit 1".to_string(),
            mode: WatchMode::OnSuccess,
            cwd: None,
        };
        assert!(matches!(
            evaluate_watch(&fail_spec, None).await,
            WatchOutcome::Skip { .. }
        ));

        let on_failure = WatchSpec {
            command: "exit 1".to_string(),
            mode: WatchMode::OnFailure,
            cwd: None,
        };
        assert!(matches!(
            evaluate_watch(&on_failure, None).await,
            WatchOutcome::Trigger { .. }
        ));
        assert_eq!(
            WatchMode::parse(Some("on_failure")),
            Ok(WatchMode::OnFailure)
        );
    }
}
