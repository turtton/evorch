use super::{Action, FeatureAction, FeatureId, FeatureReply, FeatureRequest, Shared, send_feature};
use crate::core_client::{
    enqueue,
    features::workspace::{Intent, Outgoing, WorkspaceFeature},
};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use workbench_client::{WorkbenchClient, fake::FakeServer};
use workbench_protocol::{
    commands::{Command, CommandReply, CommandResult, ModelChoice, ModelPreference, ThreadTarget},
    envelope::{ReplyPayload, ReplyResult, RequestBody},
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    events::UiEvent,
    ids::{ProjectId, ThreadId},
    namespaces::workspace::{
        Applied, FamilyIdentity, FamilyView, RenameThread, SetFamilyArchived, SetFamilyPinned,
        SetThreadModelChoice, ThreadDetail, WorkspaceCommand, WorkspaceEvent, WorkspaceQuery,
        WorkspaceReply, WorkspaceResult,
    },
    queries::{Query, QueryReply},
    views::Page,
    wire::Revision,
};

struct Session {
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
    client: WorkbenchClient,
    core: FakeServer,
    tx: mpsc::Sender<Action>,
    rx: mpsc::Receiver<Action>,
}

impl Session {
    async fn new() -> Self {
        let (client, core) = super::tests::connect().await;
        let (tx, rx) = mpsc::channel(16);
        Self {
            shared: Arc::new(Mutex::new(Shared::default())),
            ctx: egui::Context::default(),
            client,
            core,
            tx,
            rx,
        }
    }

    fn workspace<T>(&self, f: impl FnOnce(&mut WorkspaceFeature) -> T) -> T {
        f(self
            .shared
            .lock()
            .unwrap()
            .features
            .workspace_mut()
            .unwrap())
    }

    fn change(&self) {
        changed(&self.shared);
    }

    fn queue_outbox(&self) {
        let mut shared = self.shared.lock().unwrap();
        for outgoing in shared.features.workspace_mut().unwrap().take_outbox() {
            let (tag, request) = match outgoing {
                Outgoing::Query(tag, query) => (tag, FeatureRequest::Query(query)),
                Outgoing::Command(tag, command) => (tag, FeatureRequest::Command(command)),
            };
            enqueue(
                &self.tx,
                &mut shared,
                Action::Feature(FeatureAction {
                    feature: FeatureId::Workspace,
                    tag,
                    request,
                }),
            );
        }
    }

    async fn send_next(
        &mut self,
        expected: RequestBody,
        reply: ReplyResult,
        change_in_flight: bool,
    ) {
        let Action::Feature(action) = self.rx.try_recv().expect("a request is already queued")
        else {
            panic!("a feature request is queued");
        };
        let mut uncertain = Vec::new();
        tokio::join!(
            send_feature(
                &self.client,
                &self.shared,
                &self.ctx,
                &mut uncertain,
                action
            ),
            async {
                let request = self
                    .core
                    .recv_request()
                    .await
                    .expect("the core got a request");
                assert_eq!(request.body, expected);
                if change_in_flight {
                    changed(&self.shared);
                }
                self.core.reply(&request.request_id, reply);
            },
        );
    }

    async fn detail(&mut self, id: &str, reply: ReplyResult, change_in_flight: bool) {
        self.send_next(
            RequestBody::Query(Query::Workspace(WorkspaceQuery::GetThreadDetail(
                ThreadTarget { thread: thread(id) },
            ))),
            reply,
            change_in_flight,
        )
        .await;
    }

    fn list_family(&self) {
        self.change();
        let tag = self.workspace(|workspace| {
            workspace.refresh_if_stale();
            workspace
                .take_outbox()
                .into_iter()
                .find_map(|outgoing| match outgoing {
                    Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListFamilies(_))) => {
                        Some(tag)
                    }
                    _ => None,
                })
                .expect("the changed workspace asks for its families")
        });
        self.shared.lock().unwrap().features.reply(
            FeatureId::Workspace,
            tag,
            FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Families(Page {
                items: vec![FamilyView {
                    key: thread("root"),
                    membership_epoch: 3,
                    members: 2,
                    archived: false,
                    archived_at: None,
                    archive_revision: Revision(8),
                    pinned: false,
                    pin_revision: Revision(9),
                }],
                next_cursor: None,
                snapshot_revision: Revision(1),
            })))),
        );
    }
}

fn changed(shared: &Mutex<Shared>) {
    shared
        .lock()
        .unwrap()
        .features
        .event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
            revision: Revision(1),
        }));
}

fn thread(id: &str) -> ThreadId {
    ThreadId::new(id).unwrap()
}

fn detail(id: &str, revision: u64) -> ReplyResult {
    ReplyResult::Success(ReplyPayload::Query(QueryReply::Workspace(
        WorkspaceReply::ThreadDetail(Box::new(ThreadDetail {
            thread: thread(id),
            project: ProjectId::new("p").unwrap(),
            title: id.into(),
            family: Some(thread("root")),
            parent_thread: None,
            lineage: None,
            root_run: None,
            active_root: None,
            model_choice: ModelChoice::RoleDefault,
            chat_role: None,
            extra_read_dirs: Vec::new(),
            archived: false,
            pinned: false,
            revision: Revision(revision),
            sandbox_review: None,
        })),
    )))
}

#[tokio::test]
async fn queued_details_keep_arriving_when_every_dispatch_is_preceded_by_a_change() {
    let mut session = Session::new().await;
    let threads = ["a", "b", "c"];
    session.workspace(|workspace| {
        for id in threads {
            workspace.want_detail(id);
        }
    });
    session.queue_outbox();

    for id in threads {
        session.change();
        session.detail(id, detail(id, 17), false).await;
        session.workspace(|workspace| {
            assert_eq!(
                workspace.model().details.get(id).map(|d| d.revision),
                Some(Revision(17))
            );
            workspace.want_detail(id);
            assert!(
                workspace.take_outbox().is_empty(),
                "a current detail is not requested again"
            );
        });
    }
    session.workspace(|workspace| {
        assert_eq!(workspace.model().details.len(), threads.len());
    });
}

#[tokio::test]
async fn a_change_before_dispatch_has_the_same_result_before_or_after_queueing_an_intent() {
    let choice = ModelChoice::Explicit(ModelPreference {
        profile: "work".into(),
        model: None,
        reasoning_effort: None,
        daybreak: Default::default(),
        speed: Default::default(),
    });
    let family = FamilyIdentity {
        key: thread("root"),
        membership_epoch: 3,
    };
    let archive = |archived| {
        (
            Intent::Archive(archived),
            WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
                thread: thread("a"),
                archived,
                expected_family: family.clone(),
                expected_revision: Revision(8),
            }),
        )
    };
    for (intent, command) in [
        (
            Intent::Rename("new".into()),
            WorkspaceCommand::RenameThread(RenameThread {
                thread: thread("a"),
                title: "new".into(),
                expected_revision: Revision(17),
            }),
        ),
        (
            Intent::ModelChoice(choice.clone()),
            WorkspaceCommand::SetThreadModelChoice(SetThreadModelChoice {
                thread: thread("a"),
                choice,
                expected_revision: Revision(17),
            }),
        ),
        (
            Intent::Pin(true),
            WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
                thread: thread("a"),
                pinned: true,
                expected_family: family.clone(),
                expected_revision: Revision(9),
            }),
        ),
        archive(true),
        archive(false),
    ] {
        let mut previous = None;
        for change_before_queueing in [true, false] {
            let mut session = Session::new().await;
            session.list_family();
            if change_before_queueing {
                session.change();
            }
            session.workspace(|workspace| workspace.ask("a", intent.clone()));
            session.queue_outbox();
            if !change_before_queueing {
                session.change();
            }
            session.detail("a", detail("a", 17), false).await;
            let model = session.workspace(|workspace| {
                assert_eq!(
                    workspace.model().details.get("a").map(|d| d.revision),
                    Some(Revision(17))
                );
                workspace.want_detail("a");
                workspace.model().clone()
            });
            if let Some(previous) = previous.replace(model.clone()) {
                assert_eq!(model, previous);
            }
            session.queue_outbox();
            session
                .send_next(
                    RequestBody::Command(Command::Workspace(command.clone())),
                    ReplyResult::Success(ReplyPayload::Command(CommandReply::with_result(
                        CommandResult::Workspace(WorkspaceResult::Applied(Applied {
                            revision: Revision(18),
                            changed: true,
                            project: None,
                        })),
                    ))),
                    false,
                )
                .await;
            assert!(matches!(
                session.rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
    }
}

#[tokio::test]
async fn a_change_after_send_or_a_reset_after_queueing_still_invalidates_a_detail() {
    for reset in [false, true] {
        let mut session = Session::new().await;
        session.workspace(|workspace| workspace.ask("a", Intent::Rename("new".into())));
        session.queue_outbox();
        if reset {
            session
                .shared
                .lock()
                .unwrap()
                .features
                .begin_session(&[], Vec::new());
        }
        session.detail("a", detail("a", 17), !reset).await;
        session.workspace(|workspace| assert!(workspace.model().details.is_empty()));
        session.queue_outbox();
        session.detail("a", detail("a", 18), false).await;
        session.workspace(|workspace| {
            let outgoing = workspace.take_outbox();
            assert!(matches!(
                outgoing.as_slice(),
                [Outgoing::Command(_, Command::Workspace(WorkspaceCommand::RenameThread(rename)))]
                if rename.title == "new" && rename.expected_revision == Revision(18)
            ));
        });
    }
}

#[tokio::test]
async fn not_found_suppresses_a_read_only_if_the_dispatched_query_is_current() {
    for change_in_flight in [false, true] {
        let mut session = Session::new().await;
        session.workspace(|workspace| workspace.want_detail("a"));
        session.queue_outbox();
        session.change();
        session
            .detail(
                "a",
                ReplyResult::Error(WorkbenchError::new(
                    ErrorCode::NotFound,
                    "unknown thread",
                    RetryAdvice::Never,
                )),
                change_in_flight,
            )
            .await;
        session.workspace(|workspace| {
            workspace.want_detail("a");
            let outgoing = workspace.take_outbox();
            if change_in_flight {
                assert!(matches!(outgoing.as_slice(), [Outgoing::Query(_, Query::Workspace(WorkspaceQuery::GetThreadDetail(target)))] if target.thread == thread("a")));
            } else {
                assert!(outgoing.is_empty(), "a current NotFound suppresses the retry");
            }
        });
    }
}
