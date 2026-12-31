//! Resolving the user's Discord bindings against what the host knows (ADR 0047 §1, D-09).
//!
//! A binding in the user's configuration is only a claim. It becomes a
//! [`ResolvedBinding`] when the registered project whose canonical root it names exists
//! and the stored intake thread belongs to that project as a plain, dedicated root
//! conversation. A display name, a `ProjectId` or a path the caller supplies is never
//! the proof, and a missing record is never replaced by the caller's word.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use config::{
    ConnectionGeneration, DiscordBinding, DiscordConfig, DiscordEpochLedger, DiscordEpochs,
    DiscordId, IntakeGeneration, PolicyVersion,
};
use runtime::discord_intake::{DiscordIntakeAuthority, IntakeClaim, IntakeSource};
use storage::thread_root_start::StartKind;
use storage::threads::ThreadRow;
use workspace_state::{ProjectId, ProjectRecord, ThreadChatRole, ThreadRecord};

/// The roots recorded for a thread when each began, each with how it began.
pub type StartRecords = Vec<(String, StartKind)>;

/// Why a binding does not resolve. Deliberately coarse and free of secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingRejection {
    Disabled,
    RootUnavailable,
    ProjectNotRegistered,
    ThreadNotFound,
    ThreadOfAnotherProject,
    ThreadNotDedicated,
    ThreadHasWorkHistory,
    EpochNotRecorded,
    ProjectAlreadyBound,
}

impl BindingRejection {
    /// A short sentence for the owner when the rejected thing is a thread, free of secrets.
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            Self::ThreadNotFound => "that thread was not found",
            Self::ThreadOfAnotherProject => "that thread belongs to another project",
            Self::ThreadNotDedicated => {
                "it must be an ordinary, not archived conversation that is not a lane, a branch or a helper"
            }
            Self::ThreadHasWorkHistory => {
                "it has work history, and an intake needs a thread with none"
            }
            Self::Disabled
            | Self::RootUnavailable
            | Self::ProjectNotRegistered
            | Self::EpochNotRecorded
            | Self::ProjectAlreadyBound => "the project could not be matched",
        }
    }
}

/// A binding the host has matched to a registered project and its intake thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBinding {
    pub name: String,
    pub project: ProjectId,
    pub root: PathBuf,
    pub thread: String,
    /// The parent channel this source reads.
    pub channel: DiscordId,
    /// The intake's generation: its project, thread, bot and credential. Sources that come
    /// or go leave it as it is.
    pub intake: IntakeGeneration,
    /// This source's own connection generation and policy version.
    pub generation: ConnectionGeneration,
    pub policy: PolicyVersion,
}

pub(crate) fn canonical(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// Match one binding with the registered projects, the sidebar's threads and the stored
/// thread row. Only an enabled binding resolves.
///
/// `epochs` is what the ledger issues for the binding's present content; without it the
/// binding does not resolve. `intake_run` says how a run saved in the thread began: a
/// thread that holds any run but a Discord intake's is a work thread or another service's,
/// never this intake, so a new intake needs a thread with no history and a resumed one a
/// history that is all Discord intake. `started` gives the roots recorded for a thread when
/// each began, with how it began; that record decides for its run, and `intake_run` only
/// for runs it does not name. `None`: the record cannot be read.
///
/// # Errors
/// [`BindingRejection`] naming the first missing or mismatched fact.
#[allow(clippy::too_many_arguments)]
pub fn resolve_binding(
    name: &str,
    binding: &DiscordBinding,
    epochs: Option<(IntakeGeneration, DiscordEpochs)>,
    projects: &[ProjectRecord],
    threads: &[ThreadRecord],
    stored_thread: impl FnOnce(&str) -> Option<ThreadRow>,
    intake_run: impl Fn(&str) -> StartKind,
    started: impl Fn(&str) -> Option<StartRecords>,
) -> Result<ResolvedBinding, BindingRejection> {
    if !binding.enabled {
        return Err(BindingRejection::Disabled);
    }
    let (intake, epochs) = epochs.ok_or(BindingRejection::EpochNotRecorded)?;
    let root = canonical(&binding.project_root).ok_or(BindingRejection::RootUnavailable)?;
    let project = projects
        .iter()
        .find(|project| canonical(&project.repo_root).is_some_and(|candidate| candidate == root))
        .ok_or(BindingRejection::ProjectNotRegistered)?;
    intake_eligibility(
        &binding.intake_thread,
        project,
        &root,
        threads,
        stored_thread,
        intake_run,
        started,
    )?;
    Ok(ResolvedBinding {
        name: name.to_owned(),
        project: project.id.clone(),
        root,
        thread: binding.intake_thread.clone(),
        channel: binding.channel_id.clone(),
        intake,
        generation: epochs.generation,
        policy: epochs.policy,
    })
}

/// The thread rules of an intake, for a binding that is being resolved and for one that is being
/// saved: a thread of the project (the sidebar's and the stored row's word agree), a plain
/// dedicated root conversation, and a history that is all Discord intake.
pub(crate) fn intake_eligibility(
    thread: &str,
    project: &ProjectRecord,
    root: &Path,
    threads: &[ThreadRecord],
    stored_thread: impl FnOnce(&str) -> Option<ThreadRow>,
    intake_run: impl Fn(&str) -> StartKind,
    started: impl FnOnce(&str) -> Option<StartRecords>,
) -> Result<(), BindingRejection> {
    let record = threads
        .iter()
        .find(|candidate| candidate.id.to_string() == thread)
        .ok_or(BindingRejection::ThreadNotFound)?;
    // Without a stored row the thread's project would rest on the sidebar alone.
    let row = stored_thread(thread).ok_or(BindingRejection::ThreadNotFound)?;
    if record.project_id != project.id
        || row
            .project_root
            .as_deref()
            .and_then(|stored| canonical(Path::new(stored)))
            .as_deref()
            != Some(root)
    {
        return Err(BindingRejection::ThreadOfAnotherProject);
    }
    let dedicated = record.setup.is_none()
        && record.parent_thread_id.is_none()
        && record.escalation_source_run_id.is_none()
        && record.lineage.is_none()
        && record.lane.is_none()
        && !record.superseded
        && !record.archived
        && matches!(record.chat_role, None | Some(ThreadChatRole::Orchestrator))
        && row.parent_thread_id.is_none()
        && row.lineage_kind.is_none()
        && row.escalation_source_run_id.is_none()
        && !row.superseded
        && !row.archived
        && matches!(row.chat_role.as_deref(), None | Some("Orchestrator"));
    if !dedicated {
        return Err(BindingRejection::ThreadNotDedicated);
    }
    // A thread whose start records cannot be read is not judged an intake.
    let kinds = history_kinds(thread, record, &row, started, intake_run)
        .ok_or(BindingRejection::ThreadNotFound)?;
    if !kinds
        .into_iter()
        .all(|kind| kind == StartKind::DiscordIntake)
    {
        return Err(BindingRejection::ThreadHasWorkHistory);
    }
    Ok(())
}

/// How each run of a thread's history began, each run once: the
/// sidebar's runs and roots, the stored root and the roots the thread's start records name. A
/// recorded start decides for its run; `intake_run` judges only the others. `None` when the
/// start records cannot be read.
fn history_kinds(
    thread: &str,
    record: &ThreadRecord,
    row: &ThreadRow,
    started: impl FnOnce(&str) -> Option<StartRecords>,
    intake_run: impl Fn(&str) -> StartKind,
) -> Option<Vec<StartKind>> {
    let recorded = started(thread)?;
    let mut seen = std::collections::HashSet::new();
    let mut kinds = Vec::new();
    for (run, kind) in &recorded {
        if seen.insert(run.as_str()) {
            kinds.push(*kind);
        }
    }
    let listed = record
        .run_ids
        .iter()
        .map(String::as_str)
        .chain(record.root_run_id.as_deref())
        .chain(row.root_run_id.as_deref());
    for run in listed {
        if seen.insert(run) {
            kinds.push(intake_run(run));
        }
    }
    Some(kinds)
}

/// Why a conversation cannot be the one a project hands work to. What the delivery decides from
/// the live registry (whether the owner has used it in this core, whether it is stopped) is not
/// known here: this is only what the stored records already rule out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeadRejection {
    NotFound,
    OtherProject,
    /// Not a conversation of the owner's: a lane, a branch, a setup or helper thread, an
    /// archived or replaced one, or one that is not an Orchestrator conversation.
    NotConversation,
    /// The project's own intake, or any thread that holds intake runs of any service.
    Intake,
}

impl LeadRejection {
    /// A short sentence for the owner, free of secrets.
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            Self::NotFound => "that conversation was not found",
            Self::OtherProject => "that conversation belongs to another project",
            Self::NotConversation => {
                "that is not an ordinary conversation of yours that can take work (a lane, a branch, an archived conversation or one that does not plan and delegate)"
            }
            Self::Intake => "the intake cannot hand work to itself or to another intake",
        }
    }
}

/// Whether `thread` is a conversation the project at `root` may hand work to, from the stored
/// records only: of this project, an ordinary root Orchestrator conversation that is not
/// archived, not replaced, not a lane, a branch or a setup thread, and not an intake.
///
/// # Errors
/// [`LeadRejection`] naming the first fact that rules it out.
#[allow(clippy::too_many_arguments)]
pub fn lead_eligibility(
    thread: &str,
    intake_thread: &str,
    project: &ProjectRecord,
    root: &Path,
    threads: &[ThreadRecord],
    stored_thread: impl FnOnce(&str) -> Option<ThreadRow>,
    intake_run: impl Fn(&str) -> StartKind,
    started: impl FnOnce(&str) -> Option<StartRecords>,
) -> Result<(), LeadRejection> {
    if thread == intake_thread {
        return Err(LeadRejection::Intake);
    }
    let record = threads
        .iter()
        .find(|candidate| candidate.id.to_string() == thread)
        .ok_or(LeadRejection::NotFound)?;
    let row = stored_thread(thread).ok_or(LeadRejection::NotFound)?;
    if record.project_id != project.id
        || row
            .project_root
            .as_deref()
            .and_then(|stored| canonical(Path::new(stored)))
            .as_deref()
            != Some(root)
    {
        return Err(LeadRejection::OtherProject);
    }
    let conversation = record.setup.is_none()
        && record.parent_thread_id.is_none()
        && record.escalation_source_run_id.is_none()
        && record.lineage.is_none()
        && record.lane.is_none()
        && !record.superseded
        && !record.archived
        && matches!(record.chat_role, None | Some(ThreadChatRole::Orchestrator))
        && row.parent_thread_id.is_none()
        && row.lineage_kind.is_none()
        && row.escalation_source_run_id.is_none()
        && !row.superseded
        && !row.archived
        && matches!(row.chat_role.as_deref(), None | Some("Orchestrator"));
    if !conversation {
        return Err(LeadRejection::NotConversation);
    }
    let kinds =
        history_kinds(thread, record, &row, started, intake_run).ok_or(LeadRejection::NotFound)?;
    if kinds.into_iter().any(|kind| kind != StartKind::Ordinary) {
        return Err(LeadRejection::Intake);
    }
    Ok(())
}

/// Resolve every binding. A binding that does not resolve is simply absent: it never
/// blocks another one, and it is reported with its reason.
///
/// The bindings of one project are the sources of one intake only while they agree on its
/// thread, bot and credential. The configuration can only compare roots as written, so
/// two bindings that reach the same canonical root through different spellings and name
/// different intakes, and any two that name one parent channel, are both refused here rather
/// than one being chosen.
pub fn resolve_all(
    discord: &DiscordConfig,
    ledger: &DiscordEpochLedger,
    projects: &[ProjectRecord],
    threads: &[ThreadRecord],
    stored_thread: impl Fn(&str) -> Option<ThreadRow>,
    intake_run: impl Fn(&str) -> StartKind,
    started: impl Fn(&str) -> Option<StartRecords>,
) -> Vec<(String, Result<ResolvedBinding, BindingRejection>)> {
    let mut resolved: Vec<_> = discord
        .bindings
        .iter()
        .map(|(name, binding)| {
            (
                name.clone(),
                resolve_binding(
                    name,
                    binding,
                    ledger
                        .intake_generation(binding)
                        .zip(ledger.epochs(binding)),
                    projects,
                    threads,
                    &stored_thread,
                    &intake_run,
                    &started,
                ),
            )
        })
        .collect();
    // One project has one intake: its bindings are the sources of that intake only while they
    // agree on its thread, bot and credential (the intake fingerprint names exactly that). Two
    // that reach the same canonical root with a different intake, or one parent channel named
    // twice, are all refused here rather than one being chosen. This is judged on what the
    // configuration says, not on which of them the ledger happens to have recorded.
    let facts: Vec<_> = discord
        .bindings
        .values()
        .map(|binding| {
            binding.enabled.then(|| {
                (
                    canonical(&binding.project_root),
                    binding.intake_fingerprint(),
                    binding.channel_id.clone(),
                )
            })
        })
        .collect();
    for (index, (_, result)) in resolved.iter_mut().enumerate() {
        let Some((root, intake, channel)) = &facts[index] else {
            continue;
        };
        let clash = facts.iter().enumerate().any(|(other, candidate)| {
            other != index
                && candidate
                    .as_ref()
                    .is_some_and(|(other_root, other_intake, other_channel)| {
                        (root.is_some() && other_root == root && other_intake != intake)
                            || other_channel == channel
                    })
        });
        if clash {
            *result = Err(BindingRejection::ProjectAlreadyBound);
        }
    }
    resolved
}

/// The runtime's authority question answered from a fresh resolution each time, so a
/// moved, deleted, disabled or re-assigned binding stops being current at once.
pub struct BindingAuthority<F> {
    resolve: F,
}

impl<F> BindingAuthority<F>
where
    F: Fn() -> Vec<ResolvedBinding> + Send + Sync + 'static,
{
    pub fn new(resolve: F) -> Arc<Self> {
        Arc::new(Self { resolve })
    }
}

impl<F> DiscordIntakeAuthority for BindingAuthority<F>
where
    F: Fn() -> Vec<ResolvedBinding> + Send + Sync + 'static,
{
    fn is_current(&self, claim: IntakeClaim<'_>) -> bool {
        !self.current(claim).is_empty()
    }

    fn current_sources(&self, claim: IntakeClaim<'_>) -> Vec<IntakeSource> {
        self.current(claim)
            .into_iter()
            .map(|binding| IntakeSource {
                channel: binding.channel,
                generation: binding.generation,
                policy: binding.policy,
            })
            .collect()
    }
}

impl<F> BindingAuthority<F>
where
    F: Fn() -> Vec<ResolvedBinding> + Send + Sync + 'static,
{
    /// Every source the host names for the intake `claim` is about, and nothing when the
    /// intake is not current.
    fn current(&self, claim: IntakeClaim<'_>) -> Vec<ResolvedBinding> {
        let Some(root) = canonical(claim.project_root) else {
            return Vec::new();
        };
        (self.resolve)()
            .into_iter()
            .filter(|binding| {
                binding.root == root
                    && binding.intake == claim.generation
                    && binding.thread == claim.thread
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use config::{DiscordCredentialKind, DiscordCredentialRef, DiscordId};
    use storage::threads::{ThreadLineageKind, ThreadSource};
    use workspace_state::ThreadId;

    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        other_root: PathBuf,
        project: ProjectRecord,
        other_project: ProjectRecord,
        binding: DiscordBinding,
    }

    fn id(text: &str) -> DiscordId {
        DiscordId::try_from(text).unwrap()
    }

    fn project(id: &str, root: &Path) -> ProjectRecord {
        ProjectRecord {
            id: ProjectId::new(id),
            name: format!("name-{id}"),
            repo_root: root.to_path_buf(),
            allowed_directories: vec![],
            trust: Default::default(),
            next_thread_sandbox_review: None,
        }
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project").canonicalize_or_create();
        let other_root = dir.path().join("other").canonicalize_or_create();
        Fixture {
            project: project("p1", &root),
            other_project: project("p2", &other_root),
            binding: DiscordBinding {
                enabled: true,
                project_root: root.clone(),
                guild_id: id("100"),
                channel_id: id("200"),
                bot_user_id: id("300"),
                intake_thread: "thread-intake".into(),
                credential: DiscordCredentialRef {
                    kind: DiscordCredentialKind::Keyring,
                    service: "evorch".into(),
                    account: "discord".into(),
                },
                content_disclosure_confirmed: true,
                auto_reply: false,
                discover_public_threads: false,
                thread_auto_reply: false,
                lead_thread: None,
                quarantine_role_id: None,
                users: BTreeMap::new(),
                roles: BTreeMap::new(),
            },
            root,
            other_root,
            _dir: dir,
        }
    }

    trait CanonicalOrCreate {
        fn canonicalize_or_create(self) -> PathBuf;
    }

    impl CanonicalOrCreate for PathBuf {
        fn canonicalize_or_create(self) -> PathBuf {
            std::fs::create_dir_all(&self).unwrap();
            self.canonicalize().unwrap()
        }
    }

    fn record(project: &ProjectRecord) -> ThreadRecord {
        ThreadRecord::new(ThreadId::new("thread-intake"), project.id.clone(), "Intake")
    }

    fn row(root: &Path) -> ThreadRow {
        ThreadRow {
            thread_id: "thread-intake".into(),
            project_id: None,
            project_root: Some(root.to_string_lossy().into_owned()),
            title: None,
            root_run_id: None,
            chat_role: Some("Orchestrator".into()),
            parent_thread_id: None,
            lineage_kind: None,
            fork_point_run_id: None,
            fork_point_context_len: None,
            escalation_source_run_id: None,
            archived: false,
            superseded: false,
            archived_at_ns: None,
            pinned: false,
            archive_revision: None,
            pin_revision: None,
            created_at_ns: 0,
            updated_at_ns: 0,
            source: ThreadSource::Host,
        }
    }

    fn no_starts(_: &str) -> Option<StartRecords> {
        Some(Vec::new())
    }

    /// Thread "thread-intake" holding the runs `ids`, and the stored row naming no root.
    fn with_runs(f: &Fixture, ids: &[&str]) -> (ThreadRecord, ThreadRow) {
        let mut thread = record(&f.project);
        thread.run_ids = ids.iter().map(|id| (*id).to_owned()).collect();
        (thread, row(&f.root))
    }

    // Given: start records that cannot be read
    // When: the thread is judged as an intake and as a hand-off target
    // Then: both are refused: an unreadable record is never read as an empty history
    #[test]
    fn unreadable_start_records_refuse_the_intake_and_the_hand_off() {
        let f = fixture();
        let (thread, stored) = with_runs(&f, &[]);
        assert_eq!(
            intake_eligibility(
                "thread-intake",
                &f.project,
                &f.root,
                std::slice::from_ref(&thread),
                |_| Some(stored.clone()),
                |_| StartKind::DiscordIntake,
                |_| None,
            ),
            Err(BindingRejection::ThreadNotFound)
        );
        assert_eq!(
            lead_eligibility(
                "thread-intake",
                "other-intake",
                &f.project,
                &f.root,
                &[thread],
                |_| Some(stored),
                |_| StartKind::Ordinary,
                |_| None,
            ),
            Err(LeadRejection::NotFound)
        );
    }

    // Given: a thread listing runs and start records naming some of them
    // When: its history is judged
    // Then: a record decides for its run, the predicate is asked only about the runs no record
    //       names (each once), and runs the record names alone count too
    #[test]
    fn a_recorded_start_decides_for_its_run_and_the_predicate_for_the_rest() {
        let f = fixture();
        let (thread, stored) = with_runs(&f, &["run-a", "run-b", "run-a"]);
        let asked = std::cell::RefCell::new(Vec::new());
        let judge = |records: StartRecords, predicate: StartKind| {
            asked.borrow_mut().clear();
            let verdict = intake_eligibility(
                "thread-intake",
                &f.project,
                &f.root,
                std::slice::from_ref(&thread),
                |_| Some(stored.clone()),
                |run| {
                    asked.borrow_mut().push(run.to_owned());
                    predicate
                },
                |_| Some(records.clone()),
            );
            (verdict, asked.borrow().clone())
        };
        let (verdict, asked_runs) = judge(
            vec![("run-a".into(), StartKind::DiscordIntake)],
            StartKind::DiscordIntake,
        );
        assert_eq!(verdict, Ok(()));
        assert_eq!(asked_runs, ["run-b"]);
        let (verdict, asked_runs) = judge(
            vec![("run-a".into(), StartKind::Ordinary)],
            StartKind::DiscordIntake,
        );
        assert_eq!(verdict, Err(BindingRejection::ThreadHasWorkHistory));
        assert_eq!(
            asked_runs,
            ["run-b"],
            "the record wins over a true predicate"
        );
        let (verdict, _) = judge(
            vec![
                ("run-a".into(), StartKind::DiscordIntake),
                ("run-b".into(), StartKind::DiscordIntake),
            ],
            StartKind::Ordinary,
        );
        assert_eq!(verdict, Ok(()), "the record wins over a false predicate");
        let (verdict, asked_runs) = judge(
            vec![("run-c".into(), StartKind::Ordinary)],
            StartKind::DiscordIntake,
        );
        assert_eq!(
            verdict,
            Err(BindingRejection::ThreadHasWorkHistory),
            "a root only the record names is part of the history"
        );
        assert_eq!(asked_runs, ["run-a", "run-b"]);
    }

    // Given: a thread whose predicate says no run is an intake run, but a record says one is
    // When: it is judged as a hand-off target
    // Then: it is an intake, and an ordinary record alone leaves it a conversation
    #[test]
    fn a_recorded_intake_start_makes_the_thread_an_intake_whatever_the_predicate_says() {
        let f = fixture();
        let (thread, stored) = with_runs(&f, &["run-a"]);
        let judge = |records: StartRecords| {
            lead_eligibility(
                "thread-intake",
                "other-intake",
                &f.project,
                &f.root,
                std::slice::from_ref(&thread),
                |_| Some(stored.clone()),
                |_| StartKind::Ordinary,
                |_| Some(records.clone()),
            )
        };
        assert_eq!(
            judge(vec![("run-a".into(), StartKind::DiscordIntake)]),
            Err(LeadRejection::Intake)
        );
        assert_eq!(
            judge(vec![("run-z".into(), StartKind::DiscordIntake)]),
            Err(LeadRejection::Intake)
        );
        assert_eq!(judge(vec![("run-z".into(), StartKind::Ordinary)]), Ok(()));
    }

    // Given: a thread with a GitHub intake's start, named by a record or only by the saved run
    // When: it is judged as a Discord intake
    // Then: it is refused like any other history, also beside Discord starts
    #[test]
    fn discord_eligibility_rejects_thread_with_github_start() {
        let f = fixture();
        let (thread, stored) = with_runs(&f, &["run-a"]);
        let judge = |records: StartRecords, unrecorded: StartKind| {
            intake_eligibility(
                "thread-intake",
                &f.project,
                &f.root,
                std::slice::from_ref(&thread),
                |_| Some(stored.clone()),
                |_| unrecorded,
                |_| Some(records.clone()),
            )
        };
        let discord = StartKind::DiscordIntake;
        let github = StartKind::GithubIntake;
        for (records, unrecorded) in [
            (vec![("run-a".into(), github)], discord),
            (
                vec![("run-a".into(), discord), ("run-z".into(), github)],
                discord,
            ),
            (Vec::new(), github),
        ] {
            assert_eq!(
                judge(records.clone(), unrecorded),
                Err(BindingRejection::ThreadHasWorkHistory),
                "{records:?} {unrecorded:?}"
            );
        }
    }

    // Given: a thread whose run is a GitHub intake by its start record, or by its saved run alone
    // When: it is judged as a hand-off target
    // Then: it is an intake and takes no work
    #[test]
    fn discord_lead_check_rejects_github_intake_by_start_record_and_by_saved_descriptor() {
        let f = fixture();
        let (thread, stored) = with_runs(&f, &["run-a"]);
        let judge = |records: StartRecords, unrecorded: StartKind| {
            lead_eligibility(
                "thread-intake",
                "other-intake",
                &f.project,
                &f.root,
                std::slice::from_ref(&thread),
                |_| Some(stored.clone()),
                |_| unrecorded,
                |_| Some(records.clone()),
            )
        };
        assert_eq!(
            judge(
                vec![("run-a".into(), StartKind::GithubIntake)],
                StartKind::Ordinary
            ),
            Err(LeadRejection::Intake)
        );
        assert_eq!(
            judge(Vec::new(), StartKind::GithubIntake),
            Err(LeadRejection::Intake)
        );
    }

    fn ledger_for(binding: &DiscordBinding) -> DiscordEpochLedger {
        let mut config = DiscordConfig::default();
        config.bindings.insert("main".into(), binding.clone());
        let mut ledger = DiscordEpochLedger::default();
        ledger.observe(&config);
        ledger
    }

    fn issued_for(
        ledger: &DiscordEpochLedger,
        binding: &DiscordBinding,
    ) -> Option<(IntakeGeneration, DiscordEpochs)> {
        ledger
            .intake_generation(binding)
            .zip(ledger.epochs(binding))
    }

    fn resolve_with(
        f: &Fixture,
        projects: &[ProjectRecord],
        threads: &[ThreadRecord],
        stored: Option<ThreadRow>,
        intake_run: impl Fn(&str) -> StartKind,
    ) -> Result<ResolvedBinding, BindingRejection> {
        resolve_binding(
            "main",
            &f.binding,
            issued_for(&ledger_for(&f.binding), &f.binding),
            projects,
            threads,
            |_| stored,
            intake_run,
            no_starts,
        )
    }

    fn resolve(
        f: &Fixture,
        projects: &[ProjectRecord],
        threads: &[ThreadRecord],
        stored: Option<ThreadRow>,
    ) -> Result<ResolvedBinding, BindingRejection> {
        resolve_with(f, projects, threads, stored, |_| StartKind::Ordinary)
    }

    #[test]
    fn a_registered_project_and_a_dedicated_thread_resolve() {
        let f = fixture();
        let resolved = resolve(
            &f,
            &[f.other_project.clone(), f.project.clone()],
            &[record(&f.project)],
            Some(row(&f.root)),
        )
        .unwrap();
        assert_eq!(resolved.project, f.project.id);
        assert_eq!(resolved.root, f.root);
        let issued = ledger_for(&f.binding).epochs(&f.binding).unwrap();
        assert_eq!(resolved.generation, issued.generation);
        assert_eq!(resolved.policy, issued.policy);
        assert_eq!(
            Some(resolved.intake),
            ledger_for(&f.binding).intake_generation(&f.binding)
        );
        assert_eq!(resolved.channel, f.binding.channel_id);
    }

    #[test]
    fn the_root_is_matched_canonically_not_by_name_or_spelling() {
        let mut f = fixture();
        let link = f.root.parent().unwrap().join("alias");
        std::os::unix::fs::symlink(&f.root, &link).unwrap();
        f.binding.project_root = link;
        assert!(
            resolve(
                &f,
                std::slice::from_ref(&f.project),
                &[record(&f.project)],
                Some(row(&f.root))
            )
            .is_ok()
        );
        // The same name under another root is not the project.
        let mut renamed = f.other_project.clone();
        renamed.name = f.project.name.clone();
        assert_eq!(
            resolve(&f, &[renamed], &[record(&f.project)], Some(row(&f.root))),
            Err(BindingRejection::ProjectNotRegistered)
        );
        f.binding.project_root = f.root.join("missing");
        assert_eq!(
            resolve(
                &f,
                std::slice::from_ref(&f.project),
                &[record(&f.project)],
                Some(row(&f.root))
            ),
            Err(BindingRejection::RootUnavailable)
        );
    }

    #[test]
    fn a_thread_must_exist_in_both_records_and_belong_to_the_project() {
        let f = fixture();
        let projects = [f.project.clone(), f.other_project.clone()];
        assert_eq!(
            resolve(&f, &projects, &[], Some(row(&f.root))),
            Err(BindingRejection::ThreadNotFound)
        );
        // No stored row: the caller's word is not a substitute.
        assert_eq!(
            resolve(&f, &projects, &[record(&f.project)], None),
            Err(BindingRejection::ThreadNotFound)
        );
        assert_eq!(
            resolve(
                &f,
                &projects,
                &[record(&f.other_project)],
                Some(row(&f.root))
            ),
            Err(BindingRejection::ThreadOfAnotherProject)
        );
        assert_eq!(
            resolve(
                &f,
                &projects,
                &[record(&f.project)],
                Some(row(&f.other_root))
            ),
            Err(BindingRejection::ThreadOfAnotherProject)
        );
        let mut unknown_root = row(&f.root);
        unknown_root.project_root = None;
        assert_eq!(
            resolve(&f, &projects, &[record(&f.project)], Some(unknown_root)),
            Err(BindingRejection::ThreadOfAnotherProject)
        );
    }

    #[test]
    fn only_an_ordinary_orchestrator_conversation_of_the_project_can_take_a_hand_off() {
        let f = fixture();
        let judge = |edit_record: fn(&mut ThreadRecord),
                     edit_row: fn(&mut ThreadRow),
                     owner: &ProjectRecord,
                     intake_run: fn(&str) -> StartKind| {
            let mut thread =
                ThreadRecord::new(ThreadId::new("thread-lead"), owner.id.clone(), "Lead");
            thread.run_ids = vec!["run-1".into()];
            let mut stored = row(&f.root);
            stored.thread_id = "thread-lead".into();
            edit_record(&mut thread);
            edit_row(&mut stored);
            lead_eligibility(
                "thread-lead",
                "thread-intake",
                &f.project,
                &f.root,
                &[thread],
                |_| Some(stored),
                intake_run,
                no_starts,
            )
        };
        let ok = |a: fn(&mut ThreadRecord), b: fn(&mut ThreadRow)| {
            judge(a, b, &f.project, |_| StartKind::Ordinary)
        };
        assert_eq!(ok(|_| {}, |_| {}), Ok(()));
        assert_eq!(
            ok(|t| t.chat_role = Some(ThreadChatRole::Worker), |_| {}),
            Err(LeadRejection::NotConversation)
        );
        assert_eq!(
            ok(|_| {}, |r| r.chat_role = Some("Worker".into())),
            Err(LeadRejection::NotConversation)
        );
        assert_eq!(
            ok(|_| {}, |r| r.lineage_kind = Some(ThreadLineageKind::Lane)),
            Err(LeadRejection::NotConversation)
        );
        assert_eq!(
            ok(|_| {}, |r| r.lineage_kind = Some(ThreadLineageKind::Fork)),
            Err(LeadRejection::NotConversation)
        );
        assert_eq!(
            ok(|_| {}, |r| r.archived = true),
            Err(LeadRejection::NotConversation)
        );
        assert_eq!(
            ok(|t| t.superseded = true, |_| {}),
            Err(LeadRejection::NotConversation)
        );
        assert_eq!(
            judge(|_| {}, |_| {}, &f.other_project, |_| StartKind::Ordinary),
            Err(LeadRejection::OtherProject)
        );
        assert_eq!(
            judge(|_| {}, |_| {}, &f.project, |_| StartKind::DiscordIntake),
            Err(LeadRejection::Intake),
            "a thread that holds intake runs is an intake"
        );
        assert_eq!(
            lead_eligibility(
                "thread-intake",
                "thread-intake",
                &f.project,
                &f.root,
                &[record(&f.project)],
                |_| Some(row(&f.root)),
                |_| StartKind::Ordinary,
                no_starts,
            ),
            Err(LeadRejection::Intake),
            "the intake cannot be its own hand-off"
        );
        assert_eq!(
            lead_eligibility(
                "thread-gone",
                "thread-intake",
                &f.project,
                &f.root,
                &[],
                |_| None,
                |_| StartKind::Ordinary,
                no_starts,
            ),
            Err(LeadRejection::NotFound)
        );
    }

    #[test]
    fn only_a_plain_dedicated_root_conversation_can_be_the_intake() {
        let f = fixture();
        let projects = [f.project.clone()];
        let rejects = |edit_record: fn(&mut ThreadRecord), edit_row: fn(&mut ThreadRow)| {
            let mut thread = record(&f.project);
            let mut stored = row(&f.root);
            edit_record(&mut thread);
            edit_row(&mut stored);
            resolve(&f, &projects, &[thread], Some(stored))
                == Err(BindingRejection::ThreadNotDedicated)
        };
        assert!(rejects(
            |t| t.parent_thread_id = Some(ThreadId::new("parent")),
            |_| {}
        ));
        assert!(rejects(
            |t| t.escalation_source_run_id = Some("run-1".into()),
            |_| {}
        ));
        assert!(rejects(|t| t.superseded = true, |_| {}));
        assert!(rejects(
            |t| t.chat_role = Some(ThreadChatRole::Worker),
            |_| {}
        ));
        assert!(rejects(
            |_| {},
            |r| r.parent_thread_id = Some("parent".into())
        ));
        assert!(rejects(
            |_| {},
            |r| r.lineage_kind = Some(ThreadLineageKind::Fork)
        ));
        assert!(rejects(
            |_| {},
            |r| r.lineage_kind = Some(ThreadLineageKind::Lane)
        ));
        assert!(rejects(|_| {}, |r| r.archived = true));
        assert!(rejects(|_| {}, |r| r.chat_role = Some("Worker".into())));
        assert!(!rejects(|_| {}, |_| {}));
    }

    #[test]
    fn a_thread_with_work_history_is_never_an_intake_but_an_intake_history_resumes() {
        let f = fixture();
        let projects = [f.project.clone()];
        let with_runs = |record_runs: &[&str], root: Option<&str>, stored_root: Option<&str>| {
            let mut thread = record(&f.project);
            thread.run_ids = record_runs.iter().map(|run| (*run).to_owned()).collect();
            thread.root_run_id = root.map(str::to_owned);
            let mut stored = row(&f.root);
            stored.root_run_id = stored_root.map(str::to_owned);
            (thread, stored)
        };
        let only_intake = |run: &str| match run {
            "run-intake" => StartKind::DiscordIntake,
            _ => StartKind::Ordinary,
        };

        // A new intake: a stored thread that has no history at all.
        let (empty, stored) = with_runs(&[], None, None);
        assert!(
            resolve_with(&f, &projects, &[empty], Some(stored), only_intake).is_ok(),
            "an empty thread"
        );
        // A resume: every saved run is an intake run.
        let (resumed, stored) = with_runs(&["run-intake"], Some("run-intake"), Some("run-intake"));
        assert!(resolve_with(&f, &projects, &[resumed], Some(stored), only_intake).is_ok());
        // Any ordinary run, wherever it is recorded, makes it a work thread.
        for (record_runs, root, stored_root) in [
            (vec!["run-work"], None, None),
            (vec!["run-intake", "run-work"], Some("run-intake"), None),
            (vec![], Some("run-work"), None),
            (vec![], None, Some("run-work")),
        ] {
            let (thread, stored) = with_runs(&record_runs, root, stored_root);
            assert_eq!(
                resolve_with(&f, &projects, &[thread], Some(stored), only_intake),
                Err(BindingRejection::ThreadHasWorkHistory),
                "{record_runs:?} {root:?} {stored_root:?}"
            );
        }
    }

    #[test]
    fn a_binding_the_ledger_has_not_seen_does_not_resolve() {
        let f = fixture();
        let resolved = resolve_binding(
            "main",
            &f.binding,
            None,
            std::slice::from_ref(&f.project),
            &[record(&f.project)],
            |_| Some(row(&f.root)),
            |_| StartKind::Ordinary,
            no_starts,
        );
        assert_eq!(resolved, Err(BindingRejection::EpochNotRecorded));
    }

    #[test]
    fn a_disabled_binding_resolves_to_nothing_and_never_blocks_another() {
        let f = fixture();
        let mut config = DiscordConfig::default();
        let mut disabled = f.binding.clone();
        disabled.enabled = false;
        disabled.channel_id = id("201");
        disabled.intake_thread = "thread-disabled".into();
        disabled.project_root = f.other_root.clone();
        config.bindings.insert("a_disabled".into(), disabled);
        config.bindings.insert("b_main".into(), f.binding.clone());
        let mut ledger = DiscordEpochLedger::default();
        ledger.observe(&config);
        let resolved = resolve_all(
            &config,
            &ledger,
            &[f.project.clone(), f.other_project.clone()],
            &[record(&f.project)],
            |_| Some(row(&f.root)),
            |_| StartKind::Ordinary,
            no_starts,
        );
        assert_eq!(resolved[0].1, Err(BindingRejection::Disabled));
        assert!(resolved[1].1.is_ok());
    }

    #[test]
    fn two_bindings_reaching_one_canonical_root_are_both_refused() {
        let f = fixture();
        let link = f.root.parent().unwrap().join("alias");
        std::os::unix::fs::symlink(&f.root, &link).unwrap();
        let mut second = f.binding.clone();
        second.project_root = link;
        second.channel_id = id("201");
        second.intake_thread = "thread-second".into();
        let mut config = DiscordConfig::default();
        config.bindings.insert("a_main".into(), f.binding.clone());
        config.bindings.insert("b_alias".into(), second.clone());
        config
            .validate()
            .expect("the spellings differ, so config accepts them");
        let mut ledger = DiscordEpochLedger::default();
        ledger.observe(&config);
        let mut other_thread = record(&f.project);
        other_thread.id = ThreadId::new("thread-second");
        let resolved = resolve_all(
            &config,
            &ledger,
            std::slice::from_ref(&f.project),
            &[record(&f.project), other_thread],
            |thread| {
                let mut stored = row(&f.root);
                stored.thread_id = thread.to_owned();
                Some(stored)
            },
            |_| StartKind::Ordinary,
            no_starts,
        );
        assert!(
            resolved
                .iter()
                .all(|(_, result)| *result == Err(BindingRejection::ProjectAlreadyBound)),
            "{resolved:?}"
        );
    }

    #[test]
    fn bindings_that_share_an_intake_are_its_sources_and_one_channel_is_never_two() {
        let f = fixture();
        let resolve_config = |config: &DiscordConfig| {
            let mut ledger = DiscordEpochLedger::default();
            ledger.observe(config);
            resolve_all(
                config,
                &ledger,
                std::slice::from_ref(&f.project),
                &[record(&f.project)],
                |_| Some(row(&f.root)),
                |_| StartKind::Ordinary,
                no_starts,
            )
        };
        let mut second = f.binding.clone();
        second.channel_id = id("201");
        second.guild_id = id("101");
        let mut config = DiscordConfig::default();
        config.bindings.insert("a_main".into(), f.binding.clone());
        config.bindings.insert("b_second".into(), second.clone());
        let resolved: Vec<ResolvedBinding> = resolve_config(&config)
            .into_iter()
            .map(|(_, result)| result.expect("both are sources of one intake"))
            .collect();
        assert_eq!(resolved[0].intake, resolved[1].intake);
        assert_ne!(resolved[0].generation, resolved[1].generation);
        assert_ne!(resolved[0].channel, resolved[1].channel);
        let authority = BindingAuthority::new({
            let resolved = resolved.clone();
            move || resolved.clone()
        });
        let claim = IntakeClaim {
            project_root: &f.root,
            thread: "thread-intake",
            generation: resolved[0].intake,
        };
        let sources = authority.current_sources(claim);
        assert_eq!(
            sources
                .iter()
                .map(|source| source.channel.to_string())
                .collect::<Vec<_>>(),
            ["200", "201"]
        );

        // Another bot makes another intake of the same project: neither is chosen.
        let mut other_bot = second.clone();
        other_bot.bot_user_id = id("301");
        config.bindings.insert("b_second".into(), other_bot);
        assert!(
            resolve_config(&config)
                .iter()
                .all(|(_, result)| *result == Err(BindingRejection::ProjectAlreadyBound))
        );

        // One parent channel is never two sources.
        let mut same_channel = f.binding.clone();
        same_channel.guild_id = id("100");
        config.bindings.insert("b_second".into(), same_channel);
        assert!(
            resolve_config(&config)
                .iter()
                .all(|(_, result)| *result == Err(BindingRejection::ProjectAlreadyBound))
        );
    }

    #[test]
    fn authority_follows_the_current_resolution_not_a_remembered_one() {
        let f = fixture();
        let resolved = resolve(
            &f,
            std::slice::from_ref(&f.project),
            &[record(&f.project)],
            Some(row(&f.root)),
        )
        .unwrap();
        let current = Arc::new(std::sync::Mutex::new(vec![resolved.clone()]));
        let authority = {
            let current = Arc::clone(&current);
            BindingAuthority::new(move || current.lock().unwrap().clone())
        };
        let claim = |thread, generation| IntakeClaim {
            project_root: &f.root,
            thread,
            generation,
        };
        assert!(authority.is_current(claim("thread-intake", resolved.intake)));
        // The destination thread is mandatory and must be the binding's own.
        assert!(!authority.is_current(claim("thread-other", resolved.intake)));
        assert!(!authority.is_current(claim("", resolved.intake)));
        // Another intake generation is another intake.
        let other = IntakeGeneration::new(2, 1);
        assert!(!authority.is_current(claim("thread-intake", other)));
        assert!(!authority.is_current(IntakeClaim {
            project_root: &f.other_root,
            thread: "thread-intake",
            generation: resolved.intake,
        }));
        current.lock().unwrap().clear();
        assert!(!authority.is_current(claim("thread-intake", resolved.intake)));
    }

    #[test]
    fn a_generation_issued_before_the_destination_moved_and_came_back_is_not_current() {
        let f = fixture();
        let projects = [f.project.clone()];
        let mut ledger = ledger_for(&f.binding);
        let before = ledger.intake_generation(&f.binding).unwrap();
        let mut elsewhere = f.binding.clone();
        elsewhere.intake_thread = "thread-other".into();
        let mut config = DiscordConfig::default();
        config.bindings.insert("main".into(), elsewhere);
        ledger.observe(&config);
        config.bindings.insert("main".into(), f.binding.clone());
        ledger.observe(&config);
        let after = resolve_binding(
            "main",
            &f.binding,
            issued_for(&ledger, &f.binding),
            &projects,
            &[record(&f.project)],
            |_| Some(row(&f.root)),
            |_| StartKind::Ordinary,
            no_starts,
        )
        .unwrap();
        assert_ne!(after.intake, before);
        let authority = BindingAuthority::new({
            let after = after.clone();
            move || vec![after.clone()]
        });
        assert!(!authority.is_current(IntakeClaim {
            project_root: &f.root,
            thread: "thread-intake",
            generation: before,
        }));
        assert!(authority.is_current(IntakeClaim {
            project_root: &f.root,
            thread: "thread-intake",
            generation: after.intake,
        }));
    }
}
