//! A project's role configuration is bookkeeping for the runs it starts from now on: selecting
//! or clearing it through the production settings command sends no provider request and never
//! moves what a conversation that is still alive has sent. Four boundaries, each read from the
//! requests the two mock endpoints recorded (the wire prefix) and from the input-derived cache
//! result the mock reports (the cache), never from a model name on screen:
//!
//! 1. a conversation that is idle when the selection changes continues on its own models, and
//!    only the runs started afterwards use the selected configuration;
//! 2. a child that a conversation of the old configuration starts afterwards uses the selected
//!    configuration, while its parent keeps extending what it sent;
//! 3. a conversation restored from its snapshot in the same process is composed from the
//!    selection that is saved now, and its route pins go back to the model it really uses; it
//!    crosses a model switch once when the pinned route is gone from the new chain;
//! 4. an explicit Reload Models still reaches the conversation that started before the
//!    selection and takes it to the saved selection from its next request.
//!
//! `fixture` is the endpoint of the top-level configuration (the first one) and `other` the
//! one the profile `alt` routes to; `kept` routes to `other` first and keeps `fixture` second,
//! so a route pinned to `fixture` is in the new chain but not at its head. The core is booted
//! through the production composition (only the sandbox is the test one): the startup project
//! `p` uses the switchable model production gives it, the projects `q` and `r` the models the
//! selection composes.
use super::*;

use std::path::PathBuf;
use workbench_protocol::errors::{ErrorCode, RetryAdvice};
use workbench_protocol::namespaces::settings::{SetProjectRoleProfile, SettingsRevision};

const SECOND_MODEL: &str = "mock-model-b";
/// How often one send may meet the sidebar lock held by another service before it is a failure.
const MAX_SIDEBAR_RETRIES: u32 = 16;

fn token(name: &str) -> String {
    format!("conversation-token-{name}")
}

#[derive(Clone, Copy)]
enum Side {
    First,
    Second,
}

struct World {
    core: BootstrappedHost,
    h: cache::Harness,
    first: cache::Provider,
    second: cache::Provider,
    completions: event_bus::EventReceiver,
    root: PathBuf,
    counter: std::cell::Cell<u32>,
    _project: cache::Project,
}

impl World {
    async fn open() -> Self {
        unsafe { std::env::set_var(KEY_VARIABLE, "fixture-key") };
        let project = cache::Project::new();
        let first = cache::Provider::new().await;
        // The second endpoint serves another model, so a run that moves there changes its model
        // as well as its endpoint.
        let second = cache::Provider::Api(
            mock_openai::StreamingMockOpenAi::spawn_with_prompt_cache_models(
                vec![],
                vec![SECOND_MODEL.to_owned()],
            ),
        );
        let root = project.root().canonicalize().unwrap();
        let user = root.join("user");
        std::fs::create_dir_all(&user).unwrap();
        let mut roots = vec![("p", root.clone())];
        for name in ["q", "r"] {
            let dir = root.join(format!("project-{name}"));
            std::fs::create_dir_all(&dir).unwrap();
            roots.push((name, dir.canonicalize().unwrap()));
        }
        let provider = |name: &str, endpoint: &cache::Provider, model: &str| {
            format!(
                "[providers.{name}]\ntype = 'openai-compatible'\nbase_url = '{}'\n\
                 api_key_env = '{KEY_VARIABLE}'\nmodels = ['{model}']\n\
                 default_model = '{model}'\n",
                endpoint.profile().base_url,
                model = model,
            )
        };
        let routes = |chain: &str| format!("worker = [{chain}]\norchestrator = [{chain}]\n");
        let text = format!(
            "version = {}\ninclude = ['included.toml']\n{}{}\n[routing.routes]\n{}\n\
             [role_profiles.alt.routing.routes]\n{}\n\
             [role_profiles.kept.routing.routes]\n{}",
            config::CURRENT_VERSION,
            provider("fixture", &first, cache::MODEL),
            provider("other", &second, SECOND_MODEL),
            routes("{ profile = 'fixture' }"),
            routes("{ profile = 'other' }"),
            routes("{ profile = 'other' }, { profile = 'fixture' }"),
        );
        std::fs::write(user.join("config.toml"), text).unwrap();
        std::fs::write(
            user.join("included.toml"),
            format!(
                "[role_profiles.team.routing.routes]\n{}",
                routes("{ profile = 'other' }")
            ),
        )
        .unwrap();
        let store = SidebarStore::new(user.join("sidebar.json"));
        let mut document = SidebarDocument::default();
        for (name, dir) in &roots {
            document
                .sidebar
                .add_project(StateProject::new(*name), *name, dir)
                .unwrap();
            for index in 1..=8 {
                document.sidebar.threads.push(ThreadRecord::new(
                    StateThread::new(format!("{name}{index}")),
                    StateProject::new(*name),
                    "thread",
                ));
            }
        }
        document.sidebar.refresh_derived();
        {
            let lock = store.lock().unwrap();
            store.write(&lock, &document).unwrap();
        }
        let core = BootstrappedHost::open_with_test_sandbox(
            BootstrapOptions {
                config_dir: user,
                project_root: root.clone(),
                ownership_root: project.sockets().to_path_buf(),
            },
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        )
        .await
        .unwrap();
        let h = cache::Harness {
            runtime: core.runtime.clone(),
            receiver: core.runtime.event_bus().subscribe(),
        };
        let completions = core.runtime.event_bus().subscribe();
        Self {
            core,
            h,
            first,
            second,
            completions,
            root,
            counter: std::cell::Cell::new(0),
            _project: project,
        }
    }

    fn endpoint(&self, side: Side) -> &cache::Provider {
        match side {
            Side::First => &self.first,
            Side::Second => &self.second,
        }
    }

    /// What `side` recorded for the conversation that was started with `name`.
    fn of(&self, side: Side, name: &str) -> Vec<serde_json::Value> {
        let token = token(name);
        self.endpoint(side)
            .requests()
            .into_iter()
            .filter(|request| request.to_string().contains(&token))
            .collect()
    }

    fn next(&self) -> u32 {
        self.counter.set(self.counter.get() + 1);
        self.counter.get()
    }

    /// Sends a message to the thread (a new conversation, or the restore of a stopped one) and
    /// waits until it is idle again. `side` answers the request.
    async fn say(
        &mut self,
        project: &str,
        thread: &str,
        role: ComposerRole,
        text: &str,
        side: Side,
        fresh: bool,
    ) -> runtime::RunId {
        self.endpoint(side).enqueue(vec![cache::answer()]);
        let send = SendChat {
            project: ProjectId::new(project).unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            submission_id: SubmissionId::new(format!(
                "00000000-0000-4000-8000-{:012}",
                self.next()
            ))
            .unwrap(),
            composer_role: role,
            text: text.into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        };
        let command = Command::Conversation(
            workbench_protocol::namespaces::ConversationCommand::SendChat(send.clone()),
        );
        // The core's own auto-archive worker locks the shared sidebar from time to time.
        // `handle_command` waits for it within a bounded budget, but `reserve_new_chat_thread` does
        // not and a longer hold outlasts the budget: both answer `Busy` with `SameRequest`, which
        // asks the caller to send the same request again.
        let mut reserved = !fresh;
        let mut retries = 0;
        let reply = loop {
            let outcome = {
                let mut host = self.core.host.lock().unwrap();
                let reservation = if reserved {
                    Ok(())
                } else {
                    host.reserve_new_chat_thread(&send)
                };
                reserved = reservation.is_ok();
                reservation.and_then(|()| host.handle_command(command.clone(), local_desktop()))
            };
            match outcome {
                Ok(reply) => break reply,
                Err(error)
                    if error.code == ErrorCode::Busy
                        && error.retry == RetryAdvice::SameRequest
                        && error.message == "the shared sidebar is being saved; send again" =>
                {
                    retries += 1;
                    assert!(
                        retries <= MAX_SIDEBAR_RETRIES,
                        "the sidebar lock stayed busy through {MAX_SIDEBAR_RETRIES} sends to {thread}"
                    );
                }
                Err(error) => panic!("send to {thread}: {error:?}"),
            }
            // Wait for the holder, not for a sidebar update: it may only read. The host mutex
            // is free here, and the lock is dropped before the same chat and submission id are
            // sent again.
            let path = self.root.join("user").join("sidebar.json.lock");
            tokio::task::spawn_blocking(move || std::fs::File::open(path)?.lock_shared())
                .await
                .unwrap()
                .unwrap();
        };
        let run: runtime::RunId = reply.run_id.unwrap().as_str().parse().unwrap();
        cache::through(&mut self.h.receiver, run, AgentRunPhase::Waiting).await;
        run
    }

    /// Another message to a conversation that is idle, answered by `side`.
    async fn carry_on(&mut self, run: runtime::RunId, text: &str, side: Side) {
        self.endpoint(side).enqueue(vec![cache::answer()]);
        self.core.runtime.send_message(run, text.into()).unwrap();
        cache::through(&mut self.h.receiver, run, AgentRunPhase::Waiting).await;
    }

    async fn stop(&mut self, run: runtime::RunId) {
        self.core
            .runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        cache::through(&mut self.h.receiver, run, AgentRunPhase::Stopped).await;
        self.core.runtime.wait(run).await.unwrap();
    }

    /// What the core reported for the next `count` completed provider requests: each request's
    /// cache observation, its usage and any diagnostic, in the order they happened.
    async fn usage(&mut self, count: usize) -> Vec<event_bus::Event> {
        let mut taken = Vec::new();
        let mut completed = 0;
        while completed < count {
            let event = self.completions.recv().await.unwrap();
            match event.kind {
                event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
                    ..
                }) => {
                    completed += 1;
                    taken.push(event);
                }
                event_bus::EventKind::Provider(event_bus::ProviderEvent::CacheReuseObserved {
                    ..
                })
                | event_bus::EventKind::Diagnostic(_) => taken.push(event),
                _ => {}
            }
        }
        taken
    }

    fn project_file(&self, project: &str) -> Option<String> {
        let root = match project {
            "p" => self.root.clone(),
            name => self.root.join(format!("project-{name}")),
        };
        std::fs::read_to_string(config::project_main_config_path(&root)).ok()
    }

    fn revision(&self, project: &str) -> SettingsRevision {
        let reply = self
            .core
            .host
            .lock()
            .unwrap()
            .handle_query(
                &SessionId::new("project-profile").unwrap(),
                &Query::Settings(SettingsQuery::GetProjectRoleProfile {
                    project: ProjectId::new(project).unwrap(),
                }),
                &local_desktop(),
            )
            .unwrap();
        let QueryReply::Settings(SettingsReply::ProjectRoleProfile(reply)) = reply else {
            panic!("{reply:?}");
        };
        reply
            .view
            .expect("the project's role configuration is readable")
            .revision
    }

    /// The command the Project settings dialog sends. No provider request follows from it.
    async fn select(&self, project: &str, profile: Option<&str>) {
        let id = OperationId::new(format!("select-{}", self.next())).unwrap();
        let state = settle(
            &self.core,
            &id,
            SettingsCommand::SetProjectRoleProfile(SetProjectRoleProfile {
                operation_id: id.clone(),
                project: ProjectId::new(project).unwrap(),
                profile: profile.map(str::to_owned),
                expected_project_config_revision: self.revision(project),
            }),
        )
        .await;
        assert_eq!(
            state,
            OperationState::Ready,
            "selecting {profile:?} in {project}"
        );
    }

    async fn reload_models(&self) {
        let id = OperationId::new(format!("reload-{}", self.next())).unwrap();
        let state = settle(
            &self.core,
            &id,
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: id.clone(),
            }),
        )
        .await;
        assert_eq!(state, OperationState::Ready);
    }

    async fn finish(mut self, runs: &[runtime::RunId]) {
        for run in runs {
            self.stop(*run).await;
        }
        self.first.assert_drained();
        self.second.assert_drained();
        self.core.shutdown().await.unwrap();
    }
}

// Given: idle conversations of the startup project `p` and of `q` on the first endpoint
// When: both projects select `alt`, the idle conversations continue, new ones start, and `q`
//       clears its selection again
// Then: the selection sends no request; the idle conversations stay on the first endpoint and
//       keep extending what they sent (wire and cache), also after the clear; only the runs
//       started during the selection reach the second endpoint; `r`, which selected nothing,
//       and the runs `q` starts after the clear stay on the first
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn an_idle_conversation_keeps_its_models_and_only_new_runs_use_the_selection() {
    let mut w = World::open().await;
    let a_q = w
        .say(
            "q",
            "q1",
            ComposerRole::Worker,
            &token("a-q"),
            Side::First,
            true,
        )
        .await;
    let mut a_q_usage = w.usage(1).await;
    let a_p = w
        .say(
            "p",
            "p1",
            ComposerRole::Worker,
            &token("a-p"),
            Side::First,
            true,
        )
        .await;
    let mut a_p_usage = w.usage(1).await;

    w.select("q", Some("alt")).await;
    w.select("p", Some("alt")).await;
    assert!(
        w.project_file("q")
            .unwrap()
            .contains("role_profile = \"alt\"")
    );
    assert!(w.project_file("r").is_none());
    assert_eq!(
        w.first.requests().len(),
        2,
        "selecting is no provider request"
    );
    assert!(w.second.requests().is_empty());

    w.carry_on(a_q, "more from the old q", Side::First).await;
    a_q_usage.extend(w.usage(1).await);
    w.carry_on(a_p, "more from the old p", Side::First).await;
    a_p_usage.extend(w.usage(1).await);
    assert!(
        w.second.requests().is_empty(),
        "idle runs keep their models"
    );

    let b_q = w
        .say(
            "q",
            "q2",
            ComposerRole::Worker,
            &token("b-q"),
            Side::Second,
            true,
        )
        .await;
    let mut b_q_usage = w.usage(1).await;
    let b_p = w
        .say(
            "p",
            "p2",
            ComposerRole::Worker,
            &token("b-p"),
            Side::Second,
            true,
        )
        .await;
    w.usage(1).await;
    assert_eq!(
        w.second.requests().len(),
        2,
        "the new runs use the selection"
    );
    w.carry_on(b_q, "more from the new q", Side::Second).await;
    b_q_usage.extend(w.usage(1).await);

    let c_r = w
        .say(
            "r",
            "r1",
            ComposerRole::Worker,
            &token("c-r"),
            Side::First,
            true,
        )
        .await;
    w.usage(1).await;

    w.select("q", None).await;
    assert!(!w.project_file("q").unwrap().contains("role_profile"));
    w.carry_on(a_q, "after the clear", Side::First).await;
    a_q_usage.extend(w.usage(1).await);
    let d_q = w
        .say(
            "q",
            "q3",
            ComposerRole::Worker,
            &token("d-q"),
            Side::First,
            true,
        )
        .await;
    w.usage(1).await;
    w.carry_on(b_q, "the selected one goes on", Side::Second)
        .await;
    b_q_usage.extend(w.usage(1).await);

    let a_q_wire = w.of(Side::First, "a-q");
    assert_eq!(a_q_wire.len(), 3);
    cache::assert_frozen(&w.first, &a_q_wire);
    cache::assert_usage_reuse(&a_q_usage, 3);
    let a_p_wire = w.of(Side::First, "a-p");
    assert_eq!(a_p_wire.len(), 2);
    cache::assert_frozen(&w.first, &a_p_wire);
    assert_reuse_after_the_first(&a_p_usage, 2);
    let b_q_wire = w.of(Side::Second, "b-q");
    assert_eq!(b_q_wire.len(), 3);
    cache::assert_frozen(&w.second, &b_q_wire);
    cache::assert_usage_reuse(&b_q_usage, 3);
    assert_eq!(w.of(Side::First, "c-r").len(), 1);
    assert_eq!(w.of(Side::First, "d-q").len(), 1);
    assert_eq!(w.of(Side::Second, "b-p").len(), 1);
    assert_eq!(w.second.requests().len(), 4);
    w.finish(&[a_q, a_p, b_q, b_p, c_r, d_q]).await;
}

// Given: an orchestrator conversation of `q` that is idle on the first endpoint
// When: `q` selects `alt` and the conversation then delegates a child
// Then: the child's request reaches the second endpoint (the selection), and the parent's next
//       requests still extend what it sent to the first (wire and cache)
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_child_of_an_old_conversation_uses_the_selection_while_the_parent_does_not() {
    let mut w = World::open().await;
    let parent = w
        .say(
            "q",
            "q1",
            ComposerRole::Orchestrator,
            &token("parent"),
            Side::First,
            true,
        )
        .await;
    let mut parent_usage = w.usage(1).await;
    w.select("q", Some("alt")).await;
    assert_eq!(w.first.requests().len(), 1);

    w.first.enqueue(vec![cache::call_with(
        "delegate",
        serde_json::json!({
            "target": {"role": "worker"},
            "prompt": format!("work for {}", token("child")),
        }),
    )]);
    w.second.enqueue(vec![cache::answer()]);
    w.first.enqueue(vec![cache::answer()]);
    w.core
        .runtime
        .send_message(parent, "delegate the work".into())
        .unwrap();
    // The parent is also `Waiting` while its child works, so the three completed requests
    // (the parent delegating, the child, the parent after the result) are the signal.
    let usage = w.usage(3).await;
    let child = w.second.requests();
    assert_eq!(child.len(), 1, "the child used the selection");
    assert!(child[0].to_string().contains(&token("child")));
    let wire = w.of(Side::First, "parent");
    assert_eq!(
        wire.len(),
        3,
        "the parent's requests all went to its own endpoint"
    );
    cache::assert_frozen(&w.first, &wire);
    // Chronological: the parent's delegating request, the child's, the parent's after the result.
    let usage = by_request(usage);
    parent_usage.extend(usage[0].iter().chain(&usage[2]).cloned());
    cache::assert_usage_reuse(&parent_usage, 3);
    cache::assert_usage_reuse(&usage[1], 1);
    w.finish(&[parent]).await;
}

// Given: a role configuration that only an included file of the user configuration defines
// When: the project dialog's view is read and `q` selects it
// Then: the name is a candidate, the selection is accepted and sends no request, and the run `q`
//       starts afterwards reaches the endpoint that configuration routes to (wire and cache)
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_configuration_an_included_file_defines_can_be_selected_and_serves_new_runs() {
    let mut w = World::open().await;
    let reply = w
        .core
        .host
        .lock()
        .unwrap()
        .handle_query(
            &SessionId::new("project-profile").unwrap(),
            &Query::Settings(SettingsQuery::GetProjectRoleProfile {
                project: ProjectId::new("q").unwrap(),
            }),
            &local_desktop(),
        )
        .unwrap();
    let QueryReply::Settings(SettingsReply::ProjectRoleProfile(reply)) = reply else {
        panic!("{reply:?}");
    };
    let candidates = reply.view.expect("readable").candidates;
    assert!(
        candidates.iter().any(|name| name == "team"),
        "{candidates:?}"
    );

    w.select("q", Some("team")).await;
    assert!(w.first.requests().is_empty() && w.second.requests().is_empty());
    let run = w
        .say(
            "q",
            "q1",
            ComposerRole::Worker,
            &token("team"),
            Side::Second,
            true,
        )
        .await;
    let mut usage = w.usage(1).await;
    w.carry_on(run, "more from the new q", Side::Second).await;
    usage.extend(w.usage(1).await);
    assert!(
        w.first.requests().is_empty(),
        "the old endpoint is not used"
    );
    cache::assert_frozen(&w.second, &w.of(Side::Second, "team"));
    cache::assert_usage_reuse(&usage, 2);
    w.finish(&[run]).await;
}

/// What the core reported, split into one group per request (each ends with its usage).
fn by_request(events: Vec<event_bus::Event>) -> Vec<Vec<event_bus::Event>> {
    let mut groups = vec![Vec::new()];
    for event in events {
        let last = matches!(
            event.kind,
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted { .. })
        );
        groups.last_mut().unwrap().push(event);
        if last {
            groups.push(Vec::new());
        }
    }
    groups.pop();
    groups
}

/// Every request of a conversation that did not start it read back the whole input the one
/// before it sent. The first one may already read what other conversations of the endpoint
/// shared with it, which is why it is not required to start cold.
fn assert_reuse_after_the_first(events: &[event_bus::Event], expected: usize) {
    let usage: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                ..
            }) => Some((*input_tokens, *cache_read_tokens)),
            event_bus::EventKind::Diagnostic(d) => {
                assert_ne!(d.code, "CacheRegression", "{d:?}");
                None
            }
            _ => None,
        })
        .collect();
    assert_eq!(usage.len(), expected);
    for pair in usage.windows(2) {
        assert!(
            pair[1].1 >= pair[0].0,
            "entire prior input must be cached: {pair:?}"
        );
    }
}

/// The boundaries the core recorded for each request it reported in `events`, in order
/// (`None` where it made no comparison).
fn boundaries(
    events: &[event_bus::Event],
) -> Vec<Option<Vec<event_bus::cache_diagnosis::CacheBoundary>>> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            event_bus::EventKind::Provider(event_bus::ProviderEvent::CacheReuseObserved {
                diagnosis,
                ..
            }) => Some(diagnosis.as_ref().map(|d| d.input.boundaries.clone())),
            _ => None,
        })
        .collect()
}

/// A conversation of `project` that is stopped, the project selects `profile`, and the thread
/// is continued: the restored run is composed from the selection saved now.
///
/// `pin_kept`: the route the conversation was pinned to (`fixture`) is in the new chain, but
/// behind another member (`other`), so only a pin that is restored to the model the run really
/// uses keeps it on the first endpoint. Otherwise the route is gone and the run switches once.
async fn restore_after_selecting(project: &str, profile: &str, pin_kept: bool) {
    use event_bus::cache_diagnosis::CacheBoundary;
    let mut w = World::open().await;
    let thread = format!("{project}1");
    let name = format!("restored-{project}-{profile}");
    let run = w
        .say(
            project,
            &thread,
            ComposerRole::Worker,
            &token(&name),
            Side::First,
            true,
        )
        .await;
    let mut usage = w.usage(1).await;
    // usage() also keeps diagnostics. Mark the end of the first request
    // here instead of assuming exactly two events per later request.
    let restored_start = usage.len();
    w.stop(run).await;
    w.select(project, Some(profile)).await;
    let side = if pin_kept { Side::First } else { Side::Second };
    let restored = w
        .say(
            project,
            &thread,
            ComposerRole::Worker,
            "continue after the restore",
            side,
            false,
        )
        .await;
    usage.extend(w.usage(1).await);
    // Exercise an unrelated diagnostic between completions deterministically.
    // It must not displace a completion or hide a CacheRegression diagnostic.
    w.core
        .runtime
        .event_bus()
        .emit(event_bus::Event::new(event_bus::EventKind::Diagnostic(
            event_bus::DiagnosticEvent {
                source: "project_profile_test".into(),
                severity: event_bus::DiagnosticSeverity::Info,
                code: "BetweenRestoredTurns".into(),
                detail: "Continuing the restored conversation".into(),
                run_id: Some(restored.to_string()),
                thread_id: Some(thread.clone()),
                call_id: None,
            },
        )));
    w.carry_on(restored, "a normal turn after the restore", side)
        .await;
    usage.extend(w.usage(1).await);
    assert!(usage[restored_start..].iter().any(|e| matches!(
        &e.kind,
        event_bus::EventKind::Diagnostic(d) if d.code == "BetweenRestoredTurns"
    )));
    let marks = boundaries(&usage);
    assert_eq!(marks.len(), 3, "{usage:?}");
    let role_chain = |mark: &Option<Vec<CacheBoundary>>| {
        mark.as_ref()
            .is_some_and(|boundaries| boundaries.contains(&CacheBoundary::RoleChain))
    };

    if pin_kept {
        // The pinned route is in the chain behind the new head: the pin went back to the model
        // the run uses, so it stays on its endpoint, with no boundary, and every request
        // extends what was sent (wire) and what the endpoint cached (mock).
        let wire = w.of(Side::First, &name);
        assert_eq!(wire.len(), 3, "{:?}", w.second.requests().len());
        assert!(
            w.second.requests().is_empty(),
            "the head of the chain was not used"
        );
        cache::assert_frozen(&w.first, &wire);
        cache::assert_usage_reuse(&usage, 3);
        assert!(
            !marks.iter().any(role_chain),
            "a kept pin is no boundary: {marks:?}"
        );
    } else {
        // The pinned route is gone: exactly one switch, at the first request of the restored
        // run, which the new endpoint had never seen; the next normal turn extends it.
        let old = w.of(Side::First, &name);
        assert_eq!(old.len(), 1);
        let wire = w.of(Side::Second, &name);
        assert_eq!(wire.len(), 2);
        cache::assert_frozen(&w.second, &wire);
        assert_eq!(
            marks.iter().filter(|mark| role_chain(mark)).count(),
            1,
            "{marks:?}"
        );
        assert!(
            role_chain(&marks[1]),
            "the switch is the first restored request: {marks:?}"
        );
        cache::assert_usage_reuse(&usage[..restored_start], 1);
        cache::assert_usage_reuse(&usage[restored_start..], 2);
    }
    w.finish(&[restored]).await;
}

// Given: a stopped conversation of a non-startup project and of the startup project
// When: the project selects a profile and the thread is continued in the same process
// Then: the restored run is composed from the saved selection of that project; when the pinned
//       route is in the new chain behind its head it stays on its endpoint without a boundary
//       and extends the sent prefix, and when the route is gone it switches once to the new
//       chain and then extends that prefix
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_restored_conversation_follows_the_saved_selection_of_a_non_startup_project() {
    restore_after_selecting("q", "kept", true).await;
    restore_after_selecting("q", "alt", false).await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_restored_conversation_follows_the_saved_selection_of_the_startup_project() {
    restore_after_selecting("p", "kept", true).await;
    restore_after_selecting("p", "alt", false).await;
}

// Given: an idle conversation of a project that continued once after the project selected `alt`
// When: Reload Models is run explicitly, and the conversation continues, and a new run starts
// Then: before the reload the conversation was on the first endpoint, after it its next request
//       reaches the second one and still extends everything it sent; the new run is there too.
//       The same holds for the startup project, whose conversation holds the model production
//       made for it at startup.
async fn explicit_reload_takes_an_old_conversation_to_the_saved_selection(project: &str) {
    let mut w = World::open().await;
    let thread = |n: u8| format!("{project}{n}");
    let old = w
        .say(
            project,
            &thread(1),
            ComposerRole::Worker,
            &token("old"),
            Side::First,
            true,
        )
        .await;
    let mut usage = w.usage(1).await;
    w.select(project, Some("alt")).await;
    w.carry_on(old, "before the reload", Side::First).await;
    usage.extend(w.usage(1).await);
    assert!(w.second.requests().is_empty());

    w.reload_models().await;
    assert!(
        w.second.requests().is_empty(),
        "a reload sends no request either"
    );
    w.carry_on(old, "after the reload", Side::Second).await;
    let after = w.usage(1).await;
    let fresh = w
        .say(
            project,
            &thread(2),
            ComposerRole::Worker,
            &token("fresh"),
            Side::Second,
            true,
        )
        .await;
    w.usage(1).await;

    let before = w.of(Side::First, "old");
    assert_eq!(before.len(), 2);
    let moved = w.of(Side::Second, "old");
    assert_eq!(moved.len(), 1);
    let sequence = [before[0].clone(), before[1].clone()];
    cache::assert_frozen(&w.first, &sequence);
    // The request after the reload is the first one on the new member, which serves another
    // model: with only that substituted it extends what the conversation sent before, and
    // its cache restarts on the new endpoint (the mock reported nothing read for it).
    let mut last = before[1].clone();
    last["model"] = serde_json::json!(SECOND_MODEL);
    mock_openai::cache_contract::assert_append_only(w.second.protocol(), &last, &moved[0]).unwrap();
    cache::assert_usage_reuse(&usage, 2);
    cache::assert_usage_reuse(&after, 1);
    assert_eq!(w.of(Side::Second, "fresh").len(), 1);
    w.finish(&[old, fresh]).await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn an_explicit_reload_takes_an_old_conversation_to_the_saved_selection() {
    explicit_reload_takes_an_old_conversation_to_the_saved_selection("q").await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn an_explicit_reload_takes_an_old_conversation_of_the_startup_project_to_the_saved_selection()
 {
    explicit_reload_takes_an_old_conversation_to_the_saved_selection("p").await;
}
