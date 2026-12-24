//! The state of one preview: the artifact's verified page, the local renderer tab it runs in,
//! what is waiting to be sent for it and what it answered.
use std::{collections::VecDeque, time::Instant};

use renderer_ipc::Viewport;
use workbench_protocol::namespaces::artifacts::ArtifactRef;

use super::{
    super::super::local_preview::Tab,
    frame::{DecodeJob, Picture},
    input::{InputQueue, Translator},
};

pub(super) type PreviewId = u64;

/// Longest text of an inspection result, in bytes.
pub(super) const MAX_RESULT_BYTES: usize = 32 * 1024;
/// Entries of the blocked-request and dialog notices that are shown.
pub(super) const MAX_NOTICES: usize = 64;
pub(super) const MAX_NOTICE_CHARS: usize = 512;
/// How much of the page's source the fallback shows, as in the artifact's own source view.
pub(super) const MAX_SOURCE_BYTES: usize = 256 * 1024;
pub(super) const MAX_SOURCE_LINE_CHARS: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Phase {
    /// The artifact is known; its page is read one at a time.
    Waiting,
    /// The complete page is being read from the core (the read's id).
    Reading(u64),
    /// The verified page is held; the local renderer is asked for it at the next pass.
    Starting,
    /// The local renderer was asked and has not answered.
    Opening,
    Open,
    /// Gone for good: opening it again is the user's decision.
    Lost(String),
    /// No renderer can show it here (no CEF, helper or bundle): the reason and the page's
    /// source are shown, and nothing else runs it.
    Unavailable(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::core_client) enum InspectKind {
    Layout,
    Accessibility,
    Document,
}

impl InspectKind {
    pub const ALL: [Self; 3] = [Self::Layout, Self::Accessibility, Self::Document];
    pub fn label(self) -> &'static str {
        match self {
            Self::Layout => "Layout",
            Self::Accessibility => "Accessibility",
            Self::Document => "DOM",
        }
    }
    pub fn method(self) -> &'static str {
        match self {
            Self::Layout => "Page.getLayoutMetrics",
            Self::Accessibility => "Accessibility.getFullAXTree",
            Self::Document => "DOM.getDocument",
        }
    }
    pub fn params(self) -> serde_json::Value {
        match self {
            Self::Document => serde_json::json!({ "depth": 2 }),
            _ => serde_json::json!({}),
        }
    }
}

/// What the user asked for; one at a time goes to the tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Capture,
    Notices,
    Inspect(InspectKind),
}

pub(super) enum Capture {
    Idle,
    /// The operation is running (the PNG is not here yet).
    Receiving,
    Decoding(DecodeJob),
    Failed(String),
}

#[derive(Debug, Clone, Default)]
pub(super) struct Notices {
    pub blocked: Vec<String>,
    pub dialogs: Vec<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Inspection {
    pub label: &'static str,
    pub text: String,
    pub truncated: bool,
}

/// The bounded head of a page's source, as lines.
pub(super) struct Source {
    pub lines: Vec<String>,
    pub cut: bool,
}

impl Source {
    /// The head of a page: at most [`MAX_SOURCE_BYTES`] of `html` (the page may have been cut
    /// to that before, which `cut` says), and never cut inside a character.
    pub fn head(html: &[u8], cut: bool) -> Self {
        let mut cut = cut || html.len() > MAX_SOURCE_BYTES;
        let html = &html[..html.len().min(MAX_SOURCE_BYTES)];
        let html = match std::str::from_utf8(html) {
            // A character split by the cut at the end is left out, not shown as a replacement.
            Err(error) if error.error_len().is_none() => &html[..error.valid_up_to()],
            _ => html,
        };
        let text = String::from_utf8_lossy(html);
        let text = &*text;
        let lines = text
            .lines()
            .map(
                |line| match line.char_indices().nth(MAX_SOURCE_LINE_CHARS) {
                    Some((end, _)) => {
                        cut = true;
                        format!("{}…", &line[..end])
                    }
                    None => line.to_owned(),
                },
            )
            .collect();
        Self { lines, cut }
    }
}

pub(super) struct Preview {
    pub id: PreviewId,
    pub artifact: ArtifactRef,
    pub title: String,
    pub phase: Phase,
    /// The verified page until the local renderer takes it.
    pub page: Option<Vec<u8>>,
    /// The head of the page (bytes, and whether the page was longer), kept until the renderer
    /// shows it: the fallback needs it.
    pub head: Option<(Vec<u8>, bool)>,
    pub source: Option<Source>,
    pub tab: Option<Tab>,
    /// The page size the renderer last confirmed.
    pub viewport: Option<Viewport>,
    pub picture: Picture,
    /// CSS size of the frame on screen (a frame has one pixel per CSS pixel).
    pub shown: Option<[u32; 2]>,
    pub visible: bool,
    /// What the tab was last told about being shown.
    pub told_visible: bool,
    pub want_viewport: Option<Viewport>,
    /// The size a resize was last asked for, until the renderer confirms it.
    pub resize_sent: Option<Viewport>,
    pub last_resize: Option<Instant>,
    pub input: InputQueue,
    pub translator: Translator,
    pub focused: bool,
    pub actions: VecDeque<Action>,
    /// The action the tab was given and has not answered.
    pub in_flight: Option<Action>,
    pub capture: Capture,
    pub capture_picture: Picture,
    pub notices: Option<Notices>,
    pub inspection: Option<Inspection>,
    pub status: Option<String>,
    /// The height the results under the page took when last drawn, which the page leaves them.
    pub trailing: f32,
}

impl Preview {
    /// Whether anything of Capture, Notices or Inspect is to be shown under the page.
    pub fn has_results(&self) -> bool {
        !matches!(self.capture, Capture::Idle)
            || self.capture_picture.texture().is_some()
            || self.notices.is_some()
            || self.inspection.is_some()
    }

    pub fn new(id: PreviewId, artifact: ArtifactRef) -> Self {
        let title = artifact.artifact_id.clone();
        Self {
            id,
            artifact,
            title,
            phase: Phase::Waiting,
            page: None,
            head: None,
            source: None,
            tab: None,
            viewport: None,
            picture: Picture::default(),
            shown: None,
            visible: false,
            told_visible: false,
            want_viewport: None,
            resize_sent: None,
            last_resize: None,
            input: InputQueue::default(),
            translator: Translator::default(),
            focused: false,
            actions: VecDeque::new(),
            in_flight: None,
            capture: Capture::Idle,
            capture_picture: Picture::default(),
            notices: None,
            inspection: None,
            status: None,
            trailing: 0.0,
        }
    }

    pub fn is_open(&self) -> bool {
        self.phase == Phase::Open
    }

    /// Ends what ran for this preview: the tab (which closes its helper session), the
    /// pictures, unsent input and a capture on its way.
    pub fn drop_page(&mut self) {
        self.tab = None;
        self.page = None;
        self.viewport = None;
        self.resize_sent = None;
        self.picture.clear();
        self.shown = None;
        self.visible = false;
        self.told_visible = false;
        self.input.clear();
        self.translator = Translator::default();
        self.actions.clear();
        self.in_flight = None;
        self.capture = Capture::Idle;
        self.capture_picture.clear();
    }

    pub fn queue(&mut self, action: Action) {
        const MAX_ACTIONS: usize = 8;
        if self.actions.len() < MAX_ACTIONS && !self.actions.contains(&action) {
            self.actions.push_back(action);
        }
    }
}

/// `text` cut to at most `max` bytes on a character boundary.
pub(super) fn bounded(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_owned(), false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

/// Notice lines as shown: a bounded number of bounded lines.
pub(super) fn bounded_lines(lines: &[String]) -> (Vec<String>, bool) {
    let mut cut = lines.len() > MAX_NOTICES;
    let shown = lines
        .iter()
        .take(MAX_NOTICES)
        .map(|line| {
            let (text, truncated) = bounded(line, MAX_NOTICE_CHARS);
            cut |= truncated;
            text
        })
        .collect();
    (shown, cut)
}
