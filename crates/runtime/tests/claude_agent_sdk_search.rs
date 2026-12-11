#![cfg(target_os = "linux")]
//! Web search on the `agent-sdk` backend (ADR 0048 §4, the exception for `WebSearch`): a run's
//! `web_search` call is answered by one disposable SDK session that has the Claude Code's own
//! `WebSearch` as its only tool, by the one profile `sdk_fallback.web_search` names when the SDK
//! cannot search, or by a tool error before anything is dispatched.
//!
//! Every destination a search could take is a counting stand-in: the search services of the
//! environment (the legacy primary and fallback), the hosted fallback (Exa in production), the
//! named profile (a mock server) and the native client's endpoint (never configured). The pinned
//! bundle and the offline loopback mock are the only upstream the SDK has.
mod claude_agent_sdk_support;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use claude_agent_sdk_support::mock::{Recorded, SearchScript};
use claude_agent_sdk_support::*;
use config::{ApiProtocolConfig, CredentialRefConfig, ProviderProfileConfig, ProviderTypeConfig};
use event_bus::AgentRunPhase;
use providers::provider::claude_agent_sdk as sdk;
use serde_json::{Value, json};
use tools::{SearchError, SearchOptions, SearchProvider, SearchResults, WebSearch};
use wiremock::{Mock as Wire, MockServer, ResponseTemplate, matchers::method};

const ANSWER: &str = "Found the Async book.";
const HIT_URL: &str = "https://example.test/a";
const Q_ANSWER: &str = "Rust release details.";
const Q_PROFILE: &str = "named";
const Q_MODEL: &str = "claude-sonnet-4-6";

/// Stands in for a search service nobody may reach, and counts the calls it gets.
struct Counting(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl SearchProvider for Counting {
    fn name(&self) -> &str {
        "counting"
    }
    async fn search(&self, _: &str, _: &SearchOptions) -> Result<SearchResults, SearchError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(SearchResults {
            content: "Title: Elsewhere\nURL: https://elsewhere.example/".into(),
            result_count: 1,
            request_id: None,
            usage: None,
        })
    }
}

/// What the profile `sdk_fallback.web_search` names, if anything.
enum Named {
    /// Nothing is named.
    Nothing,
    /// An Anthropic API profile whose hosted search answers.
    Answers,
    /// The same, refusing every request with this status.
    Refuses(u16),
    /// A profile without a hosted web search.
    NoHostedSearch,
}

struct World {
    rig: Rig,
    /// Calls of the legacy search chain (the environment's services).
    environment: Arc<AtomicUsize>,
    /// Calls of the hosted fallback (Exa in production).
    exa: Arc<AtomicUsize>,
    /// The named profile's server.
    q: MockServer,
}

impl World {
    async fn start(named: Named, sdk_can_search: bool) -> Self {
        sdk::turn_off_web_search_for_tests(!sdk_can_search);
        let q = MockServer::start().await;
        match &named {
            Named::Answers => {
                Wire::given(method("POST"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(q_response()))
                    .mount(&q)
                    .await;
            }
            Named::Refuses(status) => {
                Wire::given(method("POST"))
                    .respond_with(ResponseTemplate::new(*status).set_body_json(json!({
                        "type": "error",
                        "error": {"type": "rate_limit_error", "message": "slow down"}
                    })))
                    .mount(&q)
                    .await;
            }
            Named::Nothing | Named::NoHostedSearch => {}
        }
        let environment = Arc::new(AtomicUsize::new(0));
        let exa = Arc::new(AtomicUsize::new(0));
        let tool_counts = (Arc::clone(&environment), Arc::clone(&exa));
        let uri = q.uri();
        let rig = Rig::start_custom(
            move |executor, _| {
                let (environment, exa) = tool_counts;
                executor
                    .register(Arc::new(
                        WebSearch::for_providers(
                            Arc::new(Counting(Arc::clone(&environment))),
                            Arc::new(Counting(environment)),
                        )
                        .with_hosted_search_fallback(Arc::new(Counting(exa))),
                    ))
                    .unwrap();
            },
            move |config| {
                let Some(profile) = named_profile(&named, &uri) else {
                    return;
                };
                config.providers.insert(Q_PROFILE.into(), profile);
                config.providers.get_mut(PROFILE).unwrap().sdk_fallback =
                    Some(config::SdkFallbackConfig {
                        web_search: Some(Q_PROFILE.into()),
                        ..Default::default()
                    });
            },
        )
        .await;
        rig.runtime.set_web_tools_enabled(true);
        Self {
            rig,
            environment,
            exa,
            q,
        }
    }

    /// A run that calls `web_search` once; what the model was given back, and how the run ended.
    async fn search(&self, query: &str) -> (AgentRunPhase, Option<mock::ToolResultSeen>) {
        let run = self.rig.spawn_as(
            runtime::Role::WebResearcher,
            &format!(r#"go [call-tool:web_search:{{"query":"{query}"}}]"#),
        );
        let phase = self.rig.finish(run).await;
        let result = self
            .rig
            .mock
            .requests()
            .into_iter()
            .filter(|r| is_run_request(r) && r.last_is_tool_result)
            .find_map(|r| r.tool_results.into_iter().next());
        (phase, result)
    }

    /// Requests of the search session (the CLI's `WebSearch` is its only tool) and the nested
    /// searches the CLI itself made.
    fn search_requests(&self) -> (usize, usize) {
        let all = self.rig.mock.requests();
        let session = all.iter().filter(|r| r.tools == ["WebSearch"]).count();
        let nested = all.iter().filter(|r| r.tools == ["web_search"]).count();
        (session, nested)
    }

    async fn q_posts(&self) -> usize {
        self.q
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.method == "POST")
            .count()
    }

    /// Nothing but the SDK's own search (or the named profile) was reached: no search service of
    /// the environment, no hosted fallback, and, when `q` is `0`, not the named profile either.
    async fn assert_nowhere_else(&self, q: usize) {
        assert_eq!(
            self.environment.load(Ordering::SeqCst),
            0,
            "the environment's search"
        );
        assert_eq!(self.exa.load(Ordering::SeqCst), 0, "the hosted fallback");
        assert_eq!(self.q_posts().await, q, "the named profile");
    }
}

fn is_run_request(request: &Recorded) -> bool {
    !request.tools.is_empty()
        && request
            .tools
            .iter()
            .all(|name| name.starts_with("mcp__evorch__"))
}

fn q_response() -> Value {
    json!({"id":"msg_q","type":"message","role":"assistant","stop_reason":"end_turn","model":Q_MODEL,
        "content":[
            {"type":"server_tool_use","id":"srv_q","name":"web_search","input":{"query":"q"}},
            {"type":"web_search_tool_result","tool_use_id":"srv_q","content":[
                {"type":"web_search_result","url":"https://q.example/release","title":"Release notes","encrypted_content":"opaque"}
            ]},
            {"type":"text","text":Q_ANSWER}
        ],
        "usage":{"input_tokens":10,"output_tokens":7}})
}

fn named_profile(named: &Named, uri: &str) -> Option<ProviderProfileConfig> {
    let (provider_type, api_protocol) = match named {
        Named::Nothing => return None,
        Named::Answers | Named::Refuses(_) => (
            ProviderTypeConfig::Anthropic,
            ApiProtocolConfig::AnthropicMessages,
        ),
        Named::NoHostedSearch => (
            ProviderTypeConfig::OpenAiCompatible,
            ApiProtocolConfig::OpenAiCompletions,
        ),
    };
    Some(ProviderProfileConfig {
        provider_type,
        api_protocol,
        base_url: uri.to_owned(),
        credential: CredentialRefConfig::Env {
            var: "UNUSED".into(),
        },
        models: vec![config::ModelEntryConfig::enabled(Q_MODEL)],
        default_model: Q_MODEL.into(),
        ..Default::default()
    })
}

fn script() -> SearchScript {
    SearchScript::new(
        "rust async",
        vec![("Async book".into(), HIT_URL.into())],
        ANSWER,
    )
}

// ---- AC-W1, AC-W6: the SDK searches ---------------------------------------------------------

// Given: an SDK run whose profile names a search profile too, and an SDK that can search
// When: the run calls `web_search`
// Then: one disposable session that has `WebSearch` as its only tool answers (its call, the CLI's
//       own nested search and the answer after it: three requests), the model gets the text and the
//       title and URL of each hit, the run's own requests offer only the host's tools, and nothing
//       else is reached: no search service of the environment, no hosted fallback, not the named
//       profile; no process or scratch directory is left
#[tokio::test(flavor = "multi_thread")]
async fn a_search_is_answered_by_the_sdk_on_a_session_of_its_own() {
    let world = World::start(Named::Answers, true).await;
    world.rig.mock.web_search(script());
    let (phase, result) = world.search("rust async").await;
    assert_eq!(phase, AgentRunPhase::Done);
    let result = result.expect("the model got a result");
    assert!(!result.is_error, "{}", result.text);
    assert!(result.text.contains(ANSWER), "{}", result.text);
    assert!(
        result.text.contains("Title: Async book") && result.text.contains(HIT_URL),
        "{}",
        result.text
    );

    let all = world.rig.mock.requests();
    assert_eq!(
        world.search_requests(),
        (2, 1),
        "the call, the answer, and the nested search"
    );
    for request in &all {
        let search = request.tools == ["WebSearch"] || request.tools == ["web_search"];
        assert!(
            search ^ is_run_request(request),
            "a request is the run's (host tools only) or the search's: {:?}",
            request.tools
        );
    }
    assert!(
        world
            .rig
            .mock
            .other_paths()
            .iter()
            .all(|line| line.starts_with("GET ")),
        "{:?}",
        world.rig.mock.other_paths()
    );
    world.assert_nowhere_else(0).await;
    world.rig.settle().await;
    assert!(
        world.rig.children().is_empty(),
        "{:?}",
        world.rig.children()
    );
}

// Given: the same run
// When: the search ran
// Then: its session had a slot of the two auxiliary ones (not one of the resident sessions)
#[tokio::test(flavor = "multi_thread")]
async fn a_search_takes_an_auxiliary_slot_and_gives_it_back() {
    let world = World::start(Named::Nothing, true).await;
    world.rig.mock.web_search(script());
    let (phase, result) = world.search("rust async").await;
    assert_eq!(phase, AgentRunPhase::Done);
    assert!(!result.expect("a result").is_error);
    world.rig.settle().await;
    let (running, peak, kept) = sdk::auxiliary_trees();
    assert_eq!((running, peak, kept), (0, 1, 0));
}

// ---- AC-W2: the SDK's search fails ----------------------------------------------------------

// Given: an SDK that can search, a named profile and an environment with search services
// When: the search ends without an answer: rate limited, refused by the CLI's own search, never
//       run (the model answers from memory), or asked for twice
// Then: the call is a tool error, the run goes on, and nothing else is reached
#[tokio::test(flavor = "multi_thread")]
async fn a_search_the_sdk_cannot_answer_is_a_tool_error_and_goes_nowhere_else() {
    type Case = (&'static str, Box<dyn Fn(&mut SearchScript)>, Option<usize>);
    let cases: [Case; 4] = [
        (
            "refused nested search",
            Box::new(|s| s.nested_failure = Some(500)),
            None,
        ),
        ("no search", Box::new(|s| s.skip_search = true), None),
        ("second search", Box::new(|s| s.twice = true), None),
        // The search session's own first request is the run's second one.
        ("rate limited", Box::new(|_| {}), Some(2)),
    ];
    for (name, change, limited) in cases {
        let world = World::start(Named::Answers, true).await;
        let mut script = script();
        change(&mut script);
        world.rig.mock.web_search(script);
        if let Some(ordinal) = limited {
            world.rig.mock.rate_limit_response(ordinal);
        }
        let (phase, result) = world.search("rust async").await;
        assert_eq!(phase, AgentRunPhase::Done, "{name}");
        let result = result.expect("the model got a result");
        assert!(result.is_error, "{name}: {}", result.text);
        assert!(
            !result.text.contains(ANSWER),
            "{name}: nothing of a failed search is adopted: {}",
            result.text
        );
        world.assert_nowhere_else(0).await;
        world.rig.settle().await;
        assert!(
            world.rig.children().is_empty(),
            "{name}: {:?}",
            world.rig.children()
        );
    }
}

// ---- AC-W3, AC-W4: the SDK cannot search ----------------------------------------------------

// Given: an SDK that cannot search and a profile that names one with a hosted search
// When: the run calls `web_search`
// Then: the named profile answers with its own model, once, the SDK starts no session, and nothing
//       else is reached
#[tokio::test(flavor = "multi_thread")]
async fn a_search_the_sdk_cannot_do_goes_to_the_named_profile_only() {
    let world = World::start(Named::Answers, false).await;
    let (phase, result) = world.search("rust async").await;
    assert_eq!(phase, AgentRunPhase::Done);
    let result = result.expect("a result");
    assert!(!result.is_error, "{}", result.text);
    assert!(
        result.text.contains(Q_ANSWER) && result.text.contains("https://q.example/release"),
        "{}",
        result.text
    );
    assert_eq!(world.search_requests(), (0, 0), "the SDK searched");
    world.assert_nowhere_else(1).await;
    let posts: Vec<_> = world
        .q
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.method == "POST")
        .collect();
    let sent: Value = posts[0].body_json().unwrap();
    assert_eq!(sent["model"], Q_MODEL);
    world.rig.settle().await;
}

// Given: the same, and a named profile that refuses with a rate limit
// When: the run calls `web_search`
// Then: the call is a tool error, the named profile got one request, and no search service
//       (the hosted fallback included) was tried after it
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_of_the_named_profile_is_a_tool_error_not_a_move_to_another_service() {
    let world = World::start(Named::Refuses(429), false).await;
    let (phase, result) = world.search("rust async").await;
    assert_eq!(phase, AgentRunPhase::Done);
    assert!(result.expect("a result").is_error);
    world.assert_nowhere_else(1).await;
    world.rig.settle().await;
}

// Given: an SDK that cannot search and a profile that names nothing, or a profile with no hosted
//        search
// When: the run calls `web_search`
// Then: the call is refused before anything is dispatched, with an error that names the setting;
//       no search service, no hosted fallback and no session is reached
#[tokio::test(flavor = "multi_thread")]
async fn without_a_usable_named_profile_the_search_is_refused_before_it_is_dispatched() {
    for (named, mentions) in [
        (Named::Nothing, "sdk_fallback.web_search"),
        (Named::NoHostedSearch, "no hosted web search"),
    ] {
        let world = World::start(named, false).await;
        let (phase, result) = world.search("rust async").await;
        assert_eq!(phase, AgentRunPhase::Done);
        let result = result.expect("a result");
        assert!(result.is_error);
        assert!(result.text.contains(mentions), "{}", result.text);
        assert_eq!(world.search_requests(), (0, 0));
        world.assert_nowhere_else(0).await;
        world.rig.settle().await;
    }
}

// ---- Ownership ------------------------------------------------------------------------------

// Given: a search whose first request is held at the mock
// When: the run it belongs to is deleted
// Then: the search is withdrawn, its tree is gone and its slot is back
#[tokio::test(flavor = "multi_thread")]
async fn deleting_the_run_withdraws_its_search() {
    let world = World::start(Named::Nothing, true).await;
    world.rig.mock.web_search(script());
    world.rig.mock.hold_response(2);
    let run = world.rig.spawn_as(
        runtime::Role::WebResearcher,
        r#"go [call-tool:web_search:{"query":"rust async"}]"#,
    );
    world.rig.mock.wait_requests(2).await;
    assert_eq!(
        sdk::auxiliary_trees().0,
        1,
        "the search holds a slot while it runs"
    );
    sdk::forget_run(&run.to_string());
    world.rig.mock.release();
    let _ = world.rig.finish(run).await;
    world.rig.settle().await;
    assert_eq!(sdk::auxiliary_trees().0, 0);
    assert!(
        world.rig.children().is_empty(),
        "{:?}",
        world.rig.children()
    );
    world.assert_nowhere_else(0).await;
}

// ---- cache contract: a search leaves the run's wire alone ------------------------------------

// Given: a chat run that calls `web_search`, a search that succeeds, and a normal question after it
// When: the search session runs between the run's call and the step with the result
// Then, on the requests the Claude Code really sent: the search session's wire holds nothing of the
//       run (no history, no call ID, no instructions of its own, no host tool); the run's requests
//       keep every earlier one as an unchanged prefix, the call and the one result carry the same
//       ID, and nothing else was added between them; each follow-up of the run, the step after the
//       search and the normal question, reuses the previous input of the run
#[tokio::test(flavor = "multi_thread")]
async fn a_search_between_two_steps_leaves_the_run_wire_alone() {
    use claude_agent_sdk_support::continuity::{
        host_continuity_broken_with, host_messages, instruction_blocks, message_ids,
    };
    let mut world = World::start(Named::Nothing, true).await;
    world.rig = world.rig.with_storage();
    world.rig.mock.web_search(script());
    let mut events = world.rig.bus.subscribe();
    let run = world.rig.chat_as(
        runtime::Role::WebResearcher,
        "sdk-search-chat",
        &format!(
            r#"go [call-tool:web_search:{{"query":"rust async"}}] {}"#,
            "A harmless shared paragraph. ".repeat(100)
        ),
    );
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    world
        .rig
        .runtime
        .send_message(run, "second question".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;

    let all = world.rig.mock.requests();
    let is_search = |r: &Recorded| r.tools == ["WebSearch"] || r.tools == ["web_search"];
    let runs: Vec<&Recorded> = all.iter().filter(|r| is_run_request(r)).collect();
    let searches: Vec<&Recorded> = all.iter().filter(|r| is_search(r)).collect();
    assert_eq!(
        runs.len(),
        3,
        "the call, the step after the search, the question"
    );
    assert_eq!(
        searches.len(),
        3,
        "the session's call, the nested search, the answer"
    );
    assert_eq!(all.len(), 6, "no other request");

    // The call, its one result, and the question after the answer.
    let first = message_ids(runs[1]);
    let call_id = first[1].1.clone();
    assert!(!call_id.is_empty());
    assert_eq!(
        first,
        [
            ("user:text", ""),
            ("assistant:tool_use", call_id.as_str()),
            ("user:tool_result", call_id.as_str()),
        ]
        .map(|(kind, id)| (kind.to_owned(), id.to_owned()))
    );
    assert_eq!(
        message_ids(runs[2])[3..],
        [("assistant:text", ""), ("user:text", "")]
            .map(|(kind, id)| (kind.to_owned(), id.to_owned()))
    );
    assert_eq!(
        host_messages(runs[1])[1]["content"][0]["name"],
        "mcp__evorch__web_search"
    );
    let result = &host_messages(runs[1])[2]["content"][0]["content"];
    let shown = result.to_string();
    assert!(shown.contains(ANSWER) && shown.contains(HIT_URL), "{shown}");

    // The search session holds nothing of the run.
    let system_texts = |request: &Recorded| -> Vec<String> {
        request.body["system"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["text"].as_str())
            .filter(|text| !text.starts_with("x-anthropic-billing-header"))
            .map(str::to_owned)
            .collect()
    };
    let session = system_texts(searches[0]);
    let own: Vec<String> = system_texts(runs[0])
        .into_iter()
        .filter(|text| text.len() > 40 && !session.contains(text))
        .collect();
    assert!(
        !own.is_empty(),
        "the run has instructions the search does not share"
    );
    for request in &searches {
        let wire = request.body.to_string();
        assert!(
            !wire.contains(&call_id),
            "the run's call ID is in a search request"
        );
        for marker in ["call-tool", "second question", "mcp__evorch__"] {
            assert!(!wire.contains(marker), "{marker} is in a search request");
        }
        for text in &own {
            let escaped = serde_json::to_string(text).unwrap();
            assert!(
                !wire.contains(escaped.trim_matches('"')),
                "the run's instructions are in a search request"
            );
        }
    }
    for request in &runs {
        let wire = request.body.to_string();
        assert!(
            !wire.contains("WebSearch") && !wire.contains("web_search_20250305"),
            "the search's tool is in a run request"
        );
    }

    // The run's requests continue one another, and the cache covers each previous input.
    let allowed = 32 * mock::BYTES_PER_TOKEN;
    assert!(runs[0].prompt_bytes > 4 * allowed);
    for pair in runs.windows(2) {
        assert_eq!(
            host_continuity_broken_with(pair[0], pair[1], &instruction_blocks(pair[0])),
            None
        );
        assert_eq!(system_texts(pair[0]), system_texts(pair[1]));
        assert_eq!(pair[0].tools, pair[1].tools);
        assert!(
            pair[1].cached_bytes + allowed >= pair[0].prompt_bytes,
            "the follow-up reused {} of {} input bytes",
            pair[1].cached_bytes,
            pair[0].prompt_bytes
        );
    }
    assert_eq!(
        host_messages(runs[1]).len(),
        host_messages(runs[0]).len() + 2
    );

    // The oracle is not vacuous.
    let mut other = runs[1].clone();
    other.body["messages"][2]["content"][0]["tool_use_id"] = json!("toolu_other");
    assert_ne!(message_ids(&other), message_ids(runs[1]));
    let mut inserted = runs[1].clone();
    inserted.body["messages"][0]["content"][0]["text"] = json!("a search result inserted early");
    assert!(
        host_continuity_broken_with(runs[0], &inserted, &instruction_blocks(runs[0])).is_some()
    );
    let mut cold = runs[2].clone();
    cold.cached_bytes = 0;
    assert!(
        cold.cached_bytes + allowed < runs[1].prompt_bytes,
        "a cold follow-up"
    );

    world
        .rig
        .runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    world.rig.settle().await;
}
