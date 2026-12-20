//! Windows preview Core. A single client owns the invocation and its delegates.
use agents::Role;
use evorch_windows::{Result, receive, send};
use reqwest::blocking::Client;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{io::Read, path::Path, thread, time::Duration};
use storage::private_history::History;
use workbench_protocol::{
    ids::ThreadId,
    namespaces::execution::invocation::{
        InvocationRole, InvocationState, InvocationView, MAX_INVOCATION_FINAL_BYTES,
        StartInvocation,
    },
};

macro_rules! preset {
    ($role:literal) => {
        include_str!(concat!(
            "../../../crates/config/assets/presets/role-",
            $role,
            ".md"
        ))
    };
}

fn profile(role: InvocationRole) -> (Role, &'static str) {
    match role {
        InvocationRole::Worker => (Role::Worker, preset!("worker")),
        InvocationRole::Planner => (Role::Planner, preset!("planner")),
        InvocationRole::Advisor => (Role::Advisor, preset!("advisor")),
        InvocationRole::Explorer => (Role::Explorer, preset!("explorer")),
        InvocationRole::Reviewer => (Role::Reviewer, preset!("reviewer")),
        InvocationRole::Orchestrator => (Role::Orchestrator, preset!("orchestrator")),
        InvocationRole::WebResearcher => (Role::WebResearcher, preset!("webresearcher")),
    }
}

struct Provider {
    http: Client,
    url: String,
    model: String,
}

impl Provider {
    fn local() -> Result<Self> {
        let model = std::env::var("EVORCH_MODEL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .ok_or("Set EVORCH_MODEL to the name of an installed local model")?;
        let port: u16 = std::env::var("EVORCH_PORT")
            .unwrap_or_else(|_| "11434".into())
            .parse()
            .map_err(|_| "Invalid EVORCH_PORT")?;
        Ok(Self {
            http: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(300))
                .build()?,
            url: format!("http://127.0.0.1:{port}/v1/chat/completions"),
            model,
        })
    }

    fn complete(
        &self,
        role: InvocationRole,
        history: &[serde_json::Value],
        prompt: &str,
    ) -> Result<String> {
        let (_, instructions) = profile(role);
        let system = format!(
            "{instructions}\nWindows preview constraints: only the supplied text is available. No tools, file access, browser or shell. Provide proposed changes as text. Never claim to have executed actions. Respond in the user's language."
        );
        let mut messages = vec![json!({"role":"system","content":system})];
        messages.extend_from_slice(history);
        messages.push(json!({"role":"user","content":prompt}));
        let response = self
            .http
            .post(&self.url)
            .json(&json!({
                "model":self.model, "stream":false,
                "messages":messages
            }))
            .send()
            .map_err(|_| "Cannot contact the local model. Check Ollama and EVORCH_PORT.")?;
        if !response.status().is_success() {
            return Err(format!(
                "Local model returned HTTP {}. Check EVORCH_MODEL.",
                response.status()
            )
            .into());
        }
        let mut body = Vec::new();
        response.take(1024 * 1024 + 1).read_to_end(&mut body)?;
        if body.len() > 1024 * 1024 {
            return Err("Model response exceeded 1 MiB".into());
        }
        let value: serde_json::Value =
            serde_json::from_slice(&body).map_err(|_| "Invalid model response")?;
        let content = value
            .pointer("/choices/0/message/content")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or("No text in model response")?;
        if content.len() > MAX_INVOCATION_FINAL_BYTES {
            return Err("Model output exceeded 64 KiB".into());
        }
        Ok(content.to_owned())
    }
}

fn execute(request: &StartInvocation, id: &ThreadId) -> Result<String> {
    request.validate()?;
    let project = Path::new(&request.project_root);
    if !project.is_absolute() || !project.is_dir() {
        return Err("Project must be an existing absolute directory".into());
    }
    let provider = Provider::local()?;
    let directory = std::env::var_os("EVORCH_HISTORY_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|p| Path::new(&p).join("evorch")))
        .ok_or("Set --user-config to a private directory when LOCALAPPDATA is unavailable")?;
    if !directory.is_absolute() {
        return Err("History directory must be absolute".into());
    }
    std::fs::create_dir_all(&directory)?;
    // Never interpret a client-supplied thread id as a path. Bind history to
    // the selected project and inference destination, including its port.
    let key = serde_json::to_vec(&(
        project.canonicalize()?,
        &provider.url,
        &provider.model,
        request.role,
        id,
    ))?;
    let session = format!("{:x}", Sha256::digest(key));
    let history = History::open(&directory, session, request.thread.is_some())?;
    let prior: Vec<_> = history
        .messages()
        .iter()
        .map(|m| json!({"role":m.role.as_str(),"content":m.content}))
        .collect();
    let mut prompt = request.prompt.clone();
    if request.role == InvocationRole::Orchestrator
        && profile(request.role).0.capabilities().can_delegate
    {
        // Each delegate is a new one-shot invocation. The stored assistant
        // replies and synthesized prompts belong only to the Orchestrator.
        let (plan, analysis) = thread::scope(|s| -> Result<_> {
            let plan = s.spawn(|| provider.complete(InvocationRole::Planner, &[], &prompt));
            let analysis = provider.complete(InvocationRole::Explorer, &[], &prompt)?;
            Ok((plan.join().map_err(|_| "Planner failed")??, analysis))
        })?;
        prompt.push_str(&format!("\n\nPlanner proposal:\n{plan}\n\nExplorer findings:\n{analysis}\n\nSynthesize the final response to the original request."));
    }
    let answer = provider.complete(request.role, &prior, &prompt)?;
    history.append(prompt, answer.clone())?;
    Ok(answer)
}

fn main() -> Result<()> {
    if std::env::args().skip(1).collect::<Vec<_>>() != ["--stdio"] {
        return Err("Start Core through evorch or evorch-gui".into());
    }
    let request: StartInvocation = receive(std::io::stdin())?;
    // The parent closes its write end after receiving the response. Do not keep a model request
    // alive when the window closes or the CLI is interrupted.
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let finished = Arc::new(AtomicBool::new(false));
    let monitor_done = finished.clone();
    let monitor = thread::spawn(move || {
        let _ = std::io::stdin().read(&mut [0]);
        if !monitor_done.load(Ordering::Acquire) {
            std::process::exit(130);
        }
    });
    let id = request
        .thread
        .clone()
        .unwrap_or(ThreadId::new(uuid::Uuid::new_v4().to_string())?);
    let result = execute(&request, &id);
    let mut view = InvocationView {
        invocation: request.invocation,
        thread: id,
        state: InvocationState::Succeeded,
        owned_run: None,
        input: None,
        final_text: None,
        detail: None,
    };
    match result {
        Ok(text) => view.final_text = Some(text),
        Err(e) => {
            view.state = InvocationState::Failed;
            view.detail = Some(e.to_string());
        }
    }
    view.validate()?;
    finished.store(true, Ordering::Release);
    send(std::io::stdout(), &view)?;
    monitor.join().map_err(|_| "Core monitor failed".into())
}
