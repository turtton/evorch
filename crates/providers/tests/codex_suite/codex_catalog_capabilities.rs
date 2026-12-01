//! What a Codex catalog says about service tiers, Daybreak programs, display names and
//! efforts, as the settings read path sees it (`list_model_catalog`), and that reading it
//! again never changes what a client already sends.
#[path = "../support/codex.rs"]
mod codex_support;
#[allow(dead_code)]
#[path = "../support/codex_contract.rs"]
mod contract_support;
#[allow(dead_code)]
#[path = "../support/mod.rs"]
mod support;

use codex_support::{client, request};
use contract_support::seeded_store;
use providers::{
    CatalogSupport, CodexModelInfo, DaybreakProgram, ProviderAuth, ProviderClient, ServiceTier,
    account_daybreak_support, list_codex_models_with_cache,
};
use serde_json::{Value, json};
use support::{fixture, sse_response};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use CatalogSupport::{Supported, Unknown, Unsupported};

async fn fetch(models: Value) -> Vec<CodexModelInfo> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "models": models })))
        .mount(&server)
        .await;
    list_codex_models_with_cache(
        &providers::CodexCatalogCache::new(),
        &server.uri(),
        &ProviderAuth::new("token"),
        "account",
    )
    .await
    .expect("catalog")
}

fn speed(model: &CodexModelInfo) -> (CatalogSupport, CatalogSupport) {
    (
        model.service_tier_support(providers::SERVICE_TIER_PRIORITY),
        model.service_tier_support(providers::SERVICE_TIER_ULTRAFAST),
    )
}

fn programs(model: &CodexModelInfo) -> (CatalogSupport, CatalogSupport) {
    (
        model.daybreak_support(DaybreakProgram::Blue),
        model.daybreak_support(DaybreakProgram::Red),
    )
}

#[tokio::test]
async fn service_tiers_are_judged_by_the_listed_ids_only() {
    let models = fetch(json!([
        {"slug": "priority-only", "service_tiers": [{"id": "priority", "name": "Fast"}]},
        {"slug": "ultrafast", "service_tiers": [{"id": "priority"}, {"id": "ultrafast"}]},
        {"slug": "other-tier", "service_tiers": [{"id": "flex"}]},
        {"slug": "empty", "service_tiers": []},
        {"slug": "legacy-fast-only", "additional_speed_tiers": ["fast"]},
        {"slug": "missing"},
        {"slug": "null", "service_tiers": null},
        {"slug": "not-a-list", "service_tiers": "priority"},
        {"slug": "partly-readable", "service_tiers": [{"id": "priority"}, 3]},
        {"slug": "partly-readable-without", "service_tiers": [{"id": "flex"}, {}]},
    ]))
    .await;
    let view: Vec<_> = models.iter().map(speed).collect();
    assert_eq!(
        view,
        [
            (Supported, Unsupported),
            (Supported, Supported),
            (Unsupported, Unsupported),
            (Unsupported, Unsupported),
            (Unknown, Unknown),
            (Unknown, Unknown),
            (Unknown, Unknown),
            (Unknown, Unknown),
            (Supported, Unknown),
            (Unknown, Unknown),
        ]
    );
}

#[tokio::test]
async fn daybreak_programs_are_judged_per_value_by_the_cyber_list() {
    let models = fetch(json!([
        {"slug": "blue", "available_access_programs": {"cyber": ["standard", "daybreak_blue"]}},
        {"slug": "red", "available_access_programs": {"cyber": ["daybreak_red"]}},
        {"slug": "both", "available_access_programs": {"cyber": ["daybreak_blue", "daybreak_red", "future"]}},
        {"slug": "standard-only", "available_access_programs": {"cyber": ["standard"]}},
        {"slug": "only-future", "available_access_programs": {"cyber": ["future"]}},
        {"slug": "empty", "available_access_programs": {"cyber": []}},
        {"slug": "missing"},
        {"slug": "null", "available_access_programs": null},
        {"slug": "no-cyber", "available_access_programs": {}},
        {"slug": "not-a-list", "available_access_programs": {"cyber": "daybreak_blue"}},
        {"slug": "partly-readable", "available_access_programs": {"cyber": ["daybreak_blue", 7]}},
        {"slug": "partly-readable-without", "available_access_programs": {"cyber": ["standard", 7]}},
    ]))
    .await;
    let view: Vec<_> = models.iter().map(programs).collect();
    assert_eq!(
        view,
        [
            (Supported, Unsupported),
            (Unsupported, Supported),
            (Supported, Supported),
            (Unsupported, Unsupported),
            (Unsupported, Unsupported),
            (Unknown, Unknown),
            (Unknown, Unknown),
            (Unknown, Unknown),
            (Unknown, Unknown),
            (Unknown, Unknown),
            (Supported, Unknown),
            (Unknown, Unknown),
        ],
        "an empty or unreadable list proves nothing; the model name is never consulted"
    );
}

#[tokio::test]
async fn display_names_are_trimmed_and_unusable_ones_dropped() {
    let models = fetch(json!([
        {"slug": "named", "display_name": "  GPT-6 Sol "},
        {"slug": "blank", "display_name": "   "},
        {"slug": "wrong-type", "display_name": 5},
        {"slug": "absent"},
    ]))
    .await;
    let names: Vec<_> = models.iter().map(|m| m.display_name.as_deref()).collect();
    assert_eq!(names, [Some("GPT-6 Sol"), None, None, None]);
}

#[tokio::test]
async fn the_account_counts_every_model_of_the_catalog_per_program() {
    let blue_somewhere = fetch(json!([
        {"slug": "a", "available_access_programs": {"cyber": ["standard"]}},
        {"slug": "hidden", "visibility": "hide", "available_access_programs": {"cyber": ["daybreak_blue"]}},
        {"slug": "b"},
    ]))
    .await;
    assert_eq!(
        account_daybreak_support(&blue_somewhere, DaybreakProgram::Blue),
        Supported,
        "one advertisement anywhere, a hidden model included, makes it available"
    );
    assert_eq!(
        account_daybreak_support(&blue_somewhere, DaybreakProgram::Red),
        Unknown,
        "a model without a list keeps the account from being called not offered"
    );

    let none_offered = fetch(json!([
        {"slug": "a", "available_access_programs": {"cyber": ["standard"]}},
        {"slug": "b", "available_access_programs": {"cyber": ["standard", "future"]}},
    ]))
    .await;
    for program in [DaybreakProgram::Blue, DaybreakProgram::Red] {
        assert_eq!(
            account_daybreak_support(&none_offered, program),
            Unsupported
        );
    }

    let red_only = fetch(json!([
        {"slug": "a", "available_access_programs": {"cyber": ["daybreak_red"]}},
    ]))
    .await;
    assert_eq!(
        (
            account_daybreak_support(&red_only, DaybreakProgram::Blue),
            account_daybreak_support(&red_only, DaybreakProgram::Red)
        ),
        (Unsupported, Supported),
        "Blue and Red are separate"
    );

    for silent in [
        json!([]),
        json!([{"slug": "a"}]),
        json!([{"slug": "a", "available_access_programs": {"cyber": []}}]),
        json!([{"slug": "a", "available_access_programs": {"cyber": ["standard", 1]}}]),
    ] {
        let models = fetch(silent).await;
        assert_eq!(
            account_daybreak_support(&models, DaybreakProgram::Blue),
            Unknown
        );
    }
}

fn catalog_with(model_extra: Value) -> Value {
    let mut model = json!({"slug": "gpt-5.1-codex"});
    model
        .as_object_mut()
        .unwrap()
        .extend(model_extra.as_object().unwrap().clone());
    json!({ "models": [model] })
}

async fn mount_catalog(server: &MockServer, body: Value) {
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/codex/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

fn catalog_reads(requests: &[wiremock::Request]) -> usize {
    requests
        .iter()
        .filter(|request| request.method == wiremock::http::Method::GET)
        .count()
}

#[tokio::test]
async fn a_failed_catalog_read_surfaces_as_an_error_not_as_a_refusal() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500).set_body_string("private detail"))
        .mount(&server)
        .await;
    let error = client(&server, seeded_store())
        .list_model_catalog(&ProviderAuth::new(""))
        .await
        .unwrap_err();
    assert!(
        !error.to_string().contains("private detail"),
        "the remote body is not carried: {error}"
    );
}

async fn mount_success(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/backend-api/codex/responses"))
        .respond_with(sse_response(&fixture("codex", "responses_success.sse")))
        .mount(server)
        .await;
}

async fn sent_bodies(server: &MockServer) -> Vec<Value> {
    codex_support::response_requests(server)
        .await
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

#[tokio::test]
async fn reading_the_catalog_again_does_not_change_what_a_running_client_sends() {
    // A client whose first request fixed its wire snapshot from a catalog without priority.
    let server = MockServer::start().await;
    mount_catalog(&server, catalog_with(json!({"service_tiers": []}))).await;
    mount_success(&server).await;
    let running = client(&server, seeded_store());
    let mut asked = request();
    asked.service_tier = Some(ServiceTier::Priority);
    let standard = request();
    running
        .send(&ProviderAuth::new(""), &standard)
        .await
        .expect("first request");
    let first = sent_bodies(&server).await;
    assert!(
        running
            .attribute_refusal(&ProviderAuth::new(""), &asked)
            .await
            .unwrap()
            .is_some(),
        "a list that was read completely without priority rules fast out"
    );

    // The settings side reads the catalog through its own client after the backend started
    // to advertise priority and a program.
    mount_catalog(
        &server,
        catalog_with(json!({
            "service_tiers": [{"id": "priority"}],
            "available_access_programs": {"cyber": ["daybreak_blue"]}
        })),
    )
    .await;
    mount_success(&server).await;
    let listed = client(&server, seeded_store())
        .list_model_catalog(&ProviderAuth::new(""))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        speed(&listed[0]).0,
        Supported,
        "the new read sees the change"
    );
    assert_eq!(programs(&listed[0]).0, Supported);
    let again = running
        .list_model_catalog(&ProviderAuth::new(""))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        speed(&again[0]).0,
        Unsupported,
        "the running client keeps the snapshot it sent with"
    );

    assert!(
        running
            .attribute_refusal(&ProviderAuth::new(""), &asked)
            .await
            .unwrap()
            .is_some(),
        "the refusal is judged from the fixed snapshot, not the re-read"
    );

    // The running client sends the same shape as before.
    running
        .send(&ProviderAuth::new(""), &standard)
        .await
        .expect("second request");
    let second = sent_bodies(&server).await;
    assert_eq!((first.len(), second.len()), (1, 1));
    for body in first.iter().chain(&second) {
        assert!(body.get("service_tier").is_none(), "{body}");
        assert!(body.get("access_programs").is_none(), "{body}");
    }
}

#[tokio::test]
async fn concurrent_reads_through_one_cache_make_one_catalog_request() {
    let server = MockServer::start().await;
    mount_catalog(&server, catalog_with(json!({}))).await;
    let cache = std::sync::Arc::new(providers::CodexCatalogCache::new());
    let read = || {
        let cache = cache.clone();
        let base = format!("{}/backend-api/codex", server.uri());
        async move {
            list_codex_models_with_cache(&cache, &base, &ProviderAuth::new("token"), "account")
                .await
        }
    };
    let (a, b, c) = tokio::join!(read(), read(), read());
    assert!(a.is_ok() && b.is_ok() && c.is_ok());
    assert_eq!(
        catalog_reads(&server.received_requests().await.unwrap()),
        1,
        "in-flight reads join"
    );
}

#[tokio::test]
async fn blank_advertisements_are_unreadable_not_a_refusal() {
    let models = fetch(json!([
        {"slug": "blank-tier", "service_tiers": [{"id": ""}]},
        {"slug": "spaced-tier", "service_tiers": [{"id": "  "}, {"id": "priority"}]},
        {"slug": "unknown-tier", "service_tiers": [{"id": "future"}]},
        {"slug": "blank-cyber", "available_access_programs": {"cyber": [" "]}},
        {"slug": "empty-string-cyber", "available_access_programs": {"cyber": ["", "daybreak_blue"]}},
        {"slug": "unknown-cyber", "available_access_programs": {"cyber": ["future"]}},
    ]))
    .await;
    let view: Vec<_> = models.iter().map(|m| (speed(m), programs(m))).collect();
    assert_eq!(
        view,
        [
            ((Unknown, Unknown), (Unknown, Unknown)),
            ((Supported, Unknown), (Unknown, Unknown)),
            ((Unsupported, Unsupported), (Unknown, Unknown)),
            ((Unknown, Unknown), (Unknown, Unknown)),
            ((Unknown, Unknown), (Supported, Unknown)),
            ((Unknown, Unknown), (Unsupported, Unsupported)),
        ],
        "a blank entry proves nothing; a real empty list and a real unknown id still do"
    );
    assert_eq!(
        account_daybreak_support(&models[3..4], DaybreakProgram::Blue),
        Unknown,
        "a blank list is no ground for \"not offered\" on the account"
    );
}

#[tokio::test]
async fn text_for_a_screen_never_holds_the_credential_the_catalog_was_read_with() {
    // Built at run time from parts: a value shaped like a real key never sits in the source.
    let bearer = ["synthetic", "bearer", "3f9c1e"].join("-");
    let account = ["synthetic", "account", "71d2"].join("-");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "models": [
            {"slug": "echo", "display_name": format!("Echo {bearer}"),
             "default_reasoning_level": bearer,
             "supported_reasoning_levels": [
                {"effort": "low"}, {"effort": account}, bearer, "high"
             ]},
            {"slug": "plain", "display_name": "Plain", "default_reasoning_level": "low"},
        ]})))
        .mount(&server)
        .await;
    let models = list_codex_models_with_cache(
        &providers::CodexCatalogCache::new(),
        &server.uri(),
        &ProviderAuth::new(bearer.clone()),
        &account,
    )
    .await
    .expect("catalog");
    let echo = &models[0];
    assert_eq!(echo.display_name, None);
    assert_eq!(echo.display_default_reasoning_level, None);
    assert_eq!(echo.display_reasoning_levels, ["low", "high"]);
    assert_eq!(
        echo.capabilities.supported_reasoning_levels,
        ["low", account.as_str(), bearer.as_str(), "high"],
        "what a request is shaped by is not rewritten"
    );
    assert_eq!(
        echo.capabilities.default_reasoning_level.as_deref(),
        Some(bearer.as_str())
    );
    assert_eq!(models[1].display_name.as_deref(), Some("Plain"));
    assert_eq!(
        models[1].display_default_reasoning_level.as_deref(),
        Some("low")
    );
}
