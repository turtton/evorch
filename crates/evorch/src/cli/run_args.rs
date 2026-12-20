//! Argument parsing shared by the desktop and Windows clients.
use std::path::PathBuf;
use workbench_protocol::{ids::ThreadId, namespaces::execution::invocation::InvocationRole};

pub const USAGE: &str = "usage: evorch run --project <dir> --role <worker|orchestrator|explorer|reviewer|web_researcher|planner|advisor> --prompt <text> [--thread <id>] [--no-wait] [--user-config <dir>]";

/// `evorch run`, as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    pub project_root: PathBuf,
    pub role: InvocationRole,
    pub prompt: String,
    pub user_config_dir: Option<PathBuf>,
    /// Continue this thread instead of starting a new one.
    pub thread: Option<ThreadId>,
    /// Do not wait for an answer: a run that needs one ends the command (exit 3).
    pub no_wait: bool,
}

fn parse_role(text: &str) -> Option<InvocationRole> {
    match text.to_ascii_lowercase().as_str() {
        "orchestrator" => Some(InvocationRole::Orchestrator),
        "explorer" => Some(InvocationRole::Explorer),
        "worker" => Some(InvocationRole::Worker),
        "reviewer" => Some(InvocationRole::Reviewer),
        "web_researcher" | "webresearcher" => Some(InvocationRole::WebResearcher),
        "planner" => Some(InvocationRole::Planner),
        "advisor" => Some(InvocationRole::Advisor),
        _ => None,
    }
}

/// The command line after the program name; `run` comes first.
///
/// # Errors
/// The text to print: the usage, or why an option is not accepted.
pub fn parse_args(argv: impl Iterator<Item = String>) -> Result<RunArgs, String> {
    let mut argv = argv;
    if argv.next().as_deref() != Some("run") {
        return Err(USAGE.into());
    }
    let (mut project, mut role, mut prompt) = (None, None, None);
    let (mut user_config, mut thread, mut no_wait) = (None, None, false);
    while let Some(flag) = argv.next() {
        match flag.as_str() {
            "--no-wait" => no_wait = true,
            "--project" | "--role" | "--prompt" | "--user-config" | "--thread" => {
                let value = argv.next().ok_or_else(|| USAGE.to_owned())?;
                match flag.as_str() {
                    "--project" => project = Some(value),
                    "--role" => role = Some(value),
                    "--prompt" => prompt = Some(value),
                    "--user-config" => user_config = Some(value),
                    _ => thread = Some(value),
                }
            }
            "--db" => {
                return Err(
                    "--db is not accepted: the core owns the database (inspect it with `evorch inspect`)"
                        .into(),
                );
            }
            "--web-tools-enabled" | "--run-js-enabled" => {
                return Err(format!(
                    "{flag} is not accepted: the core owns the settings every client shares; change them in the settings"
                ));
            }
            _ => return Err(USAGE.into()),
        }
    }
    let (Some(project), Some(role), Some(prompt)) = (project, role, prompt) else {
        return Err(USAGE.into());
    };
    let role = parse_role(&role).ok_or_else(|| USAGE.to_owned())?;
    let project_root = std::path::absolute(&project).map_err(|_| USAGE.to_owned())?;
    let thread = thread
        .map(ThreadId::new)
        .transpose()
        .map_err(|error| format!("--thread: {error}"))?;
    Ok(RunArgs {
        project_root,
        role,
        prompt,
        user_config_dir: user_config.map(PathBuf::from),
        thread,
        no_wait,
    })
}
