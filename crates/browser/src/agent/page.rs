use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use base64::{Engine, engine::general_purpose::STANDARD};
use sandbox::upload::UploadBatch;
use serde_json::{Value, json};

use super::upload::{UploadInbox, UploadOwner};
use super::{AgentError, CdpTarget, Redaction, Snapshot, keys, snapshot};

mod wait;

pub use wait::{WaitFor, WaitLimits, WaitOutcome, Waited};

fn upload_label(reference: &str, files: &[String]) -> String {
    let names: Vec<_> = files
        .iter()
        .map(|file| file.rsplit('/').next().unwrap_or(file))
        .collect();
    format!("upload {reference} {names:?}")
}

/// How [`PageAgent::outline`] shows the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum View {
    Full,
    /// The lines under `root` (a ref; the whole page with `None`), at most
    /// `depth` levels below it.
    Scoped {
        root: Option<String>,
        depth: Option<usize>,
    },
    /// What changed since the page was last read. The whole outline when it
    /// was not read before, or when the changes would take about as many
    /// lines.
    Changes,
}

/// What an [`Outline`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    Full,
    Scoped,
    Changes,
    Unchanged,
}

/// A page as [`PageAgent::outline`] shows it. Whatever it shows, every ref
/// of the page as it was read works, including refs it leaves out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outline {
    pub text: String,
    pub refs: BTreeSet<i64>,
    pub shown: Shown,
    /// What the secret guard changed in the page text of `text`.
    pub redaction: Redaction,
}

const BLOCKED_LOG: usize = 16;
const ACTIVITY_LOG: usize = 32;
const TYPED_PREVIEW: usize = 40;
const DIALOG_LOG: usize = 8;
const SELECT_OPTIONS: &str = r#"function(wanted) {
  if (this.localName !== "select") return "is not a <select> element";
  if (this.disabled) return "is disabled";
  if (!this.multiple && wanted.length !== 1) return "takes exactly one value";
  const options = Array.from(this.options);
  const picked = [];
  for (const want of wanted) {
    const option = options.find(o => o.value === want) || options.find(o => o.label.trim() === want.trim());
    if (!option) return `has no option with value or label ${JSON.stringify(want)}; options: ${JSON.stringify(options.slice(0, 50).map(o => o.label.trim()))}`;
    if (option.disabled || option.closest("optgroup")?.disabled) return `option ${JSON.stringify(want)} is disabled`;
    picked.push(option);
  }
  for (const option of options) option.selected = picked.includes(option);
  this.dispatchEvent(new Event("input", {bubbles: true}));
  this.dispatchEvent(new Event("change", {bubbles: true}));
  return null;
}"#;

/// One entry of a page's recent history, shown to observers such as the GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activity {
    Action {
        label: String,
        error: Option<String>,
    },
    Blocked(String),
    Dialog(String),
}

/// A JavaScript dialog a page opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt,
    BeforeUnload,
}

/// How to close a confirm or prompt dialog. `prompt_text` answers a prompt;
/// without it an accepted prompt keeps its default text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogAnswer {
    pub accept: bool,
    pub prompt_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadTarget {
    pub page_url: String,
    pub frame_url: String,
    pub frame_origin: String,
    frame_id: String,
    loader_id: String,
    node: i64,
}

fn find_frame<'a>(tree: &'a Value, id: &str) -> Option<&'a Value> {
    if tree["frame"]["id"] == id {
        return tree.get("frame");
    }
    tree["childFrames"]
        .as_array()?
        .iter()
        .find_map(|child| find_frame(child, id))
}

/// Ref-addressed operations on one page. Refs come from the latest
/// [`PageAgent::snapshot`]; others are rejected so the model re-reads the page.
pub struct PageAgent {
    target: Arc<dyn CdpTarget>,
    uploads: Option<UploadInbox>,
    refs: Mutex<BTreeSet<i64>>,
    /// The outline lines of the last read, which changes are counted from.
    last: Mutex<Option<Vec<snapshot::Line>>>,
    blocked: Mutex<VecDeque<String>>,
    activity: Mutex<VecDeque<Activity>>,
    dialogs: Mutex<VecDeque<String>>,
    dialog_answer: Mutex<Option<DialogAnswer>>,
    revision: tokio::sync::watch::Sender<u64>,
}

impl PageAgent {
    pub fn new(target: Arc<dyn CdpTarget>) -> Self {
        Self::with_upload_inbox(target, None)
    }

    /// Construct a page whose browser owner can retain staged uploads.
    pub fn with_upload_owner(target: Arc<dyn CdpTarget>, owner: &UploadOwner) -> Self {
        Self::with_upload_inbox(target, Some(owner.inbox()))
    }

    pub(super) fn with_upload_inbox(
        target: Arc<dyn CdpTarget>,
        uploads: Option<UploadInbox>,
    ) -> Self {
        Self {
            target,
            uploads,
            refs: Mutex::new(BTreeSet::new()),
            last: Mutex::default(),
            blocked: Mutex::default(),
            activity: Mutex::default(),
            dialogs: Mutex::default(),
            dialog_answer: Mutex::default(),
            revision: tokio::sync::watch::Sender::new(0),
        }
    }

    pub fn target(&self) -> &Arc<dyn CdpTarget> {
        &self.target
    }

    /// Notes a request the page's policy refused; the log keeps the latest few.
    pub fn record_blocked(&self, entry: String) {
        let mut log = lock(&self.blocked);
        if log.len() == BLOCKED_LOG {
            log.pop_front();
        }
        log.push_back(entry.clone());
        drop(log);
        self.push_activity(Activity::Blocked(entry));
    }

    /// Requests refused since the last call.
    pub fn take_blocked(&self) -> Vec<String> {
        lock(&self.blocked).drain(..).collect()
    }

    /// Answers the first confirm or prompt dialog the next action opens.
    /// Without an answer they are dismissed, so nothing a page guards behind
    /// a confirmation runs unless the agent asked for it.
    pub fn answer_next_dialog(&self, answer: DialogAnswer) {
        self.push_activity(Activity::Action {
            label: format!(
                "answer next dialog: {}",
                if answer.accept { "accept" } else { "dismiss" }
            ),
            error: None,
        });
        *lock(&self.dialog_answer) = Some(answer);
    }

    /// Decides how to close a dialog the page opened, and notes it. Alerts
    /// only have OK, and leaving a page on `beforeunload` is what the agent's
    /// navigation asked for, so both are accepted.
    pub fn on_dialog(&self, kind: DialogKind, default_prompt: Option<&str>) -> DialogAnswer {
        let answered = match kind {
            DialogKind::Alert | DialogKind::BeforeUnload => None,
            DialogKind::Confirm | DialogKind::Prompt => lock(&self.dialog_answer).take(),
        };
        let mut answer = answered.unwrap_or(DialogAnswer {
            accept: matches!(kind, DialogKind::Alert | DialogKind::BeforeUnload),
            prompt_text: None,
        });
        answer.prompt_text = match kind {
            DialogKind::Prompt if answer.accept => answer
                .prompt_text
                .or_else(|| Some(default_prompt.unwrap_or_default().to_owned())),
            _ => None,
        };
        let outcome = match kind {
            DialogKind::Alert => "closed",
            DialogKind::BeforeUnload => "left the page",
            DialogKind::Confirm | DialogKind::Prompt if answer.accept => "accepted",
            DialogKind::Confirm | DialogKind::Prompt => "dismissed",
        };
        let name = match kind {
            DialogKind::Alert => "alert",
            DialogKind::Confirm => "confirm",
            DialogKind::Prompt => "prompt",
            DialogKind::BeforeUnload => "beforeunload",
        };
        let entry = format!("{name} ({outcome})");
        let mut log = lock(&self.dialogs);
        if log.len() == DIALOG_LOG {
            log.pop_front();
        }
        log.push_back(entry.clone());
        drop(log);
        self.push_activity(Activity::Dialog(entry));
        answer
    }

    /// Dialogs closed since the last call.
    pub fn take_dialogs(&self) -> Vec<String> {
        lock(&self.dialogs).drain(..).collect()
    }

    /// The latest actions and refused requests, oldest first.
    pub fn activity(&self) -> Vec<Activity> {
        lock(&self.activity).iter().cloned().collect()
    }

    /// Changes whenever [`PageAgent::activity`] gains an entry.
    pub fn activity_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.revision.subscribe()
    }

    fn push_activity(&self, entry: Activity) {
        let mut log = lock(&self.activity);
        if log.len() == ACTIVITY_LOG {
            log.pop_front();
        }
        log.push_back(entry);
        drop(log);
        self.revision.send_modify(|revision| *revision += 1);
    }

    async fn logged<T>(
        &self,
        label: String,
        action: impl std::future::Future<Output = Result<T, AgentError>>,
    ) -> Result<T, AgentError> {
        let result = action.await;
        self.push_activity(Activity::Action {
            label,
            error: result.as_ref().err().map(ToString::to_string),
        });
        result
    }

    /// Runs an input action. A dialog answer covers only the action after it.
    async fn act<T>(
        &self,
        label: String,
        action: impl std::future::Future<Output = Result<T, AgentError>>,
    ) -> Result<T, AgentError> {
        let result = self.logged(label, action).await;
        lock(&self.dialog_answer).take();
        result
    }

    pub async fn snapshot(&self) -> Result<Snapshot, AgentError> {
        self.logged("snapshot".into(), self.read_snapshot()).await
    }

    async fn read_snapshot(&self) -> Result<Snapshot, AgentError> {
        let outline = self.read_outline(View::Full).await?;
        Ok(Snapshot {
            text: outline.text,
            refs: outline.refs,
            redaction: outline.redaction,
        })
    }

    /// Reads the page and shows it as `view` asks.
    pub async fn outline(&self, view: View) -> Result<Outline, AgentError> {
        let label = match &view {
            View::Scoped {
                root: Some(root), ..
            } => format!("snapshot {root}"),
            _ => "snapshot".to_owned(),
        };
        self.logged(label, self.read_outline(view)).await
    }

    async fn read_outline(&self, view: View) -> Result<Outline, AgentError> {
        let tree = snapshot::tree(&self.outline_nodes().await?);
        let url = self.location().await?;
        lock(&self.refs).clone_from(&tree.refs);
        let previous = lock(&self.last).replace(tree.lines.clone());
        let full = || {
            (
                snapshot::text(&tree.lines),
                Shown::Full,
                snapshot::redaction(&tree.lines),
            )
        };
        let (body, shown, redaction) = match view {
            View::Full => full(),
            View::Scoped { root, depth } => {
                let node = match &root {
                    Some(root) => Some(
                        root.strip_prefix('e')
                            .and_then(|id| id.parse().ok())
                            .filter(|id| tree.refs.contains(id))
                            .ok_or_else(|| AgentError::UnknownRef(root.clone()))?,
                    ),
                    None => None,
                };
                let lines = snapshot::scope(&tree.lines, node, depth)
                    .ok_or_else(|| AgentError::UnknownRef(root.unwrap_or_default()))?;
                (
                    snapshot::text(&lines),
                    Shown::Scoped,
                    snapshot::redaction(&lines),
                )
            }
            View::Changes => match previous {
                None => full(),
                Some(old) => {
                    let diff = snapshot::diff(&old, &tree.lines);
                    if diff.changes == 0 {
                        (
                            "The outline has not changed since it was last read; its refs still work.\n".to_owned(),
                            Shown::Unchanged,
                            Redaction::default(),
                        )
                    } else if diff.lines * 2 > tree.lines.len().min(snapshot::MAX_SNAPSHOT_LINES) {
                        full()
                    } else {
                        (
                            format!(
                                "Changes since the outline was last read (+ added, - removed, ~ changed); refs not listed here still work:\n{}",
                                diff.text
                            ),
                            Shown::Changes,
                            diff.redaction,
                        )
                    }
                }
            },
        };
        let text = match url {
            Some(url) => format!("URL: {url}\n{body}"),
            None => body,
        };
        Ok(Outline {
            text,
            refs: tree.refs,
            shown,
            redaction,
        })
    }

    async fn outline_nodes(&self) -> Result<Vec<Value>, AgentError> {
        self.target.call("Accessibility.enable", json!({})).await?;
        let mut tree = self
            .target
            .call("Accessibility.getFullAXTree", json!({}))
            .await?;
        match tree.get_mut("nodes").map(Value::take) {
            Some(Value::Array(nodes)) => Ok(nodes),
            _ => Err(response("Accessibility.getFullAXTree", "missing nodes")),
        }
    }

    async fn location(&self) -> Result<Option<String>, AgentError> {
        let location = self
            .target
            .call(
                "Runtime.evaluate",
                json!({"expression": "location.href", "returnByValue": true}),
            )
            .await?;
        Ok(location
            .pointer("/result/value")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    pub async fn navigate(&self, url: &str) -> Result<(), AgentError> {
        lock(&self.refs).clear();
        lock(&self.last).take();
        self.act(format!("navigate {url}"), self.target.navigate(url))
            .await
    }

    pub async fn click(&self, reference: &str) -> Result<(), AgentError> {
        self.act(format!("click {reference}"), self.click_ref(reference))
            .await
    }

    async fn click_ref(&self, reference: &str) -> Result<(), AgentError> {
        let node = self.node(reference)?;
        let (x, y) = self.center(reference, node).await?;
        self.click_point(x, y).await
    }

    /// Clicks viewport coordinates in CSS pixels, for targets an outline
    /// cannot name.
    pub async fn click_at(&self, x: f64, y: f64) -> Result<(), AgentError> {
        self.act(format!("click at ({x}, {y})"), async {
            if !(x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0) {
                return Err(AgentError::Navigation(format!(
                    "({x}, {y}) is not a point in the viewport"
                )));
            }
            self.click_point(x, y).await
        })
        .await
    }

    async fn click_point(&self, x: f64, y: f64) -> Result<(), AgentError> {
        for (kind, buttons) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)] {
            let mut event = json!({"type": kind, "x": x, "y": y, "buttons": buttons});
            if kind != "mouseMoved" {
                event["button"] = json!("left");
                event["clickCount"] = json!(1);
            }
            self.target.call("Input.dispatchMouseEvent", event).await?;
        }
        self.target.settle().await
    }

    /// Replaces the field's content as a user would, so input listeners see
    /// trusted events. `submit` presses Enter afterwards.
    pub async fn type_text(
        &self,
        reference: &str,
        text: &str,
        submit: bool,
    ) -> Result<(), AgentError> {
        let mut label = format!(
            "type {reference} {:?}",
            text.chars().take(TYPED_PREVIEW).collect::<String>()
        );
        if text.chars().nth(TYPED_PREVIEW).is_some() {
            label.push('…');
        }
        if submit {
            label.push_str(" + Enter");
        }
        self.act(label, self.type_into(reference, text, submit))
            .await
    }

    async fn type_into(&self, reference: &str, text: &str, submit: bool) -> Result<(), AgentError> {
        let node = self.node(reference)?;
        self.target
            .call("DOM.focus", json!({"backendNodeId": node}))
            .await?;
        let object = self
            .target
            .call("DOM.resolveNode", json!({"backendNodeId": node}))
            .await?;
        let object_id = object
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .ok_or_else(|| response("DOM.resolveNode", "missing objectId"))?;
        self.target
            .call(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": "function() { if (typeof this.select === 'function') { this.select(); } else if (this.isContentEditable) { const range = document.createRange(); range.selectNodeContents(this); const selection = getSelection(); selection.removeAllRanges(); selection.addRange(range); } }",
                }),
            )
            .await?;
        if text.is_empty() {
            self.press_keys("Backspace").await?;
        } else {
            self.target
                .call("Input.insertText", json!({"text": text}))
                .await?;
        }
        if submit {
            self.press_keys("Enter").await?;
        }
        Ok(())
    }

    pub async fn press(&self, combo: &str) -> Result<(), AgentError> {
        self.act(format!("press {combo}"), self.press_keys(combo))
            .await
    }

    async fn press_keys(&self, combo: &str) -> Result<(), AgentError> {
        for event in keys::key_events(combo)? {
            self.target.call("Input.dispatchKeyEvent", event).await?;
        }
        self.target.settle().await
    }

    /// Scrolls the viewport, or the element under `reference`, by most of a
    /// viewport in `direction` (`up`, `down`, `left` or `right`).
    pub async fn scroll(&self, reference: Option<&str>, direction: &str) -> Result<(), AgentError> {
        let label = match reference {
            Some(reference) => format!("scroll {reference} {direction}"),
            None => format!("scroll {direction}"),
        };
        self.act(label, self.scroll_by(reference, direction)).await
    }

    async fn scroll_by(&self, reference: Option<&str>, direction: &str) -> Result<(), AgentError> {
        let metrics = self.target.call("Page.getLayoutMetrics", json!({})).await?;
        let size = |axis: &str| {
            metrics
                .pointer(&format!("/cssLayoutViewport/{axis}"))
                .and_then(Value::as_f64)
                .unwrap_or(800.0)
        };
        let (width, height) = (size("clientWidth"), size("clientHeight"));
        let (x, y) = match reference {
            Some(reference) => {
                let node = self.node(reference)?;
                self.center(reference, node).await?
            }
            None => (width / 2.0, height / 2.0),
        };
        let (dx, dy) = match direction {
            "up" => (0.0, -height * 0.8),
            "down" => (0.0, height * 0.8),
            "left" => (-width * 0.8, 0.0),
            "right" => (width * 0.8, 0.0),
            other => {
                return Err(AgentError::Navigation(format!(
                    "unknown scroll direction {other:?}"
                )));
            }
        };
        self.target
            .call(
                "Input.dispatchMouseEvent",
                json!({"type": "mouseWheel", "x": x, "y": y, "deltaX": dx, "deltaY": dy}),
            )
            .await?;
        Ok(())
    }

    pub async fn go_back(&self) -> Result<(), AgentError> {
        self.act("back".into(), self.traverse(-1)).await
    }

    pub async fn go_forward(&self) -> Result<(), AgentError> {
        self.act("forward".into(), self.traverse(1)).await
    }

    async fn traverse(&self, delta: i64) -> Result<(), AgentError> {
        let history = self
            .target
            .call("Page.getNavigationHistory", json!({}))
            .await?;
        let current = history
            .get("currentIndex")
            .and_then(Value::as_i64)
            .ok_or_else(|| response("Page.getNavigationHistory", "missing currentIndex"))?;
        let entry = usize::try_from(current + delta)
            .ok()
            .and_then(|index| history.get("entries")?.as_array()?.get(index))
            .ok_or_else(|| {
                AgentError::Refused(format!(
                    "there is no {} page in this page's history",
                    if delta < 0 { "previous" } else { "next" }
                ))
            })?;
        let id = entry
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| response("Page.getNavigationHistory", "missing entry id"))?;
        lock(&self.refs).clear();
        self.target.go_to_history_entry(id).await
    }

    pub async fn hover(&self, reference: &str) -> Result<(), AgentError> {
        self.act(format!("hover {reference}"), async {
            let node = self.node(reference)?;
            let (x, y) = self.center(reference, node).await?;
            self.target
                .call(
                    "Input.dispatchMouseEvent",
                    json!({"type": "mouseMoved", "x": x, "y": y, "buttons": 0}),
                )
                .await?;
            Ok(())
        })
        .await
    }

    /// Selects the options of a `<select>` whose value or visible label is in
    /// `values` and deselects the rest, then fires `input` and `change`.
    pub async fn select_option(
        &self,
        reference: &str,
        values: &[String],
    ) -> Result<(), AgentError> {
        self.act(
            format!("select {reference} {values:?}"),
            self.select_values(reference, values),
        )
        .await
    }

    /// Sets the files of an `<input type="file">` as a user's choice would,
    /// firing `input` and `change`. Chromium reads `files`, so callers decide
    /// which host paths may be passed.
    pub async fn upload_files(&self, reference: &str, files: &[String]) -> Result<(), AgentError> {
        self.upload_files_to(reference, files, None).await
    }

    /// When a destination was reviewed, reject an input or document that no
    /// longer matches that review before exposing any files to Chromium.
    pub async fn upload_files_to(
        &self,
        reference: &str,
        files: &[String],
        approved: Option<&UploadTarget>,
    ) -> Result<(), AgentError> {
        self.upload(
            reference,
            upload_label(reference, files),
            approved,
            false,
            || Ok(json!(files)),
        )
        .await
    }

    /// Complete all pre-send checks before handing the batch to this page's
    /// launch generation, which may have to retain it even if CDP fails.
    pub async fn upload_staged_files_to(
        &self,
        reference: &str,
        batch: UploadBatch,
        approved: Option<&UploadTarget>,
        check_regions: impl FnOnce(&UploadBatch) -> Result<(), AgentError>,
    ) -> Result<(), AgentError> {
        let label = upload_label(reference, batch.paths());
        self.upload(reference, label, approved, true, || {
            let files = json!(batch.paths());
            let inbox = self.uploads.as_ref().ok_or_else(UploadInbox::unavailable)?;
            check_regions(&batch)?;
            inbox.retain(batch)?;
            Ok(files)
        })
        .await
    }

    async fn upload(
        &self,
        reference: &str,
        label: String,
        approved: Option<&UploadTarget>,
        staged: bool,
        prepare: impl FnOnce() -> Result<Value, AgentError>,
    ) -> Result<(), AgentError> {
        self.act(label, async {
            let node = self.node(reference)?;
            if let Some(approved) = approved {
                let current = self.upload_destination(node).await?;
                if current != *approved {
                    return Err(AgentError::Refused(
                        "upload destination changed during review".into(),
                    ));
                }
            }
            self.check_file_input(reference, node).await?;
            let files = prepare()?;
            self.target
                .call(
                    "DOM.setFileInputFiles",
                    json!({"files": files, "backendNodeId": node}),
                )
                .await
                .map_err(|error| {
                    if staged {
                        // A CDP error may include the private paths in its input.
                        AgentError::Refused("Chromium did not accept the upload files".into())
                    } else {
                        error
                    }
                })?;
            self.target.settle().await
        })
        .await
    }

    /// Where the ref would receive files. Use Chromium's document-to-node
    /// mapping and security origin, not properties evaluated in the page world.
    pub async fn upload_target(&self, reference: &str) -> Result<UploadTarget, AgentError> {
        let node = self.node(reference)?;
        self.check_file_input(reference, node).await?;
        self.upload_destination(node).await
    }

    async fn check_file_input(&self, reference: &str, node: i64) -> Result<(), AgentError> {
        let description = self
            .target
            .call("DOM.describeNode", json!({"backendNodeId": node}))
            .await?;
        let dom = &description["node"];
        let attributes = dom["attributes"].as_array();
        if dom["nodeName"] == "INPUT"
            && dom["localName"] == "input"
            && attributes.is_some_and(|a| {
                let (pairs, trailing) = a.as_chunks::<2>();
                trailing.is_empty()
                    && pairs.iter().any(|[name, value]| {
                        name == "type"
                            && value
                                .as_str()
                                .is_some_and(|t| t.eq_ignore_ascii_case("file"))
                    })
            })
        {
            Ok(())
        } else {
            Err(AgentError::Refused(format!(
                "{reference} is not a file input"
            )))
        }
    }

    async fn upload_destination(&self, node: i64) -> Result<UploadTarget, AgentError> {
        let unknown = || AgentError::Refused("could not identify the upload input's frame".into());
        // DOM.Node.frameId describes frames *owned by* the node (e.g. an
        // iframe element), not the frame in which a file input resides.
        let snapshot = self
            .target
            .call("DOMSnapshot.captureSnapshot", json!({"computedStyles": []}))
            .await?;
        let owner = snapshot["documents"]
            .as_array()
            .ok_or_else(unknown)?
            .iter()
            .find(|doc| {
                doc["nodes"]["backendNodeId"]
                    .as_array()
                    .is_some_and(|nodes| nodes.iter().any(|id| id.as_i64() == Some(node)))
            })
            .ok_or_else(unknown)?;
        let string = |index: &Value| {
            let index = usize::try_from(index.as_u64()?).ok()?;
            snapshot["strings"].get(index)?.as_str()
        };
        let id = string(&owner["frameId"]).ok_or_else(unknown)?;
        let document_url = string(&owner["documentURL"]).ok_or_else(unknown)?;
        let page = self.target.call("Page.getFrameTree", json!({})).await?;
        let tree = &page["frameTree"];
        let frame = find_frame(tree, id).ok_or_else(unknown)?;
        let frame_url = frame["url"].as_str().ok_or_else(unknown)?;
        let frame_fragment = frame["urlFragment"].as_str().unwrap_or_default();
        // Snapshot and frame-tree calls can straddle a navigation. Do not
        // associate the old DOM snapshot with a different frame URL.
        if document_url != frame_url && document_url != format!("{frame_url}{frame_fragment}") {
            return Err(unknown());
        }
        Ok(UploadTarget {
            page_url: tree["frame"]["url"]
                .as_str()
                .ok_or_else(unknown)?
                .to_owned(),
            frame_url: document_url.to_owned(),
            frame_origin: frame["securityOrigin"]
                .as_str()
                .ok_or_else(unknown)?
                .to_owned(),
            frame_id: id.to_owned(),
            loader_id: frame["loaderId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(unknown)?
                .to_owned(),
            node,
        })
    }

    async fn select_values(&self, reference: &str, values: &[String]) -> Result<(), AgentError> {
        let node = self.node(reference)?;
        let object = self
            .target
            .call("DOM.resolveNode", json!({"backendNodeId": node}))
            .await?;
        let object_id = object
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .ok_or_else(|| response("DOM.resolveNode", "missing objectId"))?;
        let outcome = self
            .target
            .call(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": SELECT_OPTIONS,
                    "arguments": [{"value": values}],
                    "returnByValue": true,
                }),
            )
            .await?;
        if let Some(exception) = outcome.get("exceptionDetails") {
            return Err(response("Runtime.callFunctionOn", &exception.to_string()));
        }
        match outcome.pointer("/result/value").and_then(Value::as_str) {
            Some(refusal) => Err(AgentError::Refused(format!("{reference}: {refusal}"))),
            None => Ok(()),
        }
    }

    /// PNG of the visible viewport.
    pub async fn screenshot(&self) -> Result<Vec<u8>, AgentError> {
        self.logged("screenshot".into(), self.capture()).await
    }

    async fn capture(&self) -> Result<Vec<u8>, AgentError> {
        let shot = self
            .target
            .call("Page.captureScreenshot", json!({"format": "png"}))
            .await?;
        let data = shot
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| response("Page.captureScreenshot", "missing data"))?;
        STANDARD
            .decode(data)
            .map_err(|error| response("Page.captureScreenshot", &error.to_string()))
    }

    fn node(&self, reference: &str) -> Result<i64, AgentError> {
        reference
            .strip_prefix('e')
            .and_then(|id| id.parse().ok())
            .filter(|id| lock(&self.refs).contains(id))
            .ok_or_else(|| AgentError::UnknownRef(reference.to_owned()))
    }

    async fn center(&self, reference: &str, node: i64) -> Result<(f64, f64), AgentError> {
        self.target
            .call("DOM.scrollIntoViewIfNeeded", json!({"backendNodeId": node}))
            .await?;
        let quads = self
            .target
            .call("DOM.getContentQuads", json!({"backendNodeId": node}))
            .await?;
        quads
            .get("quads")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|quad| {
                let points: Vec<f64> = quad.as_array()?.iter().filter_map(Value::as_f64).collect();
                (points.len() == 8).then_some(points)
            })
            .find(|points| area(points) > 1.0)
            .map(|points| {
                let x = points.iter().step_by(2).sum::<f64>() / 4.0;
                let y = points.iter().skip(1).step_by(2).sum::<f64>() / 4.0;
                (x, y)
            })
            .ok_or_else(|| AgentError::NotVisible(reference.to_owned()))
    }
}

fn area(points: &[f64]) -> f64 {
    let twice: f64 = (0..4)
        .map(|i| {
            let j = (i + 1) % 4;
            points[2 * i] * points[2 * j + 1] - points[2 * j] * points[2 * i + 1]
        })
        .sum();
    twice.abs() / 2.0
}

fn response(method: &str, detail: &str) -> AgentError {
    AgentError::Response {
        method: method.to_owned(),
        detail: detail.to_owned(),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<(String, Value)>>,
        responses: Mutex<std::collections::HashMap<&'static str, Value>>,
    }

    #[async_trait::async_trait]
    impl CdpTarget for Recorder {
        async fn call(&self, method: &str, params: Value) -> Result<Value, AgentError> {
            lock(&self.calls).push((method.to_owned(), params));
            if let Some(response) = lock(&self.responses).get(method) {
                return Ok(response.clone());
            }
            Ok(match method {
                "Accessibility.getFullAXTree" => json!({"nodes": [{
                    "nodeId": "1", "role": {"value": "button"}, "name": {"value": "Go"},
                    "backendDOMNodeId": 7
                }]}),
                "DOM.getContentQuads" => json!({"quads": [[10, 20, 30, 20, 30, 40, 10, 40]]}),
                "DOM.resolveNode" => json!({"object": {"objectId": "obj-7"}}),
                "Page.getNavigationHistory" => json!({
                    "currentIndex": 1,
                    "entries": [{"id": 10, "url": "https://a.test/"}, {"id": 11, "url": "https://b.test/"}],
                }),
                _ => json!({}),
            })
        }

        async fn navigate(&self, url: &str) -> Result<(), AgentError> {
            lock(&self.calls).push(("navigate".into(), json!(url)));
            Ok(())
        }
    }

    fn methods(recorder: &Recorder) -> Vec<String> {
        lock(&recorder.calls)
            .iter()
            .map(|(method, _)| method.clone())
            .collect()
    }

    #[tokio::test]
    async fn refs_from_the_latest_snapshot_drive_trusted_input() {
        let target = Arc::new(Recorder::default());
        let page = PageAgent::new(target.clone());
        assert!(matches!(
            page.click("e7").await,
            Err(AgentError::UnknownRef(_))
        ));

        page.snapshot().await.unwrap();
        lock(&target.calls).clear();
        page.click("e7").await.unwrap();
        page.type_text("e7", "hello", true).await.unwrap();

        assert_eq!(
            methods(&target),
            [
                "DOM.scrollIntoViewIfNeeded",
                "DOM.getContentQuads",
                "Input.dispatchMouseEvent",
                "Input.dispatchMouseEvent",
                "Input.dispatchMouseEvent",
                "DOM.focus",
                "DOM.resolveNode",
                "Runtime.callFunctionOn",
                "Input.insertText",
                "Input.dispatchKeyEvent",
                "Input.dispatchKeyEvent",
            ]
        );
        let calls = lock(&target.calls).clone();
        assert_eq!(calls[3].1["x"], 20.0);
        assert_eq!(calls[3].1["y"], 30.0);
        assert_eq!(calls[8].1["text"], "hello");

        page.navigate("https://example.test/").await.unwrap();
        assert!(matches!(
            page.click("e7").await,
            Err(AgentError::UnknownRef(_))
        ));
    }

    #[tokio::test]
    async fn activity_keeps_recent_actions_with_outcomes_and_refused_requests() {
        let page = PageAgent::new(Arc::new(Recorder::default()));

        page.navigate("https://example.test/").await.unwrap();
        page.click("e7").await.unwrap_err();
        page.snapshot().await.unwrap();
        page.type_text("e7", &"x".repeat(TYPED_PREVIEW + 1), true)
            .await
            .unwrap();
        page.record_blocked("https://tracker.test/ (refused)".into());

        let activity = page.activity();
        let action = |label: &str| Activity::Action {
            label: label.into(),
            error: None,
        };
        assert_eq!(activity[0], action("navigate https://example.test/"));
        assert!(
            matches!(&activity[1], Activity::Action { label, error: Some(_) } if label == "click e7")
        );
        assert_eq!(activity[2], action("snapshot"));
        assert_eq!(
            activity[3],
            action(&format!("type e7 {:?}… + Enter", "x".repeat(TYPED_PREVIEW)))
        );
        assert_eq!(
            activity[4],
            Activity::Blocked("https://tracker.test/ (refused)".into())
        );
        assert_eq!(activity.len(), 5, "inner key presses are not logged twice");
        assert_eq!(page.take_blocked().len(), 1);
        assert_eq!(
            page.activity().len(),
            5,
            "draining blocked keeps the history"
        );
    }

    #[tokio::test]
    async fn click_at_sends_a_trusted_click_at_the_point() {
        let target = Arc::new(Recorder::default());
        let page = PageAgent::new(target.clone());

        page.click_at(40.0, 12.5).await.unwrap();
        let refused = page.click_at(f64::NAN, 1.0).await;

        let calls = lock(&target.calls).clone();
        assert_eq!(calls.len(), 3);
        for (method, params) in &calls {
            assert_eq!(method, "Input.dispatchMouseEvent");
            assert_eq!(
                (params["x"].as_f64(), params["y"].as_f64()),
                (Some(40.0), Some(12.5))
            );
        }
        assert_eq!(calls[1].1["type"], "mousePressed");
        assert!(matches!(refused, Err(AgentError::Navigation(_))));
        assert!(matches!(
            page.activity().last(),
            Some(Activity::Action { label, error: Some(_) }) if label == "click at (NaN, 1)"
        ));
    }

    #[tokio::test]
    async fn history_moves_one_entry_and_refuses_past_either_end() {
        let target = Arc::new(Recorder::default());
        let page = PageAgent::new(target.clone());
        page.snapshot().await.unwrap();

        page.go_back().await.unwrap();
        let past_end = page.go_forward().await;

        let calls = lock(&target.calls).clone();
        let moved: Vec<_> = calls
            .iter()
            .filter(|(method, _)| method == "Page.navigateToHistoryEntry")
            .map(|(_, params)| params["entryId"].clone())
            .collect();
        assert_eq!(moved, [json!(10)]);
        assert!(
            matches!(&past_end, Err(AgentError::Refused(reason)) if reason.contains("no next page")),
            "{past_end:?}"
        );
        assert!(matches!(
            page.click("e7").await,
            Err(AgentError::UnknownRef(_))
        ));
    }

    #[tokio::test]
    async fn hover_moves_the_mouse_onto_the_element_without_pressing() {
        let target = Arc::new(Recorder::default());
        let page = PageAgent::new(target.clone());
        page.snapshot().await.unwrap();
        lock(&target.calls).clear();

        page.hover("e7").await.unwrap();

        let calls = lock(&target.calls).clone();
        let (method, event) = calls.last().unwrap();
        assert_eq!(method, "Input.dispatchMouseEvent");
        assert_eq!(event["type"], "mouseMoved");
        assert_eq!(
            (event["x"].as_f64(), event["y"].as_f64()),
            (Some(20.0), Some(30.0))
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(method, _)| method == "Input.dispatchMouseEvent")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn select_option_hands_the_values_to_the_element_and_reports_its_refusal() {
        let target = Arc::new(Recorder::default());
        let page = PageAgent::new(target.clone());
        page.snapshot().await.unwrap();

        page.select_option("e7", &["Large".into()]).await.unwrap();
        lock(&target.responses).insert(
            "Runtime.callFunctionOn",
            json!({"result": {"type": "string", "value": "takes exactly one value"}}),
        );
        let refused = page.select_option("e7", &[]).await;

        let calls = lock(&target.calls).clone();
        let (_, call) = calls
            .iter()
            .find(|(method, _)| method == "Runtime.callFunctionOn")
            .unwrap();
        assert_eq!(call["objectId"], "obj-7");
        assert_eq!(call["arguments"], json!([{"value": ["Large"]}]));
        assert_eq!(call["returnByValue"], true);
        assert!(
            matches!(&refused, Err(AgentError::Refused(reason)) if reason == "e7: takes exactly one value"),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn dialogs_are_dismissed_unless_answered_for_the_next_action() {
        let page = PageAgent::new(Arc::new(Recorder::default()));
        let dismiss = DialogAnswer {
            accept: false,
            prompt_text: None,
        };
        let accept = DialogAnswer {
            accept: true,
            prompt_text: None,
        };

        let alert = page.on_dialog(DialogKind::Alert, None);
        let leave = page.on_dialog(DialogKind::BeforeUnload, None);
        let unanswered = page.on_dialog(DialogKind::Confirm, None);
        page.answer_next_dialog(DialogAnswer {
            accept: true,
            prompt_text: Some("private-answer".into()),
        });
        let answered = page.on_dialog(DialogKind::Prompt, Some("private-default-prompt"));
        let consumed = page.on_dialog(DialogKind::Confirm, None);
        page.answer_next_dialog(accept.clone());
        let kept_default = page.on_dialog(DialogKind::Prompt, Some("private-default-prompt"));
        page.answer_next_dialog(accept.clone());
        let accepted = page.on_dialog(DialogKind::Confirm, None);
        page.answer_next_dialog(accept.clone());
        page.click_at(1.0, 1.0).await.unwrap();
        let expired = page.on_dialog(DialogKind::Confirm, None);

        assert_eq!((alert, leave), (accept.clone(), accept.clone()));
        assert_eq!(unanswered, dismiss);
        assert_eq!(
            answered,
            DialogAnswer {
                accept: true,
                prompt_text: Some("private-answer".into())
            }
        );
        assert_eq!(consumed, dismiss, "an answer covers one dialog");
        assert_eq!(
            kept_default.prompt_text.as_deref(),
            Some("private-default-prompt")
        );
        assert_eq!(accepted, accept);
        assert_eq!(expired, dismiss, "an answer covers only the next action");
        let dialogs = page.take_dialogs();
        assert_eq!(
            dialogs,
            [
                "alert (closed)",
                "beforeunload (left the page)",
                "confirm (dismissed)",
                "prompt (accepted)",
                "confirm (dismissed)",
                "prompt (accepted)",
                "confirm (accepted)",
                "confirm (dismissed)",
            ]
        );
        assert!(page.take_dialogs().is_empty());
        let activity_dialogs = page
            .activity()
            .into_iter()
            .filter_map(|entry| match entry {
                Activity::Dialog(dialog) => Some(dialog),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(activity_dialogs, dialogs);
        assert!(
            activity_dialogs
                .iter()
                .all(|dialog| !dialog.contains("private")),
            "{activity_dialogs:?}"
        );
    }

    #[tokio::test]
    async fn upload_sets_the_files_of_the_ref_input() {
        let target = Arc::new(Recorder::default());
        let page = PageAgent::new(target.clone());
        let files = ["/work/report.pdf".to_owned(), "/work/notes.txt".to_owned()];
        assert!(matches!(
            page.upload_files("e7", &files).await,
            Err(AgentError::UnknownRef(_))
        ));
        page.snapshot().await.unwrap();
        lock(&target.calls).clear();

        lock(&target.responses).insert("DOM.describeNode", json!({"node": {"nodeName": "BUTTON"}}));
        assert!(matches!(
            page.upload_files("e7", &files).await,
            Err(AgentError::Refused(_))
        ));
        assert!(
            !lock(&target.calls)
                .iter()
                .any(|(method, _)| method == "DOM.setFileInputFiles")
        );
        lock(&target.responses).insert(
            "DOM.describeNode",
            json!({"node": {"nodeName":"INPUT", "localName":"input", "attributes":["type", "FILE"]}}),
        );
        page.upload_files("e7", &files).await.unwrap();

        let calls: Vec<_> = lock(&target.calls)
            .iter()
            .filter(|(method, _)| method == "DOM.setFileInputFiles")
            .cloned()
            .collect();
        assert_eq!(
            calls,
            [(
                "DOM.setFileInputFiles".to_owned(),
                json!({"files": files, "backendNodeId": 7})
            )]
        );
        assert!(matches!(
            page.activity().last(),
            Some(Activity::Action { label, error: None }) if label == r#"upload e7 ["report.pdf", "notes.txt"]"#
        ));
    }

    #[tokio::test]
    async fn upload_target_uses_native_document_and_revalidates_it_at_dispatch() {
        let target = Arc::new(Recorder::default());
        let page = PageAgent::new(target.clone());
        page.snapshot().await.unwrap();
        lock(&target.calls).clear();
        lock(&target.responses).extend([
            ("Runtime.callFunctionOn", json!({"result": {"value": "https://impostor.test/"}})),
            ("DOM.describeNode", json!({"node": {"nodeName":"INPUT", "localName":"input", "attributes":["type", "file"]}})),
            ("DOMSnapshot.captureSnapshot", json!({
                "strings": ["subframe", "https://forms.test/upload"],
                "documents": [{"frameId": 0, "documentURL": 1, "nodes": {"backendNodeId": [1, 7]}}],
            })),
        ]);
        assert!(matches!(
            page.upload_target("e7").await,
            Err(AgentError::Refused(_))
        ));
        let set_tree =
            |loader| {
                lock(&target.responses).insert("Page.getFrameTree", json!({"frameTree": {
                "frame": {"id":"main", "url":"https://site.test/apply"},
                "childFrames": [{"frame": {"id":"subframe", "url":"https://forms.test/upload",
                    "securityOrigin":"https://forms.test", "loaderId":loader}}],
            }}));
            };
        set_tree("before");
        let approved = page.upload_target("e7").await.unwrap();
        assert_eq!(approved.page_url, "https://site.test/apply");
        assert_eq!(approved.frame_url, "https://forms.test/upload");
        assert_eq!(approved.frame_origin, "https://forms.test");

        set_tree("after");
        assert!(matches!(
            page.upload_files_to("e7", &["file.txt".into()], Some(&approved))
                .await,
            Err(AgentError::Refused(_))
        ));
        assert!(!lock(&target.calls).iter().any(|(method, _)| matches!(
            method.as_str(),
            "DOM.setFileInputFiles" | "Runtime.callFunctionOn" | "Runtime.evaluate"
        )));
    }
}
