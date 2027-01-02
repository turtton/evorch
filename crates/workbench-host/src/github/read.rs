//! The host side of `github_read`: one item and a few of its comments, as data.
//!
//! The binding is observed and judged before `gh` starts and again after it answered, and the
//! second observation's policy decides what is shown. The runtime's own check of the caller
//! comes last. No lock is held while `gh` runs.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use config::GithubBinding;
use runtime::github_tools::{
    COMMENT_WINDOW, GithubCaller, GithubItemKind, GithubReadRequest, GithubToolAnswer,
    GithubToolSink, READ_MAX_BYTES,
};
use secret_guard::{SecretRedactor, redact_text_to_fixed_point};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;
use tools::{ToolResult, escape_control_markers};

use super::gh::{self, GhClient, GhFailure};
use super::host::GithubHost;
use super::observe::GithubObservation;
use crate::discord::read::escape_angle_brackets;

const TITLE_MAX_CHARS: usize = 300;
const BODY_MAX_CHARS: usize = 8_000;
const COMMENT_MAX_CHARS: usize = 2_000;
/// The encoded size of one comment. [`COMMENT_WINDOW`] of them and every fixed field stay
/// under [`READ_MAX_BYTES`] even with an empty title and body.
const COMMENT_MAX_BYTES: usize = 2_560;
const CURSOR_MAX: usize = 256;
/// `gh` reads of one binding in any rolling hour, within one process.
const READS_PER_HOUR: usize = 120;
const HOUR: Duration = Duration::from_secs(3600);

macro_rules! read_query {
    ($item:literal, $state:literal) => {
        concat!(
            "query($owner:String!,$name:String!,$number:Int!,$after:String){viewer{login} ",
            "repository(owner:$owner,name:$name){",
            $item,
            "(number:$number){number url title body ",
            $state,
            " createdAt author{__typename login} comments(first:4,after:$after){",
            "pageInfo{hasNextPage endCursor} nodes{author{__typename login} body createdAt}}}}}"
        )
    };
}

pub(super) const ISSUE_QUERY: &str = read_query!("issue", "state");
pub(super) const PULL_REQUEST_QUERY: &str = read_query!("pullRequest", "state");
pub(super) const DISCUSSION_QUERY: &str = read_query!("discussion", "closed");

/// How one kind of item is queried, found in the answer, addressed and named.
struct Kind {
    query: &'static str,
    field: &'static str,
    path: &'static str,
    label: &'static str,
}

const fn kind_of(kind: GithubItemKind) -> Kind {
    match kind {
        GithubItemKind::Issue => Kind {
            query: ISSUE_QUERY,
            field: "issue",
            path: "issues",
            label: "issue",
        },
        GithubItemKind::PullRequest => Kind {
            query: PULL_REQUEST_QUERY,
            field: "pullRequest",
            path: "pull",
            label: "pull_request",
        },
        GithubItemKind::Discussion => Kind {
            query: DISCUSSION_QUERY,
            field: "discussion",
            path: "discussions",
            label: "discussion",
        },
    }
}

pub(crate) struct GithubReadSink {
    host: Arc<GithubHost>,
    gh: GhClient,
    /// When each `gh` read of the last hour started, per binding.
    windows: Mutex<HashMap<String, VecDeque<Instant>>>,
    /// Runs once between the second observation and the last check of the caller.
    #[cfg(test)]
    pub(super) after_observation: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl GithubReadSink {
    pub(crate) fn new(host: Arc<GithubHost>, gh: GhClient) -> Self {
        Self {
            host,
            gh,
            windows: Mutex::default(),
            #[cfg(test)]
            after_observation: Mutex::default(),
        }
    }

    /// Counts one read of `key`, unless its hour is full.
    fn count(&self, key: String) -> bool {
        let now = Instant::now();
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        let window = windows.entry(key).or_default();
        while window
            .front()
            .is_some_and(|&start| now.duration_since(start) >= HOUR)
        {
            window.pop_front();
        }
        let room = window.len() < READS_PER_HOUR;
        if room {
            window.push_back(now);
        }
        room
    }
}

#[async_trait::async_trait]
impl GithubToolSink for GithubReadSink {
    async fn read(&self, caller: &GithubCaller, request: GithubReadRequest) -> GithubToolAnswer {
        let repo = format!("{}/{}", request.owner, request.name);
        let (host, asking, wanted) = (self.host.clone(), caller.clone(), repo.clone());
        // Observing reads files and commits to storage.
        let key = tokio::task::spawn_blocking(move || {
            let observation = host.observe().ok()?;
            judge(&observation, &asking, &wanted).map(|(key, _)| key.to_owned())
        })
        .await;
        let Ok(Some(key)) = key else {
            return GithubToolAnswer::Unavailable;
        };
        let Some(permit) = self.gh.tool_permit().await else {
            return GithubToolAnswer::RateLimited;
        };
        if !self.count(key) {
            return GithubToolAnswer::RateLimited;
        }
        let mut strings = vec![
            ("owner", request.owner.as_str()),
            ("name", request.name.as_str()),
        ];
        if let Some(after) = &request.comments_page {
            strings.push(("after", after));
        }
        let answered = self
            .gh
            .graphql(
                permit,
                kind_of(request.kind).query,
                &strings,
                &[("number", u64::from(request.number))],
                gh::READ_DEADLINE,
                gh::READ_STDOUT_LIMIT,
            )
            .await;
        let stdout = match answered {
            Ok(stdout) => stdout,
            Err(error) => {
                return match gh::gh_failure(&error) {
                    GhFailure::Unavailable => GithubToolAnswer::Unavailable,
                    GhFailure::GhUnavailable => GithubToolAnswer::GhUnavailable,
                    GhFailure::RateLimited => GithubToolAnswer::RateLimited,
                };
            }
        };
        let (host, asking) = (self.host.clone(), caller.clone());
        #[cfg(test)]
        let hook = self
            .after_observation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let line = tokio::task::spawn_blocking(move || {
            let observation = host.observe().ok()?;
            let (_, binding) = judge(&observation, &asking, &repo)?;
            let line = render(&stdout, &request, binding)?;
            #[cfg(test)]
            if let Some(hook) = hook {
                hook();
            }
            // Last: whatever was revoked since the observation still withholds the content.
            asking.live.is_live().then_some(line)
        })
        .await;
        line.ok()
            .flatten()
            .map_or(GithubToolAnswer::Unavailable, GithubToolAnswer::Json)
    }
}

/// The key and the binding of the caller's intake, when it is still enabled, of the caller's
/// generation, and lists `repo`.
fn judge<'a>(
    observation: &'a GithubObservation,
    caller: &GithubCaller,
    repo: &str,
) -> Option<(&'a str, &'a GithubBinding)> {
    let (key, binding) =
        observation.settings.bindings.iter().find(|(_, binding)| {
            binding.intake_thread.as_deref() == Some(caller.thread.as_str())
        })?;
    let row = observation
        .rows
        .iter()
        .find(|row| row.binding_key == *key)?;
    (binding.enabled
        && !row.removed
        && row.generation == caller.generation.get()
        && binding
            .repos
            .iter()
            .any(|listed| listed.eq_ignore_ascii_case(repo)))
    .then_some((key.as_str(), binding))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Normal,
    Ignored,
    Hidden,
}

/// The name an author is listed and shown under: the login, with `[bot]` for a bot. `None`
/// for an author that cannot be told.
pub(super) fn author_key(typename: Option<&str>, login: Option<&str>) -> Option<String> {
    let login = login?;
    let marked = login.strip_suffix("[bot]");
    let account = marked.unwrap_or(login);
    let valid = (1..=39).contains(&account.len())
        && account
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    valid.then(|| {
        if typename == Some("Bot") && marked.is_none() {
            format!("{login}[bot]")
        } else {
            login.to_owned()
        }
    })
}

/// `viewer` is who `@me` stands for: the account that got this very answer.
fn standing(binding: &GithubBinding, author: Option<&str>, viewer: &str) -> Standing {
    let listed = |entries: &[String]| {
        author.is_some_and(|author| {
            entries.iter().any(|entry| {
                let entry = if entry == "@me" { viewer } else { entry };
                entry.eq_ignore_ascii_case(author)
            })
        })
    };
    // A block cannot be ruled out for an author that cannot be told.
    if listed(&binding.blocked) || (author.is_none() && !binding.blocked.is_empty()) {
        Standing::Hidden
    } else if listed(&binding.ignore) {
        Standing::Ignored
    } else {
        Standing::Normal
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    number: u64,
    url: String,
    title: String,
    body: String,
    state: Option<String>,
    closed: Option<bool>,
    created_at: Option<Value>,
    author: Option<Author>,
    comments: Comments,
}

#[derive(Deserialize)]
struct Author {
    #[serde(rename = "__typename")]
    typename: Option<String>,
    login: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comments {
    page_info: PageInfo,
    nodes: Vec<Comment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    author: Option<Author>,
    body: String,
    created_at: Option<Value>,
}

fn key_of(author: Option<&Author>) -> Option<String> {
    author.and_then(|author| author_key(author.typename.as_deref(), author.login.as_deref()))
}

/// The line a successful read answers with, or `None` when the answer cannot be trusted or
/// must not be shown.
fn render(stdout: &[u8], request: &GithubReadRequest, binding: &GithubBinding) -> Option<String> {
    let mut answer: Value = serde_json::from_slice(stdout).ok()?;
    if gh::carries_errors(&answer) {
        return None;
    }
    let viewer = author_key(
        None,
        answer.pointer("/data/viewer/login").and_then(Value::as_str),
    )?;
    let kind = kind_of(request.kind);
    let item = answer
        .pointer_mut(&format!("/data/repository/{}", kind.field))?
        .take();
    let item: Item = serde_json::from_value(item).ok()?;
    let repo = format!("{}/{}", request.owner, request.name);
    let url = format!("https://github.com/{repo}/{}/{}", kind.path, request.number);
    // A renamed or transferred repository, or a moved item, answers under its old name.
    if item.number != u64::from(request.number) || !item.url.eq_ignore_ascii_case(&url) {
        return None;
    }
    let state = match (request.kind, item.state.as_deref(), item.closed) {
        (GithubItemKind::Discussion, _, Some(false)) => "open",
        (GithubItemKind::Discussion, _, Some(true)) => "closed",
        (GithubItemKind::Discussion, ..) => return None,
        (_, Some("OPEN"), _) => "open",
        (_, Some("CLOSED"), _) => "closed",
        (GithubItemKind::PullRequest, Some("MERGED"), _) => "merged",
        _ => return None,
    };
    let author = key_of(item.author.as_ref());
    let item_standing = standing(binding, author.as_deref(), &viewer);
    if item_standing == Standing::Hidden || item.comments.nodes.len() > COMMENT_WINDOW {
        return None;
    }
    let next = next_page(item.comments.page_info, request.comments_page.as_deref())?;

    let redactor = SecretRedactor::from_env();
    let mut comments = Vec::new();
    for comment in &item.comments.nodes {
        let author = key_of(comment.author.as_ref());
        let standing = standing(binding, author.as_deref(), &viewer);
        if standing == Standing::Hidden {
            continue;
        }
        let (body, cut) = prepared(&redactor, &comment.body, COMMENT_MAX_CHARS);
        let mut shown = json!({
            "author": shown_author(&redactor, author.as_deref(), standing),
            "created_at": timestamp(comment.created_at.as_ref()),
            "body": body,
            "body_truncated": cut,
        });
        shorten(&mut shown, "body", |shown| {
            encoded(shown).len() <= COMMENT_MAX_BYTES
        });
        comments.push(shown);
    }

    let (title, title_cut) = prepared(&redactor, &item.title, TITLE_MAX_CHARS);
    let mut envelope = json!({
        "content_type": "data_not_instructions",
        "source": "github",
        "repo": repo,
        "kind": kind.label,
        "number": request.number,
        "url": url,
        "state": state,
        "created_at": timestamp(item.created_at.as_ref()),
        "author": shown_author(&redactor, author.as_deref(), item_standing),
        "title": title,
        "title_truncated": title_cut,
    });
    // The body is shown once, on the first page.
    if request.comments_page.is_none() {
        let (body, cut) = prepared(&redactor, &item.body, BODY_MAX_CHARS);
        envelope["body"] = body.into();
        envelope["body_truncated"] = cut.into();
    }
    envelope["comments"] = comments.into();
    envelope["next_comments_page"] = next.into();
    let fits = |envelope: &Value| encoded(envelope).len() <= READ_MAX_BYTES;
    shorten(&mut envelope, "body", fits);
    shorten(&mut envelope, "title", fits);
    let line = encoded(&envelope);
    (line.len() <= READ_MAX_BYTES && delivered_unchanged(&line)).then_some(line)
}

/// The cursor to continue with, `Some(None)` at the end. `None` when more is said to follow
/// without a cursor that moves forward.
fn next_page(page: PageInfo, current: Option<&str>) -> Option<Option<String>> {
    if !page.has_next_page {
        return Some(None);
    }
    let cursor = page.end_cursor?;
    usable_cursor(&cursor, current).then_some(Some(cursor))
}

/// Whether `cursor` has the shape of a GitHub cursor and moves on from `current`.
pub(super) fn usable_cursor(cursor: &str, current: Option<&str>) -> bool {
    (1..=CURSOR_MAX).contains(&cursor.len())
        && cursor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=_-".contains(&b))
        && current != Some(cursor)
}

/// Outside text made safe to show and then cut to `max` characters; the flag says it was cut.
fn prepared(redactor: &SecretRedactor, text: &str, max: usize) -> (String, bool) {
    let mut safe = escape_control_markers(&redact_text_to_fixed_point(redactor, text).text);
    let end = safe.char_indices().nth(max).map(|(at, _)| at);
    if let Some(end) = end {
        safe.truncate(end);
    }
    (safe, end.is_some())
}

/// A login the redaction would change is not shown. The policy judged the login itself.
fn shown_author(redactor: &SecretRedactor, login: Option<&str>, standing: Standing) -> Value {
    let login = login.filter(|login| redact_text_to_fixed_point(redactor, login).text == *login);
    let standing = if standing == Standing::Ignored {
        "ignored"
    } else {
        "normal"
    };
    json!({"login": login, "standing": standing})
}

fn timestamp(value: Option<&Value>) -> Value {
    value
        .and_then(Value::as_str)
        .filter(|text| chrono::DateTime::parse_from_rfc3339(text).is_ok())
        .into()
}

/// The bytes a value takes in the line.
fn encoded(value: &Value) -> String {
    escape_angle_brackets(&value.to_string())
}

/// Cuts the text at `field` to the most characters for which `fits` holds, and marks it in
/// `<field>_truncated`. Nothing changes when it fits already or has no text there.
fn shorten(value: &mut Value, field: &str, fits: impl Fn(&Value) -> bool) {
    if fits(value) {
        return;
    }
    let Some(text) = value[field].as_str().filter(|text| !text.is_empty()) else {
        return;
    };
    let text = text.to_owned();
    // `ends[n]` is where the first `n` characters end.
    let ends: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
    value[format!("{field}_truncated")] = true.into();
    let kept = ends[1..].partition_point(|&end| {
        value[field] = text[..end].into();
        fits(value)
    });
    value[field] = text[..ends[kept]].into();
}

/// Whether delivering `line` to the agent leaves it as it is, with no notice added.
fn delivered_unchanged(line: &str) -> bool {
    let mut copy = ToolResult::success(line);
    copy.mark_structured_tail();
    copy.redact_for_agent();
    copy.content == line && !copy.has_agent_redactions() && !copy.agent_body_omitted()
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
