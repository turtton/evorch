//! Blocking, one-request-per-connection HTTP transport for scripted completions.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};

use crate::ScriptedResponse;

mod prompt_cache;

use prompt_cache::PromptCache;

const CODEX_BASE_PATH: &str = "/codex/v1";

/// A parsed request, retained even when the response queue is exhausted.
#[derive(Clone, Debug)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub authorization: Option<String>,
    /// The `x-client-request-id` header, new for every HTTP request.
    pub client_request_id: Option<String>,
    /// The `originator` header.
    pub originator: Option<String>,
    /// The `session-id` header, which carries the run's cache affinity value.
    pub session_id: Option<String>,
    /// The `thread-id` header, which carries the run's cache affinity value.
    pub thread_id: Option<String>,
    /// Names of headers the Codex client sent before it moved to Sign in with ChatGPT
    /// (`chatgpt-account-id`, `version`, the Lite internal header).
    /// A request that carries any of them is a regression.
    pub legacy_codex_headers: Vec<String>,
    /// The legacy `OpenAI-Beta` header value, which Codex CLI 0.166.0 does not send.
    pub openai_beta: Option<String>,
    pub body: Value,
    pub stream: bool,
}

/// Holds a scripted response until the test explicitly releases it.
/// Arrival notifications are sent after the HTTP request has been recorded,
/// before any response bytes are written. Release the gate before dropping the
/// mock server, including on assertion failure, so its worker threads can join.
#[derive(Clone, Debug)]
pub struct ResponseGate {
    arrived: mpsc::Sender<()>,
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl ResponseGate {
    /// Creates a gate and a receiver reporting each response waiting at it.
    pub fn new() -> (Self, mpsc::Receiver<()>) {
        let (arrived, arrivals) = mpsc::channel();
        (
            Self {
                arrived,
                released: Arc::new((Mutex::new(false), Condvar::new())),
            },
            arrivals,
        )
    }

    /// Releases all current and future responses sharing this gate.
    pub fn release(&self) {
        let (released, changed) = &*self.released;
        *released.lock().unwrap_or_else(|error| error.into_inner()) = true;
        changed.notify_all();
    }

    pub(crate) fn wait(&self) {
        let _ = self.arrived.send(());
        let (released, changed) = &*self.released;
        let released = released.lock().unwrap_or_else(|error| error.into_inner());
        drop(
            changed
                .wait_while(released, |released| !*released)
                .unwrap_or_else(|error| error.into_inner()),
        );
    }
}

/// Controls SSE writes, not TCP packet or client read boundaries.
#[derive(Clone, Debug, Default)]
pub enum WriteMode {
    WholeBody,
    #[default]
    FramePerWrite,
    /// Pause after the first frame until the test releases the remaining response.
    GatedAfterFirst(Arc<Mutex<std::sync::mpsc::Receiver<()>>>),
}

/// An HTTP failure the fixture answers a Responses request with instead of a script.
#[derive(Clone, Debug)]
pub struct HttpFailure {
    /// Status code with its reason phrase, e.g. `"503 Service Unavailable"`.
    pub status: &'static str,
    /// Extra response headers as `(name, value)`.
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

/// Responses requests to let through, then to reject (`401 Unauthorized` unless `failure` is set).
#[derive(Clone, Default)]
struct UnauthorizedPlan {
    skip: usize,
    reject: usize,
    failure: Option<HttpFailure>,
}

/// A local OpenAI-compatible fixture serving SSE or JSON from the same scripts.
pub struct StreamingMockOpenAi {
    base_url: String,
    address: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    scripts: Arc<Mutex<VecDeque<ScriptedResponse>>>,
    oauth_token: Arc<Mutex<Option<Value>>>,
    unauthorized: Arc<Mutex<UnauthorizedPlan>>,
    /// Entries of the Codex catalog (`GET {codex base}/models`), by model slug.
    codex_models: Arc<Mutex<Vec<Value>>>,
    shutdown: Arc<AtomicBool>,
    prompt_cache: Option<Arc<Mutex<PromptCache>>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl RecordedRequest {
    /// Whether the Responses body carries its tools as an `additional_tools` input item (the
    /// Responses Lite shape) instead of a top-level `tools` namespace.
    pub fn uses_additional_tools(&self) -> bool {
        self.body["input"]
            .as_array()
            .is_some_and(|input| input.iter().any(|item| item["type"] == "additional_tools"))
    }
}

impl StreamingMockOpenAi {
    /// Starts a fixture with each SSE frame written and flushed individually.
    ///
    /// # Panics
    /// Panics if the OS cannot create the listener or accept thread.
    pub fn spawn(responses: Vec<ScriptedResponse>) -> Self {
        Self::spawn_with(responses, WriteMode::default())
    }

    /// Starts a fixture with deterministic prefix-cache usage in JSON and SSE.
    ///
    /// `/v1/chat/completions`, `/v1/responses` and the Codex backend's
    /// `{codex base}/responses` participate; the latter two are answered as
    /// Responses SSE with the usage in `response.completed`.
    /// One UTF-8 byte of canonical request settings and messages (Responses:
    /// `instructions`/`tools` settings and `input` items) is one synthetic
    /// token. The longest input prefix among the last 64 requests with the same
    /// model and `prompt_cache_key` is reported as cached. `stream` and
    /// `stream_options` do not affect this prefix. Scripted completion usage is
    /// preserved; scripted prompt usage is replaced.
    ///
    /// This fixture detects prompt-history mutations. It does not predict real
    /// tokenization, provider cache TTL/routing/block sizes, or billing.
    ///
    /// # Panics
    /// Panics if the OS cannot create the listener or accept thread.
    pub fn spawn_with_prompt_cache(responses: Vec<ScriptedResponse>) -> Self {
        Self::spawn_internal(
            responses,
            WriteMode::default(),
            vec!["mock-model".to_owned()],
            true,
        )
    }

    /// Like [`Self::spawn_with_prompt_cache`], listing `models` instead of `mock-model`.
    ///
    /// # Panics
    /// Panics if the OS cannot create the listener or accept thread.
    pub fn spawn_with_prompt_cache_models(
        responses: Vec<ScriptedResponse>,
        models: Vec<String>,
    ) -> Self {
        Self::spawn_internal(responses, WriteMode::default(), models, true)
    }

    /// Starts a fixture with the selected SSE write strategy.
    ///
    /// # Panics
    /// Panics if the OS cannot create the listener or accept thread. This
    /// test-fixture constructor returns `Self`, so setup failures are fatal.
    pub fn spawn_with(responses: Vec<ScriptedResponse>, mode: WriteMode) -> Self {
        Self::spawn_with_models(responses, mode, vec!["mock-model".to_owned()])
    }

    /// Starts a fixture serving the given model IDs in order, independently of scripts.
    ///
    /// # Panics
    /// Panics if the OS cannot create the listener or accept thread.
    pub fn spawn_with_models(
        responses: Vec<ScriptedResponse>,
        mode: WriteMode,
        models: Vec<String>,
    ) -> Self {
        Self::spawn_internal(responses, mode, models, false)
    }

    fn spawn_internal(
        responses: Vec<ScriptedResponse>,
        mode: WriteMode,
        models: Vec<String>,
        simulate_prompt_cache: bool,
    ) -> Self {
        let prompt_cache =
            simulate_prompt_cache.then(|| Arc::new(Mutex::new(PromptCache::default())));
        let evictable_cache = prompt_cache.clone();
        let models: Vec<_> = models
            .into_iter()
            .map(|id| {
                (
                    json!({"id": id, "object": "model", "created": 0, "owned_by": "mock-openai"}),
                    json!({"slug": id}),
                )
            })
            .collect();
        let (models, codex_models): (Vec<_>, Vec<_>) = models.into_iter().unzip();
        let models = json!({"object": "list", "data": models});
        let codex_models = Arc::new(Mutex::new(codex_models));
        let listener = TcpListener::bind("127.0.0.1:0")
            .unwrap_or_else(|error| panic!("mock_openai bind failed: {error}"));
        let address = listener
            .local_addr()
            .unwrap_or_else(|error| panic!("mock_openai local address failed: {error}"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let scripts = Arc::new(Mutex::new(VecDeque::from(responses)));
        let oauth_token = Arc::new(Mutex::new(None));
        let unauthorized = Arc::new(Mutex::new(UnauthorizedPlan::default()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let recorded = Arc::clone(&requests);
        let queued = Arc::clone(&scripts);
        let token = Arc::clone(&oauth_token);
        let rejecting = Arc::clone(&unauthorized);
        let stopping = Arc::clone(&shutdown);
        let served_codex_models = Arc::clone(&codex_models);
        let accept_thread = thread::spawn(move || {
            let mut connections = Vec::new();
            while !stopping.load(Ordering::SeqCst) {
                let accepted = listener.accept();
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                let (mut stream, _) = match accepted {
                    Ok(connection) => connection,
                    Err(error) => {
                        eprintln!("mock_openai accept failed: error={error}");
                        break;
                    }
                };
                let recorded = Arc::clone(&recorded);
                let queued = Arc::clone(&queued);
                let token = Arc::clone(&token);
                let rejecting = Arc::clone(&rejecting);
                let models = models.clone();
                let codex_models = Arc::clone(&served_codex_models);
                let mode = mode.clone();
                let prompt_cache = prompt_cache.clone();
                connections.push(thread::spawn(move || {
                let result = (|| -> io::Result<()> {
                    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
                    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
                    let request = read_request(&mut stream)?;
                    let responses_api = request.method == "POST"
                        && (request.path == "/v1/responses"
                            || request.path == format!("{CODEX_BASE_PATH}/responses"));
                    // The Responses API answers with SSE regardless of the request flag.
                    let streaming = request.stream || responses_api;
                    let listed_path = request.path.split('?').next();
                    let listing_models =
                        request.method == "GET" && listed_path == Some("/v1/models");
                    let listing_codex_models = request.method == "GET"
                        && listed_path == Some(&format!("{CODEX_BASE_PATH}/models"));
                    let refreshing_token = request.method == "POST"
                        && listed_path.is_some_and(|path| path.ends_with("/oauth/token"));
                    let prompt = (prompt_cache.is_some()
                        && request.method == "POST"
                        && (request.path == "/v1/chat/completions" || responses_api))
                        .then(|| request.body.clone());
                    // Poison recovery retains fixture evidence instead of panicking again.
                    let request_index = {
                        let mut recorded = recorded.lock().unwrap_or_else(|e| e.into_inner());
                        let index = recorded.len();
                        recorded.push(request);
                        index
                    };
                    if listing_models {
                        return write_json(&mut stream, "200 OK", &models);
                    }
                    if listing_codex_models {
                        let models = codex_models.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        return write_json(&mut stream, "200 OK", &json!({"models": models}));
                    }
                    if refreshing_token {
                        let token = token.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        return match token {
                            Some(token) => write_json(&mut stream, "200 OK", &token),
                            None => write_json(
                                &mut stream,
                                "401 Unauthorized",
                                &json!({"error": "unscripted token refresh"}),
                            ),
                        };
                    }
                    let rejection = if responses_api {
                        let mut plan = rejecting.lock().unwrap_or_else(|e| e.into_inner());
                        if plan.skip > 0 {
                            plan.skip -= 1;
                            None
                        } else if plan.reject > 0 {
                            plan.reject -= 1;
                            Some(plan.failure.clone())
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(failure) = rejection {
                        return match failure {
                            Some(failure) => write_failure(&mut stream, &failure),
                            None => write_json(
                                &mut stream,
                                "401 Unauthorized",
                                &json!({"error": {"message": "scripted rejection", "type": "mock_openai"}}),
                            ),
                        };
                    }
                    let response = queued.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
                    let response = response.map(|response| {
                        if let (Some(cache), Some(prompt)) = (&prompt_cache, &prompt) {
                            let (input_tokens, cached_tokens) = cache
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .observe(prompt);
                            response.with_prompt_cache_usage(input_tokens, cached_tokens)
                        } else {
                            response
                        }
                    });
                    if let Some(response) = &response {
                        if let Some(gate) = &response.gate { gate.wait(); }
                        thread::sleep(response.delay);
                    }
                    match response {
                        Some(response) if responses_api => {
                            write_sse(&mut stream, &response.responses_frames(), mode)
                        }
                        Some(response) if streaming => {
                            write_sse(&mut stream, &response.frames(), mode)
                        }
                        Some(response) => {
                            write_json(&mut stream, "200 OK", &response.to_non_streaming_json())
                        }
                        None => {
                            let message = {
                                let recorded = recorded.lock().unwrap_or_else(|e| e.into_inner());
                                // Use this connection's request, not the last arrival overall.
                                let request = &recorded[request_index];
                                let field = if responses_api { "input" } else { "messages" };
                                let tail = request.body.get(field).and_then(|input| {
                                    input.as_array().map_or(Some(input), |items| items.last())
                                });
                                tail.map_or_else(
                                    || "unscripted request".to_owned(),
                                    |tail| format!("unscripted request; last input: {tail}"),
                                )
                            };
                            // Log before writing: the client may already have disconnected.
                            eprintln!("mock_openai: {message}");
                            write_json(
                                &mut stream,
                                "500 Internal Server Error",
                                &json!({"error": {"message": message, "type": "mock_openai"}}),
                            )
                        }
                    }
                })();
                if let Err(error) = result {
                    eprintln!("mock_openai request failed: error={error}");
                }
                }));
            }
            for connection in connections {
                let _ = connection.join();
            }
        });
        Self {
            base_url: format!("http://{address}/v1"),
            address,
            requests,
            scripts,
            oauth_token,
            unauthorized,
            codex_models,
            shutdown,
            accept_thread: Some(accept_thread),
            prompt_cache: evictable_cache,
        }
    }

    /// Merges `capabilities` (the catalog's `ModelInfo` capability fields, such as
    /// `use_responses_lite` or `default_reasoning_level`) into the Codex catalog entry of
    /// `slug`, adding the entry when the model is not listed yet. Call before the client
    /// first reads the catalog.
    #[must_use]
    pub fn with_codex_model_capabilities(self, slug: &str, capabilities: Value) -> Self {
        self.set_codex_model_capabilities(slug, capabilities);
        self
    }

    /// Updates the served catalog without replacing the server or its prompt-cache state.
    pub fn set_codex_model_capabilities(&self, slug: &str, capabilities: Value) {
        {
            let mut models = self.codex_models.lock().unwrap_or_else(|e| e.into_inner());
            let index = models
                .iter()
                .position(|entry| entry["slug"] == slug)
                .unwrap_or_else(|| {
                    models.push(json!({"slug": slug}));
                    models.len() - 1
                });
            if let (Some(entry), Some(fields)) =
                (models[index].as_object_mut(), capabilities.as_object())
            {
                entry.extend(fields.clone());
            }
        }
    }

    /// Forgets every prompt the simulated cache holds, as a provider's cache expiring would.
    ///
    /// Only entries built from requests this fixture actually received are removed; no token
    /// count is injected, so the next request's cached tokens still derive from its own input
    /// and from requests that followed the eviction. Returns how many entries were removed.
    pub fn evict_prompt_cache(&self) -> usize {
        self.prompt_cache.as_ref().map_or(0, |cache| {
            cache.lock().unwrap_or_else(|e| e.into_inner()).evict()
        })
    }

    /// Returns the API base URL, including `/v1`.
    pub fn base_url(&self) -> String {
        self.base_url.clone()
    }

    /// Returns a Codex subscription backend base URL on this fixture.
    ///
    /// `{base}/responses` is served like `/v1/responses`, and `GET {base}/models`
    /// lists the fixture's models as the Codex catalog (`{"models": [{"slug"}]}`).
    /// Credentials and Codex headers are recorded but not checked.
    pub fn codex_base_url(&self) -> String {
        format!("http://{}{CODEX_BASE_PATH}", self.address)
    }

    /// Returns an owned snapshot of requests in arrival order.
    pub fn recorded_requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Queue responses after an observed lifecycle boundary, e.g. a page whose
    /// opaque continuation cursor only becomes known after the previous response.
    pub fn enqueue(&self, responses: impl IntoIterator<Item = ScriptedResponse>) {
        self.scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(responses);
    }

    /// Returns the number of scripts not yet consumed.
    pub fn remaining_scripts(&self) -> usize {
        self.scripts.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Lets `skip` more Responses requests through, then answers the next `reject`
    /// with `401 Unauthorized`. A rejected request is recorded but consumes no
    /// response script and never reaches the prompt cache.
    pub fn reject_responses_unauthorized(&self, skip: usize, reject: usize) {
        *self.unauthorized.lock().unwrap_or_else(|e| e.into_inner()) = UnauthorizedPlan {
            skip,
            reject,
            failure: None,
        };
    }

    /// Lets `skip` more Responses requests through, then answers the next `reject` with
    /// `failure`. A rejected request is recorded but consumes no response script and never
    /// reaches the prompt cache.
    pub fn fail_responses(&self, skip: usize, reject: usize, failure: HttpFailure) {
        *self.unauthorized.lock().unwrap_or_else(|e| e.into_inner()) = UnauthorizedPlan {
            skip,
            reject,
            failure: Some(failure),
        };
    }

    /// Answers every following `POST …/oauth/token` (a Codex token refresh against an
    /// auth base URL on this fixture) with `body`, until replaced.
    ///
    /// Refreshes are recorded but never consume a response script or touch the
    /// prompt cache. Before the first call, a refresh is answered `401 Unauthorized`.
    pub fn set_oauth_token_response(&self, body: Value) {
        *self.oauth_token.lock().unwrap_or_else(|e| e.into_inner()) = Some(body);
    }
}

impl Drop for StreamingMockOpenAi {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Err(error) = TcpStream::connect(self.address) {
            eprintln!("mock_openai shutdown wake failed: error={error}");
        }
        if let Some(handle) = self.accept_thread.take()
            && handle.join().is_err()
        {
            eprintln!("mock_openai accept thread panicked");
        }
    }
}

fn read_request(stream: &mut TcpStream) -> io::Result<RecordedRequest> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request method"))?
        .to_owned();
    let path = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request path"))?
        .to_owned();
    let mut content_length = 0;
    let mut form_encoded = false;
    let mut authorization = None;
    let mut client_request_id = None;
    let mut originator = None;
    let mut session_id = None;
    let mut thread_id = None;
    let mut legacy_codex_headers = Vec::new();
    let mut openai_beta = None;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if line == "\r\n" {
            break;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP header"))?;
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value
                .trim()
                .parse::<usize>()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        } else if name.eq_ignore_ascii_case("content-type") {
            form_encoded = value.contains("application/x-www-form-urlencoded");
        } else if name.eq_ignore_ascii_case("authorization") {
            authorization = Some(value.trim().to_owned());
        } else if [
            "chatgpt-account-id",
            "version",
            "x-openai-internal-codex-responses-lite",
        ]
        .iter()
        .any(|legacy| name.eq_ignore_ascii_case(legacy))
        {
            legacy_codex_headers.push(name.to_ascii_lowercase());
        } else if name.eq_ignore_ascii_case("session-id") {
            session_id = Some(value.trim().to_owned());
        } else if name.eq_ignore_ascii_case("thread-id") {
            thread_id = Some(value.trim().to_owned());
        } else if name.eq_ignore_ascii_case("x-client-request-id") {
            client_request_id = Some(value.trim().to_owned());
        } else if name.eq_ignore_ascii_case("originator") {
            originator = Some(value.trim().to_owned());
        } else if name.eq_ignore_ascii_case("openai-beta") {
            openai_beta = Some(value.trim().to_owned());
        }
    }
    let mut bytes = vec![0; content_length];
    reader.read_exact(&mut bytes)?;
    let body: Value = if method == "GET" && bytes.is_empty() {
        Value::Null
    } else if form_encoded {
        // An OAuth request: its fields as an object of strings.
        form_fields(&bytes)
    } else {
        serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
    };
    Ok(RecordedRequest {
        method,
        path,
        authorization,
        client_request_id,
        originator,
        session_id,
        thread_id,
        legacy_codex_headers,
        openai_beta,
        stream: body["stream"] == true,
        body,
    })
}

/// The fields of an `application/x-www-form-urlencoded` body as a JSON object of strings.
fn form_fields(bytes: &[u8]) -> Value {
    fn decode(raw: &str) -> String {
        let raw = raw.replace('+', " ");
        let bytes = raw.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            let hex = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
            if bytes[index] == b'%'
                && let (Some(high), Some(low)) = (hex(index + 1), hex(index + 2))
            {
                out.push((high * 16 + low) as u8);
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }
    let text = String::from_utf8_lossy(bytes);
    Value::Object(
        text.split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (decode(key), Value::String(decode(value)))
            })
            .collect(),
    )
}

fn write_sse(stream: &mut TcpStream, frames: &[String], mode: WriteMode) -> io::Result<()> {
    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n")?;
    match mode {
        WriteMode::WholeBody => stream.write_all(frames.concat().as_bytes())?,
        WriteMode::FramePerWrite => {
            for frame in frames {
                stream.write_all(frame.as_bytes())?;
                stream.flush()?;
            }
        }
        WriteMode::GatedAfterFirst(release) => {
            for (index, frame) in frames.iter().enumerate() {
                stream.write_all(frame.as_bytes())?;
                stream.flush()?;
                if index == 0 {
                    release
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .recv_timeout(Duration::from_secs(5))
                        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?;
                }
            }
        }
    }
    Ok(())
}

fn write_failure(stream: &mut TcpStream, failure: &HttpFailure) -> io::Result<()> {
    let body = failure.body.to_string();
    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        failure.status,
        body.len()
    );
    for (name, value) in &failure.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    write!(stream, "{head}\r\n{body}")
}

fn write_json(stream: &mut TcpStream, status: &str, body: &Value) -> io::Result<()> {
    let body = body.to_string();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
