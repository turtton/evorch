//! The host side of `github_propose_work` and of a lead's `intake_read`.
//!
//! A proposal is judged on a fresh observation, needs the proposing run to have read the item in
//! this process, and is stored under the fences that observation gave. A lead's read is the
//! intake's read of [`super::read`] under the binding its candidate names, for as long as that
//! binding is current, led by that conversation and watches the repository.

use std::time::{SystemTime, UNIX_EPOCH};

use runtime::github_tools::{
    GithubCaller, GithubItemKind, GithubLeadCaller, GithubProposeAnswer, GithubProposeRequest,
    GithubReadRequest, GithubToolAnswer,
};
use storage::github_binding::GithubExpect;
use storage::github_candidate::{GITHUB_CANDIDATE_PREFIX, GithubProposal, GithubProposeOutcome};
use storage::github_notice::{self, ViewerFence};

use super::delivery::project_key;
use super::evidence::ItemKey;
use super::host::GithubHost;
use super::read::{GithubReadSink, Standing, judge, standing};

impl GithubReadSink {
    pub(super) async fn propose_item(
        &self,
        caller: &GithubCaller,
        request: GithubProposeRequest,
    ) -> GithubProposeAnswer {
        let (host, caller) = (self.host.clone(), caller.clone());
        #[cfg(test)]
        let hook = self
            .before_proposal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // Observing and storing the proposal both block.
        tokio::task::spawn_blocking(move || {
            let proposal = match judged(&host, &caller, request) {
                Ok(proposal) => proposal,
                Err(answer) => return answer,
            };
            #[cfg(test)]
            if let Some(hook) = hook {
                hook();
            }
            store(&host, proposal)
        })
        .await
        .unwrap_or(GithubProposeAnswer::Unavailable)
    }

    pub(super) async fn lead_read_item(
        &self,
        caller: &GithubLeadCaller,
        request: GithubReadRequest,
    ) -> GithubToolAnswer {
        let asking = caller.clone();
        let repo = format!("{}/{}", request.owner, request.name);
        let binding_of = move |host: &GithubHost| {
            let (binding, view) = host.current_binding(&asking.binding_key)?;
            (view.lead_thread.as_deref() == Some(asking.thread.as_str())
                && view.intake_thread == asking.intake_thread
                && view.expect.generation == asking.generation
                && binding
                    .repos
                    .iter()
                    .any(|listed| listed.eq_ignore_ascii_case(&repo)))
            .then(|| (asking.binding_key.clone(), binding))
        };
        match self
            .read_item(&request, binding_of, caller.live.clone())
            .await
        {
            Ok(shown) => GithubToolAnswer::Json(shown.line),
            Err(answer) => answer,
        }
    }
}

/// The proposal to store, or what to answer instead.
fn judged(
    host: &GithubHost,
    caller: &GithubCaller,
    request: GithubProposeRequest,
) -> Result<(GithubProposal, String), GithubProposeAnswer> {
    use GithubProposeAnswer::{ReadFirst, Unavailable};
    let repo = format!("{}/{}", request.owner, request.name);
    let observation = host.observe().map_err(|_| Unavailable)?;
    let (key, binding) = judge(&observation, caller, &repo).ok_or(Unavailable)?;
    let item = ItemKey {
        repo: repo.clone(),
        kind: request.kind,
        number: request.number,
    };
    let seen = host
        .evidence
        .seen((caller.run, caller.generation), &item)
        .ok_or(ReadFirst)?;
    // Who `@me` stands for now, not when the item was read.
    let viewer = if binding
        .ignore
        .iter()
        .chain(&binding.blocked)
        .any(|entry| entry == "@me")
    {
        Some(host.viewer().ok_or(Unavailable)?)
    } else {
        None
    };
    let login = viewer.as_ref().map_or("", |(login, ..)| login.as_str());
    if standing(binding, seen.author_key.as_deref(), login) != Standing::Normal {
        return Err(Unavailable);
    }
    let lead_thread = binding
        .conversation_thread
        .clone()
        .filter(|lead| *lead != caller.thread)
        .ok_or(Unavailable)?;
    let row = observation
        .rows
        .iter()
        .find(|row| row.binding_key == key)
        .ok_or(Unavailable)?;
    if !caller.live.is_live() {
        return Err(Unavailable);
    }
    let proposal = GithubProposal {
        expect: GithubExpect {
            binding_key: key.to_owned(),
            generation: row.generation,
            config_revision: row.config_revision,
        },
        viewer_fence: viewer.map(|(_, epoch, current)| ViewerFence::new(current, epoch)),
        intake_thread: caller.thread.clone(),
        intake_run_id: caller.run.to_string(),
        project_key: project_key(&binding.project_root),
        lead_thread: lead_thread.clone(),
        candidate_id: format!("{GITHUB_CANDIDATE_PREFIX}{}", uuid::Uuid::new_v4().simple()),
        repo,
        kind: stored_kind(request.kind),
        number: request.number,
        author_login: seen.author_key,
        summary: request.summary,
        now_ns: now_ns(),
    };
    Ok((proposal, lead_thread))
}

fn store(
    host: &GithubHost,
    (proposal, lead_thread): (GithubProposal, String),
) -> GithubProposeAnswer {
    match host.storage.github_propose(proposal) {
        Ok(stored) => {
            for diagnostic in &stored.diagnostics {
                host.report(diagnostic.code, &diagnostic.detail());
            }
            match stored.outcome {
                GithubProposeOutcome::Queued { candidate_id, new } => GithubProposeAnswer::Queued {
                    candidate_id,
                    new,
                    lead_thread,
                },
                GithubProposeOutcome::Paused => GithubProposeAnswer::Paused,
                GithubProposeOutcome::Unavailable | GithubProposeOutcome::Stale => {
                    GithubProposeAnswer::Unavailable
                }
            }
        }
        Err(error) => {
            tracing::warn!(%error, "a GitHub candidate could not be stored");
            GithubProposeAnswer::Unavailable
        }
    }
}

const fn stored_kind(kind: GithubItemKind) -> github_notice::GithubItemKind {
    match kind {
        GithubItemKind::Issue => github_notice::GithubItemKind::Issue,
        GithubItemKind::PullRequest => github_notice::GithubItemKind::PullRequest,
        GithubItemKind::Discussion => github_notice::GithubItemKind::Discussion,
    }
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_nanos()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "candidates_tests.rs"]
mod tests;
