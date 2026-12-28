//! Real-account probe for Sign in with ChatGPT. Every test here is `#[ignore]`: it talks to the
//! live authorization server and the live API, and the first one needs a person in a browser.
//!
//! Never run in CI. The one-command probe is `siwc_live_all` (login, models, tool round trip, refresh, Codex CLI
//! usage, sign-out, stopping at the first failed step and printing diagnostics). Single steps can also be run, in order:
//!
//! ```text
//! export SIWC_LIVE_DIR=$HOME/.cache/evorch-siwc-live        # holds the token store; delete it afterwards
//! cargo test -p providers --test account_suite -- --ignored --nocapture --test-threads=1 siwc_live_1_login
//! ```
//!
//! Output is `[PASS]`/`[FAIL]`/`[OBSERVED-ACCEPTED|REFUSED]`/`[INFO]` lines (an OBSERVED line never
//! fails the probe). Tokens, ID tokens, authorization codes, PKCE verifiers, client ids, e-mail
//! addresses, account or subject ids, response bodies' string values and model output are never
//! printed: the bearer token stays inside [`SiwcAccess`], and JSON is printed as a shape (keys and
//! scalar types) with strings redacted. The one exception is the sign-in URL line (marked "do NOT
//! paste"): it holds one-time values, so leave it out of reports.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use providers::provider::codex::siwc::{
    AUTHORIZATION_CODE_FORM_KEYS, CodexAgentHostId, CodexRecord, LoginCallback, LoginOutcome,
    LoopbackServer, RevokeStatus, SIWC_AUTH_BASE_URL, SIWC_CALLBACK_PORTS,
    SIWC_REGISTRATION_CLIENT_ID, SIWC_RESOURCE, SiwcAccess, SiwcAccount, SiwcConfig, SiwcError,
};
use sandbox::credential::{CredentialStore, FileCredentialStore, Secret};
use serde_json::{Value, json};

const KEY: &str = "siwc-live";
const ORIGINATOR: &str = "evorch";

fn dir() -> PathBuf {
    std::env::var_os("SIWC_LIVE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("evorch-siwc-live"))
}

fn store() -> Arc<dyn CredentialStore> {
    Arc::new(FileCredentialStore::open(dir().join("store")).expect("SIWC_LIVE_DIR is writable"))
}

fn account() -> SiwcAccount {
    account_on(store())
}

fn account_on(store: Arc<dyn CredentialStore>) -> SiwcAccount {
    SiwcAccount::new(
        store,
        KEY,
        SiwcConfig::new(SIWC_AUTH_BASE_URL).with_lock_dir(dir().join("locks")),
    )
    .expect("account")
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .user_agent(format!("evorch/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap()
}

static FAILED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn pass(ok: bool, what: &str) {
    if !ok {
        FAILED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    println!("[{}] {what}", if ok { "PASS" } else { "FAIL" });
}

/// An observation that decides nothing by itself (a variant that may legitimately be refused).
fn observe(ok: bool, what: &str) {
    println!(
        "[{}] {what}",
        if ok {
            "OBSERVED-ACCEPTED"
        } else {
            "OBSERVED-REFUSED"
        }
    );
}

fn info(what: impl AsRef<str>) {
    println!("[INFO] {}", what.as_ref());
}

fn shape(value: &Value) -> Value {
    match value {
        Value::String(text) => json!(format!("<string:{}>", text.len())),
        Value::Array(items) => Value::Array(items.iter().take(3).map(shape).collect()),
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), shape(v))).collect())
        }
        other => other.clone(),
    }
}

fn request_id(response: &reqwest::Response) -> String {
    ["x-request-id", "openai-request-id"]
        .iter()
        .find_map(|name| response.headers().get(*name))
        .and_then(|value| value.to_str().ok())
        .unwrap_or("-")
        .to_owned()
}

async fn access(account: &SiwcAccount) -> SiwcAccess {
    account
        .authorize()
        .await
        .expect("sign in first: siwc_live_1_login")
}

/// Step 1. Registration or re-authentication in the browser (L1, L2). When the issuer refuses
/// the code exchange, the OAuth error is shown and one more authorize is started with the
/// client id the callback issued (the documented recovery for `invalid_grant`).
async fn step1_login() {
    let account = account();
    let host_id = CodexAgentHostId::load_or_create(&dir().join("codex-agent-host-id")).unwrap();
    let mut issued: Option<String> = None;
    let mut basis = None;
    for attempt in 1..=2 {
        let server =
            LoopbackServer::bind_ports(&SIWC_CALLBACK_PORTS).expect("port 1455 or 1457 is free");
        let request = match (&issued, &basis) {
            (Some(client_id), Some(basis)) => account.restart_login(
                basis,
                Some(client_id),
                host_id.as_str(),
                &server.redirect_uri(),
            ),
            _ => {
                account
                    .begin_login(host_id.as_str(), &server.redirect_uri())
                    .await
            }
        }
        .unwrap();
        basis.get_or_insert_with(|| request.basis());
        info(format!(
            "attempt {attempt}: re-authentication of a stored registration: {}; an issued client id is retained: {}",
            request.is_reauthentication(),
            issued.is_some()
        ));
        println!(
            "OPEN THIS URL IN A BROWSER ON THIS MACHINE (no credential or personal data, but it holds this sign-in's one-time state and nonce: do NOT paste this line into a report):\n{}\n",
            request.authorize_url()
        );
        let callback = loop {
            match server
                .wait_for_callback(&request, Duration::from_secs(600))
                .await
            {
                Ok(callback) => break callback,
                Err(providers::provider::codex::siwc::SiwcError::CallbackRejected) => {
                    info("ignored a request that was not the callback");
                }
                Err(error) => panic!("no callback: {error}"),
            }
        };
        let callback_client = match &callback {
            LoginCallback::Code { client_id, .. } => Some(client_id.clone()),
            LoginCallback::Declined => None,
        };
        info(format!(
            "callback client_id: {}",
            match &callback_client {
                None => "(denied, no code)".to_owned(),
                Some(None) => "(absent)".to_owned(),
                Some(Some(id)) if id == SIWC_REGISTRATION_CLIENT_ID => {
                    "the registration placeholder, not an issued id".to_owned()
                }
                Some(Some(id)) => format!("an issued id (length {})", id.len()),
            }
        ));
        match account.complete_login(request, callback).await {
            Ok(LoginOutcome::Ready {
                expires_at,
                newly_granted_plan_scope,
                ..
            }) => {
                pass(
                    true,
                    "L1 sign-in verified (ID token RS256, nonce, aud, iss) and stored",
                );
                info(format!(
                    "access token expires_at={expires_at}; newly_granted_plan_scope={newly_granted_plan_scope}"
                ));
                break;
            }
            Ok(LoginOutcome::PlanUsageNotAllowed) => {
                pass(
                    false,
                    "L1 token response did NOT include chatgpt.tokens.use.direct (PlanUsageNotAllowed)",
                );
                break;
            }
            Err(error) => {
                pass(false, &format!("L1 sign-in failed: {error}"));
                if let SiwcError::Token {
                    status,
                    code,
                    description,
                    request_id,
                } = &error
                {
                    info(format!(
                        "token endpoint: HTTP {status}, error={}, error_description={}, request_id={}",
                        code.as_deref().unwrap_or("-"),
                        description.as_deref().unwrap_or("-"),
                        request_id.as_deref().unwrap_or("-")
                    ));
                    info(format!(
                        "exchange form keys sent: {AUTHORIZATION_CODE_FORM_KEYS:?} (values hidden); client_id kind: {}",
                        match &callback_client {
                            Some(Some(id)) if id != SIWC_REGISTRATION_CLIENT_ID =>
                                "the issued id from the callback",
                            Some(None) => "the stored registration",
                            _ => "other",
                        }
                    ));
                    if code.as_deref() == Some("invalid_grant")
                        && issued.is_none()
                        && let Some(Some(id)) = callback_client
                        && id != SIWC_REGISTRATION_CLIENT_ID
                    {
                        info(
                            "invalid_grant: discarding that code and authorizing again with the issued client id (sign in once more in the browser)",
                        );
                        issued = Some(id);
                        continue;
                    }
                }
                break;
            }
        }
    }
    if let CodexRecord::Some(record) = account.read_record().await.unwrap() {
        let scopes = record
            .tokens
            .as_ref()
            .map(|t| t.scopes.clone())
            .unwrap_or_default();
        info(format!("granted scopes: {scopes:?}"));
        info(format!(
            "registration kept for re-authentication: client_id_len={}",
            record.client_id.len()
        ));
    }
    info(
        "L2: run this step AGAIN now. Note by eye whether the browser showed an account chooser only (expected) or a consent screen.",
    );
}

/// Step 2. The model catalog (L3).
async fn step2_models() {
    let account = account();
    let token = access(&account).await;
    let response = http()
        .get(format!("{SIWC_RESOURCE}/models"))
        .bearer_auth(token.bearer())
        .header("originator", ORIGINATOR)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let rid = request_id(&response);
    let body: Value = response.json().await.unwrap_or(Value::Null);
    pass(
        status.is_success(),
        &format!("L3 GET /v1/models -> {status} (request {rid})"),
    );
    let models = body
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    info(format!("models[] length={}", models.len()));
    for model in &models {
        let keys: Vec<&String> = model
            .as_object()
            .map(|o| o.keys().collect())
            .unwrap_or_default();
        info(format!(
            "slug={} visibility={} display_name_present={} fields={keys:?}",
            model.get("slug").and_then(Value::as_str).unwrap_or("?"),
            model
                .get("visibility")
                .and_then(Value::as_str)
                .unwrap_or("(absent)"),
            model.get("display_name").is_some(),
        ));
    }
    if let Some(first) = models.first() {
        info(format!("shape of the first model: {}", shape(first)));
    }
    info("Pick a model for the next step: export SIWC_LIVE_MODEL=<slug>");
}

fn probe_function() -> Value {
    json!({
        "type": "function",
        "name": "probe_echo",
        "description": "Echoes the text it is given. Call it exactly once.",
        "parameters": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
    })
}

fn developer() -> Value {
    json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "You are a test harness. Follow the user's instruction literally."}]})
}

fn user() -> Value {
    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Call probe_echo once with text \"ping\". After you get its result, reply with the single word DONE."}]})
}

#[derive(Clone, Copy)]
enum Shape {
    Namespace,
    Flat,
    AdditionalTools,
}

fn body(shape: Shape, model: &str, input: Vec<Value>) -> Value {
    let namespace = json!([{"type": "namespace", "name": "functions", "description": "", "tools": [probe_function()]}]);
    let mut input = input;
    let mut body = json!({
        "model": model,
        "stream": true,
        "store": false,
        "tool_choice": "auto",
        "parallel_tool_calls": false,
        "include": ["reasoning.encrypted_content"],
    });
    match shape {
        Shape::Namespace => body["tools"] = namespace,
        Shape::Flat => body["tools"] = json!([probe_function()]),
        Shape::AdditionalTools => {
            input.insert(
                0,
                json!({"type": "additional_tools", "role": "developer", "tools": namespace}),
            );
            body["tool_choice"] = json!("auto");
        }
    }
    body["input"] = Value::Array(input);
    body
}

struct Turn {
    status: u16,
    request_id: String,
    items: Vec<Value>,
    completed: bool,
    error: Option<String>,
    text_len: usize,
}

async fn turn(token: &SiwcAccess, body: Value) -> Turn {
    let response = http()
        .post(format!("{SIWC_RESOURCE}/responses"))
        .bearer_auth(token.bearer())
        .header("originator", ORIGINATOR)
        .header("accept", "text/event-stream")
        .header("x-client-request-id", uuid_like())
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let request_id = request_id(&response);
    let mut out = Turn {
        status,
        request_id,
        items: vec![],
        completed: false,
        error: None,
        text_len: 0,
    };
    if status != 200 {
        let text = response.text().await.unwrap_or_default();
        out.error = Some(describe_error(
            &serde_json::from_str(&text).unwrap_or(Value::Null),
        ));
        return out;
    }
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else { break };
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(end) = buffer.find("\n\n") {
            let event: String = buffer.drain(..end + 2).collect();
            let Some(data) = event.lines().find_map(|l| l.strip_prefix("data:")) else {
                continue;
            };
            let Ok(json) = serde_json::from_str::<Value>(data.trim()) else {
                continue;
            };
            match json["type"].as_str().unwrap_or("") {
                "response.output_item.done" => {
                    let item = json["item"].clone();
                    if item["type"] == "message" {
                        out.text_len += item["content"].as_array().map_or(0, |c| {
                            c.iter()
                                .filter_map(|p| p["text"].as_str())
                                .map(str::len)
                                .sum()
                        });
                    }
                    out.items.push(item);
                }
                "response.completed" => out.completed = true,
                "response.failed" | "error" => {
                    out.error = Some(describe_error(&json));
                }
                _ => {}
            }
        }
    }
    out
}

fn describe_error(json: &Value) -> String {
    let error = json
        .get("error")
        .or_else(|| json.pointer("/response/error"))
        .unwrap_or(json);
    let pick = |key: &str| {
        error
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("-")
            .chars()
            .take(120)
            .collect::<String>()
    };
    format!(
        "code={} param={} type={} detail_present={}",
        pick("code"),
        pick("param"),
        pick("type"),
        json.get("detail").is_some()
    )
}

fn uuid_like() -> String {
    format!("{:032x}", rand_u128())
}

fn rand_u128() -> u128 {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).unwrap();
    u128::from_be_bytes(bytes)
}

fn describe_items(items: &[Value]) -> String {
    items
        .iter()
        .map(|item| {
            let keys: Vec<&String> = item
                .as_object()
                .map(|o| o.keys().collect())
                .unwrap_or_default();
            format!(
                "{}{{namespace={}, keys={keys:?}}}",
                item["type"].as_str().unwrap_or("?"),
                item.get("namespace")
                    .map_or("(absent)".to_owned(), |n| n.to_string())
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

async fn model(token: &SiwcAccess) -> String {
    if let Ok(model) = std::env::var("SIWC_LIVE_MODEL") {
        return model;
    }
    let body: Value = http()
        .get(format!("{SIWC_RESOURCE}/models"))
        .bearer_auth(token.bearer())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap_or(Value::Null);
    body["models"]
        .as_array()
        .and_then(|models| {
            models
                .iter()
                .find(|m| m["visibility"].as_str().is_none_or(|v| v == "list"))
        })
        .and_then(|m| m["slug"].as_str())
        .expect("set SIWC_LIVE_MODEL")
        .to_owned()
}

/// Step 3. Tool call -> result -> next response, in each tool container (L4, L5, L7).
async fn step3_tool_roundtrip() {
    let account = account();
    let token = access(&account).await;
    let model = model(&token).await;
    info(format!("model={model}"));

    let mut round_trip_works = false;
    for (name, shape_kind) in [
        ("namespace container (planned default)", Shape::Namespace),
        (
            "additional_tools item (Lite form, no internal header)",
            Shape::AdditionalTools,
        ),
        (
            "flat function tools (control; expected to be refused)",
            Shape::Flat,
        ),
    ] {
        let first = turn(&token, body(shape_kind, &model, vec![developer(), user()])).await;
        let call = first
            .items
            .iter()
            .find(|i| i["type"] == "function_call")
            .cloned();
        observe(
            first.status == 200 && first.completed && call.is_some(),
            &format!(
                "{name}: turn 1 -> HTTP {} request {} completed={} error={:?}; items: {}",
                first.status,
                first.request_id,
                first.completed,
                first.error,
                describe_items(&first.items)
            ),
        );
        let Some(call) = call else { continue };
        info(format!(
            "  call item namespace field: {}",
            call.get("namespace")
                .map_or("(absent)".into(), ToString::to_string)
        ));

        for (label, mutate) in [
            ("as received (observation only)", 0),
            ("namespace removed (the form evorch resends)", 1),
            ("namespace \"functions\" set", 2),
        ] {
            let mut input = vec![developer(), user()];
            for item in &first.items {
                let mut item = item.clone();
                if item["type"] == "function_call" {
                    match mutate {
                        1 => {
                            item.as_object_mut().unwrap().remove("namespace");
                        }
                        2 => {
                            item["namespace"] = json!("functions");
                        }
                        _ => {}
                    }
                }
                input.push(item);
            }
            input.push(json!({"type": "function_call_output", "call_id": call["call_id"], "output": "ping-result"}));
            let second = turn(&token, body(shape_kind, &model, input)).await;
            let works = second.status == 200 && second.completed && second.text_len > 0;
            if works && mutate == 1 && !matches!(shape_kind, Shape::Flat) {
                round_trip_works = true;
            }
            observe(
                works,
                &format!(
                    "{name}: turn 2, call resent {label} -> HTTP {} request {} completed={} text_len={} error={:?}",
                    second.status,
                    second.request_id,
                    second.completed,
                    second.text_len,
                    second.error
                ),
            );
        }
    }
    keyword_schema_observation(&token, &model).await;
    pass(
        round_trip_works,
        "L4/L5 at least one supported container (namespace or additional_tools) completes call -> result -> next response with the call resent the way evorch resends it (no namespace field)",
    );
}

/// The ordinary form sends each tool's schema as it is. Observes whether the backend accepts the
/// keywords a strict checker may not implement (`uniqueItems`, `if`/`then`/`else`, `not`, `oneOf`)
/// in a `functions` namespace. Never a failure: a refusal is a finding for the pre-merge decision.
async fn keyword_schema_observation(token: &SiwcAccess, model: &str) {
    let schema = json!({
        "type": "object",
        "properties": {
            "text": {"type": "string"},
            "tags": {"type": "array", "items": {"type": "string"}, "uniqueItems": true},
            "mode": {"oneOf": [{"type": "string", "enum": ["a"]}, {"type": "integer"}]}
        },
        "required": ["text"],
        "if": {"properties": {"mode": {"const": "a"}}, "required": ["mode"]},
        "then": {"required": ["tags"]},
        "else": {"not": {"required": ["tags"]}},
    });
    for (label, keyword_schema) in [
        ("uniqueItems + if/then/else + not + oneOf together", schema),
        (
            "uniqueItems only",
            json!({"type": "object", "properties": {"tags": {"type": "array", "items": {"type": "string"}, "uniqueItems": true}, "text": {"type": "string"}}, "required": ["text"]}),
        ),
        (
            "oneOf only",
            json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"], "oneOf": [{"required": ["text"]}, {"required": ["tags"]}]}),
        ),
        (
            "if/then/else only",
            json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"], "if": {"required": ["text"]}, "then": {"properties": {"text": {"minLength": 1}}}}),
        ),
        (
            "not only",
            json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"], "not": {"required": ["forbidden"]}}),
        ),
    ] {
        let mut request = body(Shape::Namespace, model, vec![developer(), user()]);
        request["tools"][0]["tools"][0]["parameters"] = keyword_schema;
        let turn = turn(token, request).await;
        observe(
            turn.status == 200 && turn.completed,
            &format!(
                "ordinary form, schema with {label} -> HTTP {} request {} completed={} error={:?}",
                turn.status, turn.request_id, turn.completed, turn.error
            ),
        );
    }
}

/// Step 7. The plan usage numbers (L9): read with the Codex CLI's own login (not the Sign in with
/// ChatGPT token, which the usage endpoint does not answer), through the product's quota client.
/// Read-only: nothing is refreshed or written. "unavailable" is a legitimate, non-failing outcome
/// (no CLI login, or its token expired); the output is a status and a shape, never a value that
/// identifies the account.
async fn step7_cli_usage() {
    use providers::provider::codex::quota::{CodexQuotaClient, QuotaConfig};
    let config = QuotaConfig::default();
    info(format!(
        "Codex CLI auth file present: {}",
        config
            .cli_auth_path
            .as_ref()
            .is_some_and(|path| path.is_file())
    ));
    let mut client = CodexQuotaClient::new(config).expect("quota client");
    match client.fetch_quota().await {
        Ok(snapshot) => {
            let quota = snapshot.quota;
            observe(
                true,
                "L9 wham/usage with the Codex CLI login -> numbers available",
            );
            info(format!(
                "windows: primary={} secondary={} code_review={} plan_present={}",
                quota.primary.is_some(),
                quota.secondary.is_some(),
                quota.code_review.is_some(),
                quota.plan.is_some()
            ));
            for (name, window) in [("primary", &quota.primary), ("secondary", &quota.secondary)] {
                if let Some(window) = window {
                    info(format!(
                        "{name}: window {} used {:.0}%",
                        window.duration_label(),
                        window.used_percent
                    ));
                }
            }
        }
        Err(error) => {
            observe(
                false,
                "L9 wham/usage with the Codex CLI login -> unavailable",
            );
            info(format!(
                "reason: {error} (the product shows `Usage numbers unavailable`)"
            ));
        }
    }
}

/// Step 5. Forced refresh and rotation (L8). Rewrites only `expires_at` of the stored record.
async fn step5_refresh() {
    let store = store();
    let account = account_on(Arc::clone(&store));
    let before = access(&account).await;
    let raw = store.get(KEY).unwrap().expect("stored");
    let mut record: Value = serde_json::from_str(raw.expose()).unwrap();
    let refresh_before = record["tokens"]["refresh_token"]
        .as_str()
        .unwrap()
        .to_owned();
    record["tokens"]["expires_at"] = json!(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 10
    );
    store.set(KEY, &Secret::from(record.to_string())).unwrap();

    let after = account.authorize().await;
    match after {
        Ok(after) => {
            let stored: Value =
                serde_json::from_str(store.get(KEY).unwrap().unwrap().expose()).unwrap();
            let refresh_after = stored["tokens"]["refresh_token"].as_str().unwrap();
            pass(
                after.bearer() != before.bearer(),
                "L8 refresh returned a different access token",
            );
            info(format!(
                "refresh token rotated: {}",
                refresh_after != refresh_before
            ));
            info(format!("new expires_at={}", after.expires_at()));
        }
        Err(error) => pass(false, &format!("L8 refresh failed: {error}")),
    }
}

/// Step 6. Sign-out: revoke and registration kept (L8). Run last: it revokes the session.
async fn step6_sign_out() {
    let account = account();
    let outcome = account.sign_out().await.unwrap();
    pass(
        outcome.revoke == RevokeStatus::Confirmed,
        &format!("L8 revoke status: {:?}", outcome.revoke),
    );
    let record = account.read_record().await.unwrap();
    pass(
        matches!(record, CodexRecord::Some(ref r) if r.tokens.is_none()),
        "registration is kept without a session",
    );
    pass(
        account.authorize().await.is_err(),
        "authorize() now asks for a sign-in",
    );
}

/// Runs one step and stops the whole probe when a check in it failed.
async fn run_step(name: &str, step: impl std::future::Future<Output = ()>) {
    println!("\n===== {name} =====");
    let before = FAILED.load(std::sync::atomic::Ordering::SeqCst);
    step.await;
    if FAILED.load(std::sync::atomic::Ordering::SeqCst) > before {
        println!("\n[STOPPED] {name} failed; later steps were not run. Send the lines above.");
        panic!("{name} failed");
    }
}

/// Steps in one run: login, models, tool round trip, refresh, usage numbers (Codex CLI login), sign-out.
/// Stops at the first step with a `[FAIL]` and prints its diagnostics.
#[tokio::test]
#[ignore = "needs a person and a real ChatGPT account; revokes the session at the end"]
async fn siwc_live_all() {
    run_step("1 login", step1_login()).await;
    run_step("2 models", step2_models()).await;
    run_step("3 tool round trip", step3_tool_roundtrip()).await;
    run_step("5 refresh", step5_refresh()).await;
    run_step("7 CLI usage", step7_cli_usage()).await;
    run_step("6 sign-out", step6_sign_out()).await;
    println!("\n[DONE] all steps passed");
}

#[tokio::test]
#[ignore = "needs a person and a real ChatGPT account"]
async fn siwc_live_1_login() {
    run_step("1 login", step1_login()).await;
}

#[tokio::test]
#[ignore = "needs a signed-in account (siwc_live_1_login)"]
async fn siwc_live_2_models() {
    run_step("2 models", step2_models()).await;
}

#[tokio::test]
#[ignore = "needs a signed-in account (siwc_live_1_login)"]
async fn siwc_live_3_tool_roundtrip() {
    run_step("3 tool round trip", step3_tool_roundtrip()).await;
}

#[tokio::test]
#[ignore = "reads the Codex CLI login if present; needs no evorch sign-in"]
async fn siwc_live_7_cli_usage() {
    run_step("7 CLI usage", step7_cli_usage()).await;
}

#[tokio::test]
#[ignore = "needs a signed-in account (siwc_live_1_login)"]
async fn siwc_live_5_refresh() {
    run_step("5 refresh", step5_refresh()).await;
}

#[tokio::test]
#[ignore = "revokes the stored session; run last"]
async fn siwc_live_6_sign_out() {
    run_step("6 sign-out", step6_sign_out()).await;
}
