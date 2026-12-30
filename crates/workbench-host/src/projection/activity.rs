//! The bus is the only source of live activity. No commit-scanner reconciliation.
use super::*;
use event_bus::{
    AgentRunPhase, CacheMissNotice, CacheMissReason, LifecycleEvent as BusLifecycle, ProviderEvent,
    RequestPurpose, ToolEvent,
};
use std::time::Duration;
use storage::history::rows::{duration_ms, wall_clock_ns};
use workbench_protocol::limits::MAX_NAME_BYTES;
use workbench_protocol::namespaces::execution::{
    CacheMissComponentView, CacheMissNoticeView, CacheMissReasonView, ToolActivityStatus,
    ToolActivityView,
};

/// The latest Agent request of a run and the cache notice it earned. Memory only.
pub(super) struct CacheNoticeState {
    request_id: String,
    notice: Option<CacheMissNoticeView>,
}

fn notice_view(request_id: &str, notice: &CacheMissNotice) -> CacheMissNoticeView {
    CacheMissNoticeView {
        request_id: request_id.to_owned(),
        reason: match notice.reason {
            CacheMissReason::UnexplainedInputChange => CacheMissReasonView::UnexplainedInputChange,
            CacheMissReason::ReuseDropWithoutInputChange => {
                CacheMissReasonView::ReuseDropWithoutInputChange
            }
        },
        components: notice
            .components
            .iter()
            .map(|component| match component {
                event_bus::CacheInputComponent::System => CacheMissComponentView::System,
                event_bus::CacheInputComponent::Tools => CacheMissComponentView::Tools,
                event_bus::CacheInputComponent::History => CacheMissComponentView::History,
                event_bus::CacheInputComponent::ModelSettings => {
                    CacheMissComponentView::ModelSettings
                }
                event_bus::CacheInputComponent::AffinityKey => CacheMissComponentView::AffinityKey,
            })
            .collect(),
    }
}

/// Keep the large input payloads below 2 MiB even with maximally escaped 16 KiB
/// inline inputs and summaries. Above this concurrency, retain only card metadata
/// until completion or run termination. Durable history still has the input.
pub(super) const MAX_LIVE_TOOL_INPUTS: usize = 16;
pub(super) struct LiveTool {
    pub tool: ToolActivityView,
    pub started_ns: i64,
    pub started_monotonic: Duration,
}
impl LiveTool {
    pub fn at(&self, now: Duration) -> ToolActivityView {
        let mut tool = self.tool.clone();
        tool.elapsed_ms = u64::try_from(now.saturating_sub(self.started_monotonic).as_millis())
            .unwrap_or(u64::MAX);
        tool
    }
}
/// The `job-<n>` handle of a `shell {action:"poll", job_id}` call, read from the structured input.
/// Anything else (other actions, other tools, malformed or oversized ids) yields `None`.
fn shell_poll_handle(tool_name: &str, input: Option<&serde_json::Value>) -> Option<String> {
    if tool_name != "shell" {
        return None;
    }
    let input = input?;
    if input.get("action")?.as_str()? != "poll" {
        return None;
    }
    let handle = input.get("job_id")?.as_str()?;
    let number = handle.strip_prefix("job-")?;
    let valid = handle.len() <= MAX_NAME_BYTES
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit());
    valid.then(|| handle.to_owned())
}
pub(super) fn relevant(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Tool(ToolEvent::ToolStarted { .. } | ToolEvent::ToolCompleted { .. })
            | EventKind::Provider(
                ProviderEvent::RequestStarted {
                    purpose: Some(RequestPurpose::Agent),
                    ..
                } | ProviderEvent::CacheReuseObserved {
                    purpose: Some(RequestPurpose::Agent),
                    ..
                },
            )
            | EventKind::Lifecycle(BusLifecycle::AgentRunStateChanged {
                to: AgentRunPhase::Stopped | AgentRunPhase::Done | AgentRunPhase::Error,
                ..
            })
    )
}
impl Projection {
    fn observe_run_model(&self, run: &str, profile: &str, model: &str) {
        if model.is_empty() {
            return;
        }
        let model = queries::protected_text(&format!("{profile}/{model}"), 256);
        let thread = {
            let state = self.state.lock().unwrap();
            if state.observed_models.get(run) == Some(&model) {
                return;
            }
            let Some(summary) = state.models.runs.get(run) else {
                return;
            };
            summary.thread.clone()
        };
        // RunChanged can satisfy a lifecycle wait, so use a thread invalidation instead.
        let event = crate::areas::execution::execution_changed(&self.runtime, thread.clone());
        if event.validate().is_err() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state
            .models
            .runs
            .get(run)
            .is_some_and(|run| run.thread == thread)
        {
            state.observed_models.insert(run.to_owned(), model);
            state.publish(UiEvent::Execution(event), self.limits);
        }
    }

    /// Records the run's latest Agent request and publishes the change of its notice.
    /// `starting` replaces whatever the previous request left; a completion only counts for
    /// the request the run is on, so a late answer never overwrites a newer request.
    fn publish_cache_notice(
        &self,
        run: &str,
        request_id: String,
        notice: Option<CacheMissNoticeView>,
        starting: bool,
    ) {
        let mut state = self.state.lock().unwrap();
        let Some(summary) = state.models.runs.get(run) else {
            return;
        };
        let (thread, run_id) = (summary.thread.clone(), summary.id.clone());
        let previous = state.cache_notices.get(run);
        let current = previous.is_some_and(|entry| entry.request_id == request_id);
        if !starting && !current {
            return;
        }
        let had_notice = previous.is_some_and(|entry| entry.notice.is_some());
        let unchanged = current && previous.is_some_and(|entry| entry.notice == notice);
        state.cache_notices.insert(
            run.to_owned(),
            CacheNoticeState {
                request_id,
                notice: notice.clone(),
            },
        );
        if unchanged || (notice.is_none() && !had_notice) {
            return;
        }
        let event = ExecutionEvent::CacheMissChanged {
            thread,
            run: run_id,
            notice,
        };
        if event.validate().is_ok() {
            state.publish(UiEvent::Execution(event), self.limits);
        }
    }
    pub(super) fn observe_activity(&self, event: event_bus::Event) {
        match event.kind {
            EventKind::Tool(ToolEvent::ToolStarted {
                run_id: Some(run),
                call_id,
                parent_call_id,
                tool_name,
                input,
            }) => {
                let key = (run.clone(), call_id.clone());
                let (thread, epoch, include_input) = {
                    let state = self.state.lock().unwrap();
                    let include_input = state.activities.len() < MAX_LIVE_TOOL_INPUTS
                        || state
                            .activities
                            .get(&key)
                            .is_some_and(|live| live.tool.input.is_some());
                    let Some(run) = state.models.runs.get(&run) else {
                        return;
                    };
                    (run.thread.clone(), state.epoch, include_input)
                };
                let Ok(run) = RunId::new(run) else { return };
                let shell_poll_handle = shell_poll_handle(&tool_name, input.as_ref());
                let input = input.filter(|_| include_input);
                // The activity goes to the owner's own clients as the agent wrote it
                // (ADR 0045 §5). Format exactly once, outside State's lock, using the
                // same formatter as durable E2 rows.
                #[cfg(test)]
                self.activity_formats
                    .fetch_add(usize::from(input.is_some()), Ordering::Relaxed);
                let input = input
                    .as_ref()
                    .map(|v| storage::history::rows::tool_input(&tool_name, v, false));
                let Ok(formatted) = self.bodies.tool(
                    &thread,
                    &run,
                    storage::history::ToolRow {
                        tool_name,
                        call_id,
                        parent_call_id,
                        input,
                        is_error: false,
                        detail: None,
                        duration_ms: None,
                    },
                    false,
                ) else {
                    return;
                };
                let live = LiveTool {
                    tool: ToolActivityView {
                        thread,
                        run,
                        call_id: formatted.call_id,
                        parent_call_id: formatted.parent_call_id,
                        tool_name: formatted.tool_name,
                        input_summary: formatted.input_summary,
                        input: formatted.input,
                        shell_poll_handle,
                        elapsed_ms: 0,
                    },
                    started_ns: wall_clock_ns(event.meta.wall_clock),
                    started_monotonic: event.meta.monotonic,
                };
                let mut state = self.state.lock().unwrap();
                // An invalidation while formatting cannot resurrect old activity.
                if state.epoch != epoch {
                    return;
                }
                let tool = live.at((self.activity_now)());
                // The card takes over the call's preview, in the same step that publishes it.
                state.composing.retire_tool(&key.0, &key.1);
                state.activities.insert(key, live);
                state.publish(
                    UiEvent::Execution(ExecutionEvent::ToolStarted { tool }),
                    self.limits,
                );
            }
            EventKind::Tool(ToolEvent::ToolCompleted {
                run_id: Some(run),
                call_id,
                is_error,
                ..
            }) => {
                let mut state = self.state.lock().unwrap();
                let live = state.activities.remove(&(run.clone(), call_id.clone()));
                let Some(summary) = state.models.runs.get(&run) else {
                    return;
                };
                let event = ExecutionEvent::ToolFinished {
                    thread: summary.thread.clone(),
                    run: summary.id.clone(),
                    call_id,
                    status: if is_error {
                        ToolActivityStatus::Failed
                    } else {
                        ToolActivityStatus::Succeeded
                    },
                    duration_ms: live
                        .map(|v| v.started_ns)
                        .and_then(|start| duration_ms(start, wall_clock_ns(event.meta.wall_clock))),
                };
                if event.validate().is_ok() {
                    state.publish(UiEvent::Execution(event), self.limits);
                }
            }
            EventKind::Provider(ProviderEvent::RequestStarted {
                request_id,
                provider,
                profile,
                model,
                run_id: Some(run),
                purpose: Some(RequestPurpose::Agent),
                cache_input,
                ..
            }) => {
                self.observe_run_model(&run, profile.as_deref().unwrap_or(&provider), &model);
                // The next Agent request replaces the previous notice, whether or not it
                // carries a diagnosis of its own.
                let notice = cache_input
                    .as_ref()
                    .and_then(event_bus::CacheInputDiagnosis::notice)
                    .map(|notice| notice_view(&request_id, &notice));
                self.publish_cache_notice(&run, request_id, notice, true);
            }
            EventKind::Provider(ProviderEvent::CacheReuseObserved {
                request_id,
                run_id: Some(run),
                purpose: Some(RequestPurpose::Agent),
                diagnosis: Some(diagnosis),
                ..
            }) => {
                if let Some(notice) = diagnosis.notice() {
                    let view = notice_view(&request_id, &notice);
                    self.publish_cache_notice(&run, request_id, Some(view), false);
                }
            }
            EventKind::Lifecycle(BusLifecycle::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Stopped | AgentRunPhase::Done | AgentRunPhase::Error,
                ..
            }) => {
                let mut state = self.state.lock().unwrap();
                // The last notice stays after the run ends; a silent run needs no entry.
                if state
                    .cache_notices
                    .get(&run_id)
                    .is_some_and(|entry| entry.notice.is_none())
                {
                    state.cache_notices.remove(&run_id);
                }
                let keys: Vec<_> = state
                    .activities
                    .keys()
                    .filter(|(run, _)| run == &run_id)
                    .cloned()
                    .collect();
                for key in keys {
                    let tool = state.activities.remove(&key).unwrap().tool;
                    state.publish(
                        UiEvent::Execution(ExecutionEvent::ToolFinished {
                            thread: tool.thread,
                            run: tool.run,
                            call_id: tool.call_id,
                            status: ToolActivityStatus::Interrupted,
                            duration_ms: None,
                        }),
                        self.limits,
                    );
                }
            }
            _ => (),
        }
    }
}
