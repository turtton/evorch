//! The typed namespaces (PR 08s): one table of operations, the refusals for
//! everything outside it, and the reserved namespaces nothing can say yet.

mod common;

use common::*;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use workbench_protocol::commands::{CommandReply, CommandResult};
use workbench_protocol::envelope::{RequestRejection, decode_request};
use workbench_protocol::events::UiEvent;
use workbench_protocol::handshake::{
    Capability, RecommendedAction, RejectReason, ServerOffer, WireLimits, negotiate,
};
use workbench_protocol::namespaces::{
    ConversationResult, NAMESPACE_NAMES, NAMESPACES, NamespaceStatus, namespace,
};
use workbench_protocol::{ErrorCode, ProtocolVersion};

/// The namespaces no operation is declared for. Derived, so implementing one
/// (in its own module) needs no change here.
fn reserved() -> Vec<&'static str> {
    NAMESPACES
        .iter()
        .filter(|n| n.status == NamespaceStatus::Reserved)
        .map(|n| n.name)
        .collect()
}

fn decode(value: Value) -> Result<(), RequestRejection> {
    decode_request(&serde_json::to_vec(&value).unwrap(), &WireLimits::default()).map(|_| ())
}

fn request(kind: &str, payload: Value) -> Value {
    json!({"request_id": "req-1", "session_id": "sess-1", "kind": kind, "payload": payload})
}

fn code_of(value: Value) -> ErrorCode {
    decode(value).unwrap_err().error.code
}

/// `<namespace>/<operation>` of a namespaced wire value.
fn qualified(value: &Value) -> String {
    format!(
        "{}/{}",
        value["type"].as_str().unwrap(),
        value["payload"]["type"].as_str().unwrap()
    )
}

fn samples<T: serde::Serialize>(values: Vec<T>) -> Vec<(String, Value)> {
    values
        .into_iter()
        .map(|v| {
            let wire = serde_json::to_value(v).unwrap();
            (qualified(&wire), wire)
        })
        .collect()
}

#[test]
fn the_operation_table_and_the_enums_are_one_list() {
    let declared =
        |pick: fn(&workbench_protocol::namespaces::NamespaceInfo) -> &'static [&'static str]| {
            NAMESPACES
                .iter()
                .flat_map(|n| pick(n).iter().map(move |op| format!("{}/{op}", n.name)))
                .collect::<BTreeSet<_>>()
        };
    let sampled = |values: Vec<(String, Value)>| {
        let names: Vec<String> = values.into_iter().map(|(n, _)| n).collect();
        let unique: BTreeSet<String> = names.iter().cloned().collect();
        assert_eq!(names.len(), unique.len(), "an operation is sampled twice");
        unique
    };
    assert_eq!(sampled(samples(all_commands())), declared(|n| n.commands));
    assert_eq!(sampled(samples(all_queries())), declared(|n| n.queries));
    assert_eq!(sampled(samples(all_ui_events())), declared(|n| n.events));

    // An operation name belongs to exactly one namespace per request kind.
    for pick in [
        (|n: &workbench_protocol::namespaces::NamespaceInfo| n.commands)
            as fn(&workbench_protocol::namespaces::NamespaceInfo) -> &'static [&'static str],
        |n| n.queries,
        |n| n.events,
    ] {
        let all: Vec<&str> = NAMESPACES
            .iter()
            .flat_map(|n| pick(n).iter().copied())
            .collect();
        let unique: BTreeSet<&str> = all.iter().copied().collect();
        assert_eq!(all.len(), unique.len());
    }

    let names: Vec<&str> = NAMESPACES.iter().map(|n| n.name).collect();
    assert_eq!(names, NAMESPACE_NAMES);
    for info in NAMESPACES {
        let empty = info.commands.is_empty() && info.queries.is_empty() && info.events.is_empty();
        assert_eq!(
            info.status == NamespaceStatus::Reserved,
            empty,
            "{}: only a reserved namespace is empty",
            info.name
        );
    }
}

#[test]
fn every_operation_round_trips_and_decodes_as_a_request() {
    for (name, wire) in samples(all_commands()) {
        let value = request("command", wire.clone());
        decode(value).unwrap_or_else(|e| panic!("command {name}: {:?}", e.error));
    }
    for (name, wire) in samples(all_queries()) {
        let value = request("query", wire.clone());
        decode(value).unwrap_or_else(|e| panic!("query {name}: {:?}", e.error));
    }
    for (name, wire) in samples(all_ui_events()) {
        let event: UiEvent = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&event).unwrap(), wire, "{name}");
    }
}

#[test]
fn each_operation_asks_for_the_capability_it_always_asked_for() {
    use Capability::*;
    let commands_expected = [
        ("conversation/resolve_project", Conversation),
        ("conversation/create_execution", Conversation),
        ("conversation/branch_thread", Conversation),
        ("conversation/create_goal", Conversation),
        ("conversation/begin_attachment", Conversation),
        ("conversation/append_attachment", Conversation),
        ("conversation/finish_attachment", Conversation),
        ("conversation/discard_attachment", Conversation),
        ("conversation/send_chat", InputReceipts),
        ("conversation/withdraw_follow_up", InputReceipts),
        ("conversation/continue_chat", Commands),
        ("conversation/compact_chat", Commands),
        ("conversation/deliver_follow_ups_next_turn", Commands),
        ("conversation/schedule_reminder", Commands),
        ("conversation/cancel_reminder", Commands),
        ("execution/stop_chat", Commands),
        ("execution/stop_run", Commands),
        ("execution/submit_goal", Commands),
        ("execution/set_goal_review", Commands),
        ("execution/set_goal_checks_paused", Commands),
        ("execution/set_agent_web_tools_enabled", Commands),
        ("execution/start_invocation", Commands),
        ("execution/end_invocation", Commands),
        ("questions/answer_user_question_group", Questions),
        ("approvals/decide_tool_approval", Approvals),
        ("lanes/manage_lane", Commands),
        ("lanes/close_lane", Commands),
    ];
    let queries_expected = [
        ("conversation/get_input_receipts", InputReceipts),
        ("conversation/read_committed_history", CommittedBodies),
        ("conversation/list_reminders", Queries),
        ("conversation/get_reminder_template", Queries),
        ("conversation/preview_reminder_schedule", Queries),
        ("workspace/list_projects", Queries),
        ("workspace/list_threads", Queries),
        ("workspace/get_thread", Queries),
        ("execution/list_runs", Queries),
        ("execution/read_shell_output", Queries),
        ("questions/list_questions", Questions),
        ("questions/get_question_group_context", Questions),
        ("questions/get_legacy_pending_questions", Questions),
        ("approvals/list_approvals", Approvals),
        ("approvals/get_approval_input", Approvals),
        ("lanes/get_lane_management", Queries),
        ("lanes/get_thread_lane_management", Queries),
        ("lifecycle/get_core_status", Queries),
        ("projection/get_command_receipt", Commands),
        ("projection/read_body", CommittedBodies),
        ("projection/read_snapshot", Queries),
    ];
    let actual_commands: Vec<(String, Capability)> = commands()
        .into_iter()
        .map(|c| {
            (
                qualified(&serde_json::to_value(&c).unwrap()),
                c.required_capability(),
            )
        })
        .collect();
    let actual_queries: Vec<(String, Capability)> = queries()
        .into_iter()
        .map(|q| {
            (
                qualified(&serde_json::to_value(&q).unwrap()),
                q.required_capability(),
            )
        })
        .collect();
    for (table, actual) in [
        (&commands_expected[..], actual_commands),
        (&queries_expected[..], actual_queries),
    ] {
        assert_eq!(table.len(), actual.len());
        for (name, capability) in table {
            let found = actual
                .iter()
                .find(|(n, _)| n == name)
                .unwrap_or_else(|| panic!("{name}"));
            assert_eq!(found.1, *capability, "{name}");
        }
    }
}

#[test]
fn the_core_offers_an_explicit_set_with_restart_setup_and_federation_conditional_on_composition() {
    let conditional = [
        Capability::SafeRestart,
        Capability::SetupAssistant,
        Capability::Federation,
    ];
    assert!(
        conditional
            .iter()
            .all(|c| !Capability::IMPLEMENTED.contains(c))
    );
    for capability in Capability::IMPLEMENTED {
        assert!(Capability::ALL.contains(&capability));
    }
    assert_eq!(
        Capability::IMPLEMENTED.len(),
        Capability::ALL.len() - conditional.len()
    );
    // A reserved namespace has no operation, so none has a capability to
    // advertise; whatever an implemented one asks for must be offered.
    for info in NAMESPACES {
        if info.status == NamespaceStatus::Reserved {
            assert!(info.commands.is_empty() && info.queries.is_empty() && info.events.is_empty());
        }
    }
    for command in all_commands() {
        assert!(
            Capability::IMPLEMENTED.contains(&command.required_capability())
                || conditional.contains(&command.required_capability())
        );
    }
    for query in all_queries() {
        assert!(
            Capability::IMPLEMENTED.contains(&query.required_capability())
                || conditional.contains(&query.required_capability())
        );
    }
}

#[test]
fn reserved_namespaces_are_refused_whatever_is_sent_and_never_echoed() {
    let secret = format!("sk-proj-{}", "R".repeat(48));
    for name in reserved() {
        assert_eq!(namespace(name).unwrap().status, NamespaceStatus::Reserved);
        for kind in ["command", "query"] {
            for payload in [
                json!({"type": name, "payload": {"type": "anything", "payload": {}}}),
                json!({"type": name, "payload": {"type": secret, "payload": {"token": secret}}}),
                json!({"type": name}),
                json!({"type": name, "payload": null}),
            ] {
                let rejection = decode(request(kind, payload.clone())).unwrap_err();
                assert_eq!(
                    rejection.error.code,
                    ErrorCode::UnsupportedCapability,
                    "{kind}/{name}: {payload}"
                );
                assert!(!rejection.error.message.contains("sk-proj-"));
                assert_eq!(rejection.request_id.unwrap().as_str(), "req-1");
            }
        }
        // Nothing exists in it to deserialize into either.
        let wire = json!({"type": name, "payload": {"type": "anything"}});
        assert!(
            serde_json::from_value::<workbench_protocol::commands::Command>(wire.clone()).is_err()
        );
        assert!(
            serde_json::from_value::<workbench_protocol::queries::Query>(wire.clone()).is_err()
        );
        assert!(serde_json::from_value::<UiEvent>(wire).is_err());
    }
}

#[test]
fn unknown_namespaces_and_operations_are_unsupported_and_defects_are_invalid() {
    let secret = format!("sk-proj-{}", "U".repeat(48));
    let unsupported = [
        request(
            "command",
            json!({"type": secret, "payload": {"type": "stop_chat", "payload": {}}}),
        ),
        request(
            "command",
            json!({"type": "execution", "payload": {"type": secret, "payload": {}}}),
        ),
        // A real operation in the wrong namespace is not that namespace's.
        request(
            "command",
            json!({"type": "conversation", "payload": {"type": "stop_chat", "payload": {"thread": "t", "expected_root": "r", "expected": {"type": "root_only"}}}}),
        ),
        // A query name sent as a command, and the other way round.
        request(
            "command",
            json!({"type": "lifecycle", "payload": {"type": "get_core_status"}}),
        ),
        request(
            "query",
            json!({"type": "execution", "payload": {"type": "stop_chat", "payload": {"thread": "t", "expected_root": "r", "expected": {"type": "root_only"}}}}),
        ),
        // The flat shape of protocol version 1 has no alias.
        request(
            "command",
            json!({"type": "send_chat", "payload": {"project": "p", "thread": "t"}}),
        ),
        request("query", json!({"type": "get_core_status"})),
        request(
            "query",
            json!({"type": "list_threads", "payload": {"project": "p"}}),
        ),
    ];
    for value in unsupported {
        let rejection = decode(value.clone()).unwrap_err();
        assert_eq!(
            rejection.error.code,
            ErrorCode::UnsupportedCapability,
            "{value}"
        );
        assert!(!rejection.error.message.contains("sk-proj-"), "{value}");
    }
    let invalid = [
        // Missing required field, wrong type, unknown field.
        request(
            "command",
            json!({"type": "execution", "payload": {"type": "stop_run", "payload": {"thread": "t"}}}),
        ),
        request(
            "command",
            json!({"type": "execution", "payload": {"type": "stop_run", "payload": {"thread": 1, "run": "r"}}}),
        ),
        request(
            "command",
            json!({"type": "execution", "payload": {"type": "stop_run", "payload": {"thread": "t", "run": "r", (secret.clone()): 1}}}),
        ),
        // The namespace level and the operation level are closed shapes.
        request(
            "command",
            json!({"type": "execution", "payload": {"type": "stop_run", "payload": {"thread": "t", "run": "r"}, (secret.clone()): 1}}),
        ),
        request(
            "query",
            json!({"type": "workspace", "payload": {"type": "get_thread", "payload": {"thread": "t"}}, (secret.clone()): 1}),
        ),
        // Namespace without an operation, or an operation that is not a name.
        request("command", json!({"type": "execution"})),
        request(
            "command",
            json!({"type": "execution", "payload": {"type": 7}}),
        ),
        request("query", json!({"type": 7})),
    ];
    for value in invalid {
        let rejection = decode(value.clone()).unwrap_err();
        assert_eq!(rejection.error.code, ErrorCode::InvalidRequest, "{value}");
        assert!(!rejection.error.message.contains("sk-proj-"), "{value}");
    }
}

#[test]
fn nested_lane_management_is_classified_like_every_other_operation() {
    let manage = |action: Value, extra: Option<(&str, Value)>| {
        let mut payload = json!({"request": {
            "operation_id": "op-1", "lane_id": "lane-1",
            "expected_management_revision": "1", "action": action,
        }});
        if let Some((key, value)) = extra {
            payload[key] = value;
        }
        request(
            "command",
            json!({"type": "lanes", "payload": {"type": "manage_lane", "payload": payload}}),
        )
    };
    let set_policy = json!({"type": "set_policy", "payload": {"policy": "summary"}});
    decode(manage(set_policy.clone(), None)).unwrap();
    decode(manage(json!({"type": "detach"}), None)).unwrap();
    // Provenance is the core's to attach, never the client's.
    assert_eq!(
        code_of(manage(set_policy.clone(), Some(("actor", json!("user"))))),
        ErrorCode::InvalidRequest
    );
    // `detached` is not a policy a client may ask for.
    assert_eq!(
        code_of(manage(
            json!({"type": "set_policy", "payload": {"policy": "detached"}}),
            None
        )),
        ErrorCode::InvalidRequest
    );
    // An action this protocol does not name is unsupported (a newer client),
    // not malformed; the diagnostic never echoes it.
    let unknown = decode(manage(
        json!({"type": "teleport", "payload": {"secret": "s3cr3t"}}),
        None,
    ))
    .unwrap_err();
    assert_eq!(unknown.error.code, ErrorCode::UnsupportedCapability);
    assert!(!format!("{unknown:?}").contains("teleport"));
    assert!(!format!("{unknown:?}").contains("s3cr3t"));
    // A known action with a missing field, a wrong type or an unknown field is
    // malformed.
    for malformed in [
        json!({"type": "set_policy"}),
        json!({"type": "set_policy", "payload": {}}),
        json!({"type": "set_policy", "payload": {"policy": 7}}),
        json!({"type": "set_policy", "payload": {"policy": "summary", "extra": 1}}),
        json!({"type": "reattach", "payload": {"lead_thread_id": "t"}}),
        json!({"type": "detach", "payload": {"extra": 1}}),
        json!({"payload": {"policy": "summary"}}),
        json!({"type": 5}),
    ] {
        assert_eq!(code_of(manage(malformed, None)), ErrorCode::InvalidRequest);
    }
    // Every action name the classifier knows decodes; the list tracks the enum.
    for action in workbench_protocol::namespaces::lanes::MANAGE_LANE_ACTIONS {
        let full = match *action {
            "set_policy" => json!({"type": "set_policy", "payload": {"policy": "summary"}}),
            "reattach" => json!({"type": "reattach", "payload": {
                "lead_thread_id": "t", "expected_lead_root_run_id": "r"}}),
            "move" => json!({"type": "move", "payload": {
                "lead_thread_id": "t", "expected_lead_root_run_id": "r"}}),
            _ => json!({"type": action}),
        };
        decode(manage(full, None)).unwrap();
    }
    decode(request(
        "query",
        json!({"type": "lanes", "payload": {"type": "get_lane_management", "payload": {"lane_id": "lane-1"}}}),
    ))
    .unwrap();
}

// Version 3 made a question's creation order (`QuestionView::sequence`) required, which a
// version 2 peer neither sends nor accepts, so a version 2 client must not get past the
// handshake: it would otherwise fail at the first frame that carries a question. Version 4
// made the restart interrupt policy a required field of the request, so a version 3 client
// is refused the same way instead of failing at its first restart request. Version 6 added
// the credential fingerprint to every credential slot, which a version 5 client's slot
// (`deny_unknown_fields`) does not accept, so a version 5 client is refused here instead of
// losing its connection when it first reads the credential status. Version 7 added the thread
// list's plan progress (`ThreadSummary::plan_progress`), which a version 6 client does not accept. Version 8
// added the latest request's token counts and the lane cost, and version 9 the pull request
// description of the snapshot view (`deny_unknown_fields`), so a version 8 client is refused here
// instead of losing its connection when it first reads a pull request. Version 10 added the plan change cause `runtime_link`, which a version 9
// client cannot decode in a plan history entry, so a version 9 client is refused here too.
// Version 11 added why a run waits (`RunSummary::waiting_kind`), so a version 10 client is refused
// here as well. Version 12 added the wall time of `ThreadUsage` and `RunUsage`, which a version 11
// client does not accept, so a version 11 client is refused here instead of failing at the first
// usage read.
// Version 13 replaced the composing preview text with a structured preview (`ComposingChanged::preview`),
// which a version 12 client cannot decode, so a version 12 client is refused here too.
// Version 14 added the run's prompt-cache notice event, which a version 13 client cannot decode, so
// a version 13 client is refused here as well.
// Version 21 added the scope `all_with_system_stats`, which a version 20 core cannot parse, so a
// version 21 client refuses to talk to it at the handshake instead of at its first subscribe.
// Version 22 added the run wait kind `provider_capacity`, which a version 21 client cannot decode.
// Version 23 replaced the question answer command, which a version 22 core cannot parse.
// Version 25 added the settings command `save_provider_request_limit`, which a version 24 core
// cannot parse, so a version 25 client refuses to talk to it at the handshake.
// Version 26 made `stop_chat` carry the root and the live subagents the client showed, which a
// version 25 core (it reads only `thread`) would drop silently, so a version 26 client refuses it.
// Version 27 added the settings query `get_project_discord_status` and its event, which a version 26
// core cannot parse, so a version 27 client refuses to talk to it at the handshake.
// Version 28 added `RunUsage::measured` (`get_run_usage` carries the size the provider measured of a
// run) and the window and compaction of `RunContextOverview`, which a version 27 client (it denies
// unknown fields) cannot decode, so a version 28 client refuses a version 27 core at the handshake.
// Version 29 added the diagnostics query `get_context_message` and `RunContextOverview::snapshot_ref`,
// which a version 28 client (it denies unknown fields) cannot decode, so a version 29 client refuses a
// version 28 core at the handshake.
// Version 30 added the diagnostics queries `get_context_preview` and `get_context_section`, which a
// version 29 client (it denies unknown fields) cannot decode, so a version 30 client refuses a
// version 29 core at the handshake.
// Version 31 added the settings commands and query that edit a project's Discord settings and the
// `auth` commands that store and remove its bot token, which a version 30 core cannot parse, so a
// version 31 client refuses to talk to it at the handshake.
// Version 32 replaced the settings command `save_route` with `save_routing` (every unsaved route of
// a profile in one write), which a version 31 core cannot parse, so a version 32 client refuses it
// at the handshake.
// Version 33 added `history_invalidated`, which a version 32 client (its event enum is closed)
// cannot decode, so a version 33 client refuses a version 32 core at the handshake.
// Version 34 added `ProviderInput::Openai`, `SaveProvider::api_key` and `FetchProviderModels::draft`,
// which a version 33 core cannot decode (it denies unknown fields), so a version 34 client refuses
// a version 33 core at the handshake.
// Version 35 added the update targets and Prepare, which a version 34 core cannot parse, so a
// version 35 client refuses it at the handshake.
// Version 36 added the diagnostics quota fields `hidden_from_status_bar` and `routing` and
// `ChainEntry::when_unavailable`, which a version 35 core cannot decode (it denies unknown fields),
// so a version 36 client refuses a version 35 core at the handshake.
// Version 37 added `QuotaProvider::Openrouter`, which a version 36 core cannot decode, so a version 37
// client refuses a version 36 core at the handshake.
// Version 38 made the Discord binding of a project a set of guilds and channels (settings command,
// view and status), which a version 37 peer cannot encode or decode, so a version 38 client refuses a
// version 37 core at the handshake.
// Version 39 added the stop rule fields of `ProviderView` and `ProviderInput`
// (`stop_at_quota_used_percent`, `stop_below_balance_usd`), which a version 38 core cannot decode
// (it denies unknown fields), so a version 39 client refuses a version 38 core at the handshake.
// Version 43 added `OpenaiCompatibleKind::Openrouter`, `ProviderView::management_credential`, the same
// field on `ProviderInput::OpenaiCompatible` and `SaveProvider::management_key`, which a version 42 core
// cannot decode (it denies unknown fields), so a version 43 client refuses a version 42 core at the
// Version 44 added `ResumeProjectDiscordWrites`, `DiscordBindingView::lead_thread` and
// `ProjectDiscordSettingsView::hand_off_candidates`, which a version 43 peer cannot encode or decode,
// so a version 44 client refuses a version 43 core at the handshake.
// Version 45 replaced the single link of `ThreadPullRequest` with `links` and a `focus`, and gave
// `unlink_pull_request` and `refresh_pull_request` a `link_revision`, which a version 44 peer cannot
// decode, so a version 45 client refuses a version 44 core at the handshake.
// Version 46 added free-text problem reports and the self-improvement and issue-reporting Features
// sections, which a version 45 core cannot parse, so a version 46 client refuses it at the handshake.
// Version 47 added the trials of an evaluation member and the structured group notice, which a
// version 46 core cannot decode (it denies unknown fields), so a version 47 client refuses it at the
// handshake.
// Version 48 added the names and role choices for the owner's screen (`DiscordSourceView::guild_name`,
// `channel_name`, `ProjectDiscordSettingsView::guild_hints`, `DiscordBindingView::waiting`, `posts`), so a
// version 48 client refuses a version 47 core.
// Version 49 added the Features section `WebAccess` (the patch, values and view fields), which a version 48
// peer cannot encode or decode, so a version 49 client refuses a version 48 core at the handshake.
// Version 50 added `LinkOrigin::Automatic` and `LinkView::source`, which a version 49 peer cannot decode, so a
// version 50 client refuses a version 49 core at the handshake.
// Version 51 added the run roles `explorer`, `web_researcher`, `multimodal_looker` and `evaluator` (`RunRole`), which a
// version 50 peer cannot decode, so a version 51 client refuses a version 50 core at the handshake.
// Version 52 added the project layout command, query and reply, which a version 51 peer cannot decode, so a
// version 52 client refuses a version 51 core at the handshake.
// Version 53 added `QuotaRouting::waiting`, which a version 52 peer cannot decode, so a version 53 client
// refuses a version 52 core at the handshake.
// Version 54 added the Claude Agent SDK sign-in fields and variants, which a version 53 peer cannot decode, so a
// version 54 client refuses a version 53 core at the handshake.
// Version 55 added `ThreadCleanupFeature::closed_lane_archive_after_days`, which a version 54 peer cannot decode, so a
// version 55 client refuses a version 54 core at the handshake.
// Version 56 adds effective archive/pin flags and sidebar tree metadata to thread summaries.
// Version 57 added `InputReceipt::not_delivered`, which a version 56 peer cannot decode, so a version 57 client
// refuses a version 56 core at the handshake.
// Version 58 added the lane Move action, the lead execution state and the thread-keyed lane management query,
// which a version 56 or 57 peer cannot decode, so a version 58 client refuses a version 57 core at the handshake.
// Version 59 added the settings command `save_resident_session_limit` and `SettingsSnapshot::resident_sessions`, which a
// version 58 peer cannot decode, so a version 59 client refuses a version 58 core at the handshake.
// Version 60 added `RunSummary::automatic_wake_failure` and `ObservedStop::AutomaticWakeFailure`, which a version 59 peer
// cannot decode, so a version 60 client refuses a version 59 core at the handshake.
// Version 61 added `LaneSummary::latest_report_unreadable`, which a version 59 or 60 peer cannot decode, so a
// version 61 client refuses a version 59 or 60 core at the handshake.
// Version 62 added `RunWaitingKind::ResidentSession`, which a version 61 peer cannot decode, so a version 62 client
// refuses a version 61 core at the handshake.
// Version 63 added `RequestTiming::generation_tokens_per_second_x10` and `RequestTiming::generation_ttft_ms`, which a
// version 62 peer cannot decode, so a version 63 client refuses a version 62 core at the handshake.
// Version 64 added `CoreStatus::tool_sandbox`, which a version 63 peer cannot decode, so a version 64 client
// refuses a version 63 core at the handshake.
// Version 65 added `EvaluationGroupSummary::member_counts` and `trial_counts`, which a version 64 peer cannot decode, so a
// version 65 client refuses a version 64 core at the handshake.
// Version 66 added `LanePage::unreadable_lanes` (ListLanes), which a version 65 peer cannot decode, so a version 66
// client refuses a version 65 core at the handshake.
// Version 67 added `AttributeReach::fast_not_enabled`, `ProviderView::supports_fast` and
// `ProviderInput::OpenaiCompatible::supports_fast`, which a version 66 peer cannot decode, so a version 67
// client refuses a version 66 core at the handshake.
// Version 68 added the Features section `RunJs` (`FeatureSection::RunJs`, `FeatureValues::run_js`,
// `FeatureSettingsPatch::run_js`, `FeatureSettingsView::run_js`), which a version 67 peer cannot encode or decode, so a
// version 68 client refuses a version 67 core at the handshake.
// Version 69 applies every settings save of the user configuration to the running core, so a version 69
// client refuses a version 68 core, which leaves that to `reload_models`, at the handshake.
// Version 70 adds typed lane report references and unreadable-report context, so a version 70 client
// refuses a version 69 core at the handshake.
// Version 71 added `PlanNodeView::link`, `PlanSummary::lane_leaves` and a 48 KiB bound for the conversation plan
// tree page, which a version 70 peer cannot decode or refuses (its bound is 16 KiB), so a version 71 client refuses a version
// 70 core at the handshake.
// Version 72 added `LanesQuery::ListLeadAttention`, `LanesReply::LeadAttention`, `LaneDetail::attention_unreadable` and
// `LaneSummary::latest_report_seq` and `latest_report_preview`, which a version 71 or earlier peer cannot decode, so a
// version 72 client refuses an earlier core at the handshake.
// Version 73 adds `CommittedMessage::submission_id`, so a version 73 client refuses a version 72 core at the
// handshake.
// Version 74 added `MessageRole::AgentInput` and `CommittedMessage::agent_input`, which a version 73 or earlier peer
// cannot decode, so a version 74 client refuses an earlier core at the handshake.
// Version 75 adds the cloud provider token operations of the auth namespace, which a version 74 peer cannot decode, so
// a version 75 client refuses a version 74 core at the handshake.
// Version 76 added `HandshakeReply::Starting`. A core sends it only to a client of its own version, so an earlier
// client gets the rejection and never a frame it cannot decode.
// Version 77 added `ReportRefView`, `RefResolution` and `unreadable_refs`, which a version 76 peer cannot decode, so a
// version 77 client refuses an earlier core at the handshake.
// Version 78 added `DiffTotalsView` on `SnapshotView` and `PullRequestCardView`, which an earlier peer cannot decode,
// so a version 78 client refuses an earlier core at the handshake.
// Version 79 added the question references and supersession links, which a version 78 or earlier peer cannot decode, so
// a version 79 client refuses an earlier core at the handshake.
// Version 80 raised the bounds of a question view's group title and body, which a version 79 peer refuses, so a
// version 80 client refuses an earlier core at the handshake.
// Version 81 added the wake references and counts of a question group, which an earlier peer cannot decode, so a
// version 81 client refuses an earlier core at the handshake.
// Version 82 added what a provider save did to the routes, which an earlier peer cannot decode, so a version 82
// client refuses an earlier core at the handshake.
// Version 83 added the preview and the add of routes generated from models.dev, which an earlier peer cannot
// decode, so a version 83 client refuses an earlier core at the handshake.
// Version 84 added the image input warnings of the bindings view, which an earlier peer cannot decode, so a version
// 84 client refuses an earlier core at the handshake.
// Version 85 added the lane record issue query and the withdrawal count of a management result, which an earlier
// peer cannot decode, so a version 85 client refuses an earlier core at the handshake.
// Version 86 added the count of lessons a memory list left out and longer lesson ids, which an earlier peer
// refuses, so a version 86 client refuses an earlier core at the handshake.
#[test]
fn a_client_of_an_earlier_version_fails_the_handshake_as_a_clear_mismatch() {
    assert_eq!(ProtocolVersion::CURRENT, ProtocolVersion(86));
    let core = workbench_protocol::ids::CoreIdentity::new("core-abc").unwrap();
    for earlier in [
        ProtocolVersion(1),
        ProtocolVersion(2),
        ProtocolVersion(3),
        ProtocolVersion(4),
        ProtocolVersion(5),
        ProtocolVersion(6),
        ProtocolVersion(7),
        ProtocolVersion(8),
        ProtocolVersion(9),
        ProtocolVersion(10),
        ProtocolVersion(11),
        ProtocolVersion(12),
        ProtocolVersion(13),
        ProtocolVersion(14),
        ProtocolVersion(15),
        ProtocolVersion(16),
        ProtocolVersion(17),
        ProtocolVersion(18),
        ProtocolVersion(19),
        ProtocolVersion(20),
        ProtocolVersion(21),
        ProtocolVersion(22),
        ProtocolVersion(23),
        ProtocolVersion(24),
        ProtocolVersion(25),
        ProtocolVersion(26),
        ProtocolVersion(27),
        ProtocolVersion(28),
        ProtocolVersion(29),
        ProtocolVersion(30),
        ProtocolVersion(31),
        ProtocolVersion(32),
        ProtocolVersion(33),
        ProtocolVersion(34),
        ProtocolVersion(35),
        ProtocolVersion(36),
        ProtocolVersion(37),
        ProtocolVersion(38),
        ProtocolVersion(39),
        ProtocolVersion(40),
        ProtocolVersion(41),
        ProtocolVersion(42),
        ProtocolVersion(43),
        ProtocolVersion(44),
        ProtocolVersion(45),
        ProtocolVersion(46),
        ProtocolVersion(47),
        ProtocolVersion(48),
        ProtocolVersion(49),
        ProtocolVersion(50),
        ProtocolVersion(51),
        ProtocolVersion(52),
        ProtocolVersion(53),
        ProtocolVersion(54),
        ProtocolVersion(55),
        ProtocolVersion(56),
        ProtocolVersion(57),
        ProtocolVersion(58),
        ProtocolVersion(59),
        ProtocolVersion(60),
        ProtocolVersion(61),
        ProtocolVersion(62),
        ProtocolVersion(63),
        ProtocolVersion(64),
        ProtocolVersion(65),
        ProtocolVersion(66),
        ProtocolVersion(67),
        ProtocolVersion(68),
        ProtocolVersion(69),
        ProtocolVersion(70),
        ProtocolVersion(71),
        ProtocolVersion(72),
        ProtocolVersion(73),
        ProtocolVersion(74),
        ProtocolVersion(75),
        ProtocolVersion(76),
        ProtocolVersion(77),
        ProtocolVersion(78),
        ProtocolVersion(79),
        ProtocolVersion(80),
        ProtocolVersion(81),
        ProtocolVersion(82),
        ProtocolVersion(83),
        ProtocolVersion(84),
        ProtocolVersion(85),
    ] {
        let mut hello = client_hello();
        hello.supported_versions = vec![earlier];
        let rejected = negotiate(
            &hello,
            &ServerOffer {
                core: &core,
                versions: &[ProtocolVersion::CURRENT],
                capabilities: &Capability::IMPLEMENTED,
            },
        )
        .unwrap_err();
        assert_eq!(
            rejected.reason,
            RejectReason::UnsupportedVersion,
            "{earlier:?}"
        );
        assert_eq!(
            rejected.recommended_action,
            RecommendedAction::UpgradeClient
        );
        assert_eq!(rejected.supported_versions, [ProtocolVersion::CURRENT]);
    }
}

#[test]
fn a_query_is_answered_in_its_own_namespace() {
    let query_namespaces: BTreeSet<String> = samples(all_queries())
        .into_iter()
        .map(|(name, _)| name.split('/').next().unwrap().to_owned())
        .collect();
    let reply_namespaces: BTreeSet<String> = samples(all_query_replies())
        .into_iter()
        .map(|(name, _)| name.split('/').next().unwrap().to_owned())
        .collect();
    assert_eq!(query_namespaces, reply_namespaces);
    // Spot-check the pairing the host adapters rely on.
    let reply_names: BTreeSet<String> = samples(all_query_replies())
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    for expected in [
        "conversation/input_receipts",
        "conversation/committed_history",
        "workspace/projects",
        "workspace/threads",
        "workspace/thread",
        "workspace/skills",
        "execution/runs",
        "questions/questions",
        "approvals/approvals",
        "approvals/approval_input",
        "lanes/lane_management",
        "lifecycle/core_status",
        "projection/command_receipt",
        "projection/body",
        "projection/snapshot",
    ] {
        assert!(reply_names.contains(expected), "{expected}");
    }
}

#[test]
fn a_command_receipt_has_no_per_namespace_optional_fields() {
    let plain = serde_json::to_value(CommandReply::accepted()).unwrap();
    assert_eq!(plain, json!({"disposition": "accepted"}));
    let typed = serde_json::to_value(CommandReply::with_result(CommandResult::Conversation(
        ConversationResult::AttachmentDiscarded,
    )))
    .unwrap();
    assert_eq!(
        typed,
        json!({"disposition": "accepted", "result": {"type": "conversation", "payload": {"type": "attachment_discarded"}}})
    );
    // The former per-namespace fields are gone, not tolerated.
    for field in ["conversation", "lane_management"] {
        let mut old = plain.clone();
        old[field] = json!({"type": "attachment_discarded"});
        assert!(
            serde_json::from_value::<CommandReply>(old).is_err(),
            "{field}"
        );
    }
    // Exercise implemented namespaces even after the last reserved one is filled.
    for namespace in ["artifacts", "browser"] {
        let wire = json!({"disposition":"accepted","result":{
            "type":namespace,"payload":{"type":"accepted","payload":{
                "operation_id":"1234567890abcdef1234567890abcdef"
            }}
        }});
        let receipt: CommandReply = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(receipt).unwrap(), wire);
        for field in ["artifacts", "browser", "conversation", "lane_management"] {
            let mut legacy = wire.clone();
            legacy[field] = json!({"operation_id":"1234567890abcdef1234567890abcdef"});
            assert!(
                serde_json::from_value::<CommandReply>(legacy).is_err(),
                "{field}"
            );
        }
    }
    for name in reserved() {
        let wire =
            json!({"disposition": "accepted", "result": {"type": name, "payload": {"type": "x"}}});
        assert!(serde_json::from_value::<CommandReply>(wire).is_err());
    }
}

#[test]
fn an_event_names_its_namespace_and_only_projection_notices_end_a_subscription() {
    for (name, wire) in samples(all_ui_events()) {
        let event: UiEvent = serde_json::from_value(wire).unwrap();
        assert_eq!(event.namespace(), name.split('/').next().unwrap(), "{name}");
        assert_eq!(
            event.ends_subscription(),
            event.namespace() == "projection"
                && matches!(
                    name.as_str(),
                    "projection/resync_required" | "projection/subscription_closed"
                ),
            "{name}"
        );
    }
}

#[test]
fn a_close_preview_is_bounded_like_every_other_reply() {
    use workbench_protocol::namespaces::lanes::{
        LaneClosePreview, MAX_CLOSE_PREVIEW_ARTIFACT_REFS, MAX_CLOSE_PREVIEW_CRITERIA,
        MAX_CLOSE_PREVIEW_ITEM_BYTES, MAX_CLOSE_PREVIEW_OBJECTIVE_BYTES,
    };
    let preview = |edit: &dyn Fn(&mut Value)| {
        let mut value = json!({
            "lane_id": "lane-1", "thread_id": "thread-2", "objective": "o",
            "acceptance_criteria": ["it builds"], "brief_revision": "2",
            "management_revision": "3", "request_revision": "5",
            "ready": {"report_seq": "4", "brief_revision": "2", "summary": "done",
                "artifact_refs": ["a"], "artifact_ref_count": 1},
            "open_question_count": 0, "running": false
        });
        edit(&mut value);
        serde_json::from_value::<LaneClosePreview>(value).unwrap()
    };
    assert!(preview(&|_| {}).validate().is_ok());
    let long = |len: usize| "x".repeat(len);
    assert!(
        preview(&|v| {
            v["objective"] = json!(long(MAX_CLOSE_PREVIEW_OBJECTIVE_BYTES + 1));
        })
        .validate()
        .is_err()
    );
    assert!(
        preview(&|v| {
            v["acceptance_criteria"] = json!(vec!["c"; MAX_CLOSE_PREVIEW_CRITERIA + 1]);
        })
        .validate()
        .is_err()
    );
    assert!(
        preview(&|v| {
            v["ready"]["artifact_refs"] = json!(vec!["r"; MAX_CLOSE_PREVIEW_ARTIFACT_REFS + 1]);
        })
        .validate()
        .is_err()
    );
    assert!(
        preview(&|v| {
            v["ready"]["artifact_refs"] = json!([long(MAX_CLOSE_PREVIEW_ITEM_BYTES + 1)]);
        })
        .validate()
        .is_err()
    );
}

// The cache notice carries ids and fixed vocabulary only: it round-trips through the wire form
// and a notice that names more components than exist is refused.
#[test]
fn the_cache_notice_event_round_trips_with_fixed_vocabulary_only() {
    use workbench_protocol::ids::{RunId, ThreadId};
    use workbench_protocol::namespaces::execution::{
        CacheMissComponentView, CacheMissNoticeView, CacheMissReasonView, ExecutionEvent,
    };
    let notice = CacheMissNoticeView {
        request_id: "req-1".into(),
        reason: CacheMissReasonView::UnexplainedInputChange,
        components: vec![
            CacheMissComponentView::Tools,
            CacheMissComponentView::History,
        ],
    };
    let event = ExecutionEvent::CacheMissChanged {
        thread: ThreadId::new("thread").unwrap(),
        run: RunId::new("run").unwrap(),
        notice: Some(notice.clone()),
    };
    event.validate().unwrap();
    let text = serde_json::to_string(&event).unwrap();
    assert_eq!(
        serde_json::from_str::<ExecutionEvent>(&text).unwrap(),
        event
    );
    assert!(text.contains("unexplained_input_change") && text.contains("\"tools\""));
    let cleared = ExecutionEvent::CacheMissChanged {
        thread: ThreadId::new("thread").unwrap(),
        run: RunId::new("run").unwrap(),
        notice: None,
    };
    let text = serde_json::to_string(&cleared).unwrap();
    assert!(!text.contains("notice"));
    assert_eq!(
        serde_json::from_str::<ExecutionEvent>(&text).unwrap(),
        cleared
    );
    let too_many = ExecutionEvent::CacheMissChanged {
        thread: ThreadId::new("thread").unwrap(),
        run: RunId::new("run").unwrap(),
        notice: Some(CacheMissNoticeView {
            components: vec![CacheMissComponentView::System; 6],
            ..notice
        }),
    };
    assert!(too_many.validate().is_err());
}

#[test]
fn retired_teams_namespace_is_not_reserved_or_decodable() {
    let wire = serde_json::json!({"type": "teams", "payload": {"type":"get_team", "payload":{"thread":"thr-1"}}});
    assert!(workbench_protocol::namespaces::namespace("teams").is_none());
    assert!(serde_json::from_value::<workbench_protocol::commands::Command>(wire.clone()).is_err());
    assert!(serde_json::from_value::<workbench_protocol::queries::Query>(wire.clone()).is_err());
    assert!(serde_json::from_value::<workbench_protocol::events::UiEvent>(wire).is_err());
}

#[test]
fn a_lane_page_without_a_warning_has_the_bytes_of_a_page_and_a_warning_is_bounded() {
    use workbench_protocol::namespaces::lanes::{LanePage, LaneSummary, MAX_UNREADABLE_LANES};
    use workbench_protocol::views::Page;
    use workbench_protocol::wire::Revision;

    let page = Page::<LaneSummary> {
        items: Vec::new(),
        next_cursor: None,
        snapshot_revision: Revision(3),
    };
    let converted = LanePage::from(page.clone());
    assert_eq!(
        serde_json::to_value(&converted).unwrap(),
        serde_json::to_value(&page).unwrap()
    );
    assert!(converted.validate().is_ok());

    let with_warning = |ids: usize, extra: Value| {
        let mut warning = json!({
            "lane_ids": (0..ids).map(|n| format!("lane-{n}")).collect::<Vec<_>>(),
            "omitted": 0
        });
        warning
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"items": [], "snapshot_revision": "3", "unreadable_lanes": warning})
    };
    let ok: LanePage =
        serde_json::from_value(with_warning(MAX_UNREADABLE_LANES, json!({}))).unwrap();
    assert!(ok.validate().is_ok());
    let too_many: LanePage =
        serde_json::from_value(with_warning(MAX_UNREADABLE_LANES + 1, json!({}))).unwrap();
    assert!(too_many.validate().is_err());
    assert!(serde_json::from_value::<LanePage>(with_warning(1, json!({"rows": 1}))).is_err());
}

#[test]
fn a_features_view_carries_saved_run_js_scopes_within_the_bounds_and_only_counts_the_running_ones()
{
    use workbench_protocol::namespaces::settings::{
        MAX_RUN_JS_SCOPES, RunJsFeature, SettingsReply,
    };
    let reply = |saved: RunJsFeature, running: RunJsFeature| {
        let mut view = common::areas::settings::feature_settings();
        view.saved.run_js = saved;
        view.running.run_js = running;
        SettingsReply::FeatureSettings(Box::new(view)).validate(&WireLimits::default())
    };
    let feature = |scopes: Option<usize>, count: u32| RunJsFeature {
        enabled: true,
        scopes: scopes.map(|n| vec!["worker:wide".to_owned(); n]),
        scopes_count: count,
    };
    assert!(reply(feature(Some(2), 2), feature(None, 2)).is_ok());
    assert!(reply(feature(None, 1025), feature(None, 1025)).is_ok());
    assert!(
        reply(
            feature(Some(MAX_RUN_JS_SCOPES + 1), 1025),
            feature(None, 1025)
        )
        .is_err()
    );
    assert!(reply(feature(None, 2), feature(Some(2), 2)).is_err());
}

#[test]
fn lane_record_issues_round_trip_and_refuse_unknown_fields_and_variants() {
    use workbench_protocol::namespaces::{LanesQuery, LanesReply};
    let issue = |issue: Value| {
        json!({"type": "lane_record_issues", "payload": {
            "items": [{"lane_id": "lane-1", "issue": issue}], "snapshot_revision": "3"}})
    };
    let notice = json!({"type": "notice", "payload": {
        "kind": "ready", "reason": "mismatch", "state": "retired", "receipt": "received"}});
    let withdrawn = |notice: Value| {
        json!({"type": "instructions_withdrawn", "payload": {
            "withdrawn_instructions": 1, "cause": "update_closed_lane", "change_revision": "2",
            "recorded_at": "5", "notice": notice}})
    };
    let unreadable = json!({"type": "unreadable_withdrawal_record", "payload": {}});
    for value in [
        notice.clone(),
        withdrawn(json!({"type": "not_yet"})),
        withdrawn(json!({"type": "sent"})),
        withdrawn(json!({"type": "unreachable", "payload": {"reason": "gone"}})),
        unreadable,
    ] {
        let wire = issue(value);
        let reply: LanesReply = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&reply).unwrap(), wire);
        assert!(reply.validate(&WireLimits::default()).is_ok());
    }

    // An unknown field or variant anywhere is refused, never skipped.
    for (pointer, value) in [
        ("/payload/items/0/extra", json!(1)),
        ("/payload/items/0/issue/payload/extra", json!(1)),
        ("/payload/items/0/issue/type", json!("later_record")),
        (
            "/payload/items/0/issue/payload/reason",
            json!("later_reason"),
        ),
        ("/payload/items/0/issue/payload/state", json!("later_state")),
        (
            "/payload/items/0/issue/payload/receipt",
            json!("later_receipt"),
        ),
    ] {
        let mut wire = issue(notice.clone());
        let (parent, field) = pointer.rsplit_once('/').unwrap();
        wire.pointer_mut(parent).unwrap()[field] = value;
        assert!(
            serde_json::from_value::<LanesReply>(wire).is_err(),
            "{pointer}"
        );
    }
    let query = json!({"type": "list_lane_record_issues", "payload": {"thread": "thread-1"}});
    let decoded: LanesQuery = serde_json::from_value(query.clone()).unwrap();
    assert!(decoded.validate(&WireLimits::default()).is_ok());
    let mut extra = query;
    extra["payload"]["lane_id"] = json!("lane-1");
    assert!(serde_json::from_value::<LanesQuery>(extra).is_err());
}

#[test]
fn lane_record_issues_are_bounded() {
    use workbench_protocol::limits::MAX_PAGE_SIZE;
    use workbench_protocol::namespaces::LanesReply;
    use workbench_protocol::namespaces::lanes::{
        MAX_LANE_NOTICE_KIND_BYTES, MAX_LANE_WITHDRAWAL_REASON_BYTES,
    };
    let valid = |items: Vec<Value>| {
        serde_json::from_value::<LanesReply>(json!({"type": "lane_record_issues", "payload": {
            "items": items, "snapshot_revision": "3"}}))
        .unwrap()
        .validate(&WireLimits::default())
        .is_ok()
    };
    let notice = |kind: &str| {
        json!({"issue": {"type": "notice", "payload": {
            "kind": kind, "reason": "unreadable", "state": "unknown", "receipt": "not_received"}}})
    };
    let unreachable = |reason: &str| {
        json!({"issue": {"type": "instructions_withdrawn", "payload": {
            "withdrawn_instructions": 1, "cause": "update_earlier_management",
            "change_revision": "2", "recorded_at": "5",
            "notice": {"type": "unreachable", "payload": {"reason": reason}}}}})
    };
    assert!(valid(vec![notice(&"k".repeat(MAX_LANE_NOTICE_KIND_BYTES))]));
    for kind in [
        "",
        "Ready",
        "a-b",
        "two\nlines",
        &"k".repeat(MAX_LANE_NOTICE_KIND_BYTES + 1),
    ] {
        assert!(!valid(vec![notice(kind)]), "{kind:?}");
    }
    assert!(valid(vec![unreachable(
        &"r".repeat(MAX_LANE_WITHDRAWAL_REASON_BYTES)
    )]));
    assert!(!valid(vec![unreachable(
        &"r".repeat(MAX_LANE_WITHDRAWAL_REASON_BYTES + 1)
    )]));
    let many = |count: u32| (0..count).map(|_| notice("ready")).collect::<Vec<_>>();
    assert!(valid(many(MAX_PAGE_SIZE)));
    assert!(!valid(many(MAX_PAGE_SIZE + 1)));
}

#[test]
fn a_management_result_may_omit_the_withdrawal_count() {
    use workbench_protocol::lane_management::LaneManagementResult;
    let without = json!({
        "operation_id": "op", "lane_id": "lane-1", "thread_id": "thread-1",
        "lead_thread_id": null, "policy": "detached", "management_revision": "2",
        "detached_since_management_revision": "2", "family_topology_revision": "1",
        "changed": true, "replayed": false, "projection_pending": false
    });
    let result: LaneManagementResult = serde_json::from_value(without.clone()).unwrap();
    assert_eq!(result.withdrawn_instructions, None);
    assert_eq!(serde_json::to_value(&result).unwrap(), without);

    let mut with = without;
    with["withdrawn_instructions"] = json!(3);
    let result: LaneManagementResult = serde_json::from_value(with.clone()).unwrap();
    assert_eq!(result.withdrawn_instructions, Some(3));
    assert_eq!(serde_json::to_value(&result).unwrap(), with);
}
