//! The cause that a restart recipe observation attaches to a refusal, with a bounded thread ID.
use runtime::{RunId, quiesce::RestartBlockerKind};

const MAX_THREAD_BYTES: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparationCause {
    pub run: RunId,
    pub thread: Option<String>,
    pub blocker: Option<RestartBlockerKind>,
    pub uninterruptible_tool: Option<runtime::quiesce::UninterruptibleTool>,
    pub reason: Option<PreparationCauseReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparationCauseReason {
    ArchivedChildWithoutAuthority,
    ThreadLedgerChanged,
}

impl PreparationCauseReason {
    pub fn remediation(self) -> &'static str {
        match self {
            Self::ArchivedChildWithoutAuthority => {
                "unarchive the thread or wait for the child to finish before retrying"
            }
            Self::ThreadLedgerChanged => "inspect the current thread or lane before retrying",
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl PreparationCause {
    pub(crate) fn archived_child(
        members: impl IntoIterator<Item = runtime::RestartRecipeDiagnosticMember>,
        is_archived: impl Fn(&str) -> bool,
    ) -> Option<Self> {
        members.into_iter().find_map(|m| {
            let thread = m.thread.as_deref()?;
            (m.active && !m.lane && m.parent.is_some() && is_archived(thread)).then(|| {
                Self::new(
                    m.run,
                    Some(thread),
                    Some(PreparationCauseReason::ArchivedChildWithoutAuthority),
                )
            })
        })
    }

    pub(crate) fn archived_child_message(&self) -> String {
        let thread = self.thread.as_deref().unwrap_or_default();
        let advice = PreparationCauseReason::ArchivedChildWithoutAuthority.remediation();
        format!(
            "unfinished child {} of archived thread {thread} has no current execution authority; {advice}",
            self.run
        )
    }

    pub(crate) fn new(
        run: RunId,
        thread: Option<&str>,
        reason: Option<PreparationCauseReason>,
    ) -> Self {
        Self {
            run,
            thread: thread.map(|thread| {
                let mut bounded = String::new();
                for ch in thread.chars().filter(|c| !c.is_control()) {
                    if bounded.len() + ch.len_utf8() > MAX_THREAD_BYTES {
                        break;
                    }
                    bounded.push(ch);
                }
                bounded
            }),
            blocker: None,
            uninterruptible_tool: None,
            reason,
        }
    }
}
