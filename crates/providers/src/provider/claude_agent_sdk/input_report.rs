//! The record of what became of a user's images on their way to the model.
//!
//! The host's message keeps the original. The Claude Code process may re-encode a large image
//! before it reaches the API, and it replays the input it took (under the message UUID the
//! bridge chose), so the replay is the one observation of what it recorded. The bridge reports
//! it next to what it handed to the SDK; the host adds what it sent. Nothing here is inferred
//! from a size: a conversion is reported only when the replay shows one, and an input whose
//! replay never came is reported as unobserved.

use std::sync::Arc;

use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventBus, event::diagnostic_codes};

use super::protocol::BlockSummary;

const SOURCE: &str = "providers.claude_agent_sdk";

/// The images of the turn input the host just sent, until the CLI's replay of it is seen.
pub(super) struct ImageWatch {
    run_id: String,
    bus: Option<Arc<EventBus>>,
    /// The input ID and the host's summary of its blocks, when it has an image.
    awaited: Option<(String, Vec<BlockSummary>)>,
}

impl ImageWatch {
    pub(super) fn new(run_id: &str, bus: Option<Arc<EventBus>>) -> Self {
        Self {
            run_id: run_id.to_owned(),
            bus,
            awaited: None,
        }
    }

    /// Watches the replay of `input_id`, if `sent` has an image in it.
    pub(super) fn expect(&mut self, input_id: &str, sent: &[BlockSummary]) {
        self.awaited = sent
            .iter()
            .any(|block| block.kind == "image")
            .then(|| (input_id.to_owned(), sent.to_vec()));
    }

    /// The bridge reports the replay of a turn input. A report for an input the host is not
    /// waiting on is logged and left out: it is a record, and nothing is answered by it.
    pub(super) fn observed(
        &mut self,
        input_id: &str,
        uuid: &str,
        sent: &[BlockSummary],
        replayed: &[BlockSummary],
    ) {
        let Some((awaited, host)) = self.awaited.take_if(|(awaited, _)| awaited == input_id) else {
            tracing::warn!(
                run = %self.run_id,
                input_id,
                "the bridge reported the replay of an input the host was not watching"
            );
            return;
        };
        let (severity, detail) = describe(&awaited, uuid, &host, sent, replayed);
        tracing::info!(run = %self.run_id, %detail, "user image delivery");
        self.emit(severity, detail);
    }

    /// The turn ended. An image whose replay was never seen is reported as such: whether the
    /// CLI changed it is unknown, and not guessed.
    pub(super) fn finish(&mut self) {
        let Some((input_id, host)) = self.awaited.take() else {
            return;
        };
        let images = host.iter().filter(|block| block.kind == "image").count();
        let detail = format!(
            "user input {input_id}: the CLI's replay of {images} image(s) was not observed, so \
             whether it changed them is unknown"
        );
        tracing::warn!(run = %self.run_id, %detail, "user image delivery");
        self.emit(DiagnosticSeverity::Warning, detail);
    }

    fn emit(&self, severity: DiagnosticSeverity, detail: String) {
        let Some(bus) = &self.bus else {
            return;
        };
        bus.emit(Event::new(DiagnosticEvent {
            source: SOURCE.into(),
            severity,
            code: diagnostic_codes::PROVIDER_USER_IMAGE_DELIVERY.into(),
            detail,
            run_id: Some(self.run_id.clone()),
            thread_id: None,
            call_id: None,
        }));
    }
}

/// A block as the line names it: MIME type, bytes and the start of its SHA-256, which is
/// enough to tell two images apart and nothing from which one could be rebuilt.
fn named(block: &BlockSummary) -> String {
    let sha = block
        .sha256
        .as_deref()
        .map(|sha| format!(" sha256:{}", &sha[..sha.len().min(12)]))
        .unwrap_or_default();
    format!(
        "{} {} B{sha}",
        block.mime_type.as_deref().unwrap_or("?"),
        block.bytes
    )
}

/// One line: per image, its position, MIME type and bytes as the host sent them and as the
/// CLI replayed them, and whether the bridge got what the host sent. A warning when the CLI
/// changed an image or the sides disagree.
fn describe(
    input_id: &str,
    uuid: &str,
    host: &[BlockSummary],
    sent: &[BlockSummary],
    replayed: &[BlockSummary],
) -> (DiagnosticSeverity, String) {
    let mut notable = false;
    let received = host == sent;
    notable |= !received;
    let paired = replayed.len() == host.len()
        && host
            .iter()
            .zip(replayed)
            .all(|(before, after)| before.kind == after.kind);
    let images: Vec<String> = host
        .iter()
        .enumerate()
        .filter(|(_, block)| block.kind == "image")
        .map(|(index, block)| {
            let Some(after) = replayed.get(index).filter(|_| paired) else {
                notable = true;
                return format!("#{index} {} -> not paired", named(block));
            };
            let same = after.mime_type == block.mime_type && after.sha256 == block.sha256;
            notable |= !same;
            format!(
                "#{index} {} -> {} ({})",
                named(block),
                named(after),
                if same {
                    "unchanged"
                } else {
                    "changed by the CLI"
                }
            )
        })
        .collect();
    let mut detail = format!(
        "user input {input_id} (message {uuid}): {}; the bridge {}",
        images.join("; "),
        if received {
            "got the host's blocks exactly"
        } else {
            "got other blocks than the host sent"
        }
    );
    if !paired {
        detail.push_str(&format!(
            "; the replay has {} blocks for {} sent, so they cannot be paired",
            replayed.len(),
            host.len()
        ));
    }
    let severity = if notable {
        DiagnosticSeverity::Warning
    } else {
        DiagnosticSeverity::Info
    };
    (severity, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(bytes: usize) -> BlockSummary {
        BlockSummary {
            kind: "text".into(),
            mime_type: None,
            bytes,
            sha256: None,
        }
    }

    fn image(mime: &str, bytes: usize, sha: &str) -> BlockSummary {
        BlockSummary {
            kind: "image".into(),
            mime_type: Some(mime.into()),
            bytes,
            sha256: Some(sha.into()),
        }
    }

    fn watch() -> (ImageWatch, event_bus::EventReceiver) {
        let bus = Arc::new(EventBus::new(16));
        let events = bus.subscribe();
        (ImageWatch::new("run-1", Some(bus)), events)
    }

    fn diagnostics(events: &mut event_bus::EventReceiver) -> Vec<DiagnosticEvent> {
        let (drained, lag) = events.drain_pending_snapshot_counting_lag();
        assert_eq!(lag, 0);
        drained
            .into_iter()
            .filter_map(|event| match event.kind {
                event_bus::EventKind::Diagnostic(diagnostic) => Some(diagnostic),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn an_image_kept_as_sent_is_an_info_record_with_position_mime_and_bytes() {
        let (mut watch, mut events) = watch();
        let host = [text(4), image("image/png", 70, "aa"), text(5)];
        watch.expect("t1", &host);
        watch.observed("t1", "uuid-1", &host, &host);
        watch.finish();
        let shown = diagnostics(&mut events);
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert_eq!(shown[0].severity, DiagnosticSeverity::Info);
        assert_eq!(
            shown[0].code,
            diagnostic_codes::PROVIDER_USER_IMAGE_DELIVERY
        );
        assert_eq!(shown[0].run_id.as_deref(), Some("run-1"));
        assert_eq!(
            shown[0].detail,
            "user input t1 (message uuid-1): #1 image/png 70 B sha256:aa -> image/png 70 B sha256:aa \
             (unchanged); the bridge got the host's blocks exactly"
        );
    }

    #[test]
    fn a_reencoded_image_is_a_warning_naming_both_mime_types_and_sizes() {
        let (mut watch, mut events) = watch();
        let host = [text(4), image("image/png", 3_932_160, "aa"), text(5)];
        let replayed = [text(4), image("image/jpeg", 611_203, "bb"), text(5)];
        watch.expect("t2", &host);
        watch.observed("t2", "uuid-2", &host, &replayed);
        let shown = diagnostics(&mut events);
        assert_eq!(shown[0].severity, DiagnosticSeverity::Warning);
        assert!(
            shown[0].detail.contains(
                "#1 image/png 3932160 B sha256:aa -> image/jpeg 611203 B sha256:bb (changed by the CLI)"
            ),
            "{}",
            shown[0].detail
        );
    }

    #[test]
    fn a_same_size_image_with_other_content_is_still_changed() {
        let (mut watch, mut events) = watch();
        let host = [image("image/png", 70, "aa")];
        watch.expect("t3", &host);
        watch.observed("t3", "u", &host, &[image("image/png", 70, "bb")]);
        let shown = diagnostics(&mut events);
        assert_eq!(shown[0].severity, DiagnosticSeverity::Warning);
        assert!(shown[0].detail.contains("(changed by the CLI)"));
    }

    #[test]
    fn what_the_bridge_got_is_checked_against_what_the_host_sent() {
        let (mut watch, mut events) = watch();
        let host = [image("image/png", 70, "aa")];
        let got = [image("image/png", 70, "cc")];
        watch.expect("t4", &host);
        watch.observed("t4", "u", &got, &host);
        let shown = diagnostics(&mut events);
        assert_eq!(shown[0].severity, DiagnosticSeverity::Warning);
        assert!(
            shown[0]
                .detail
                .contains("got other blocks than the host sent")
        );
    }

    #[test]
    fn a_replay_that_cannot_be_paired_is_reported_not_guessed() {
        let (mut watch, mut events) = watch();
        let host = [text(4), image("image/png", 70, "aa")];
        watch.expect("t5", &host);
        watch.observed("t5", "u", &host, &[image("image/png", 70, "aa")]);
        let shown = diagnostics(&mut events);
        assert_eq!(shown[0].severity, DiagnosticSeverity::Warning);
        assert!(
            shown[0]
                .detail
                .contains("#1 image/png 70 B sha256:aa -> not paired")
        );
        assert!(shown[0].detail.contains("1 blocks for 2 sent"));
    }

    #[test]
    fn an_image_whose_replay_never_came_is_unobserved_and_text_alone_is_silent() {
        let (mut watch, mut events) = watch();
        watch.expect("t6", &[image("image/png", 70, "aa")]);
        watch.finish();
        watch.expect("t7", &[text(5)]);
        watch.finish();
        let shown = diagnostics(&mut events);
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert_eq!(shown[0].severity, DiagnosticSeverity::Warning);
        assert!(shown[0].detail.contains("was not observed"));
    }

    #[test]
    fn a_replay_for_an_input_the_host_was_not_watching_is_left_out() {
        let (mut watch, mut events) = watch();
        watch.expect("t8", &[text(5)]);
        watch.observed("t8", "u", &[text(5)], &[text(5)]);
        watch.expect("t9", &[image("image/png", 70, "aa")]);
        watch.observed("t0", "u", &[], &[]);
        assert!(diagnostics(&mut events).is_empty());
        watch.finish();
        assert_eq!(diagnostics(&mut events).len(), 1, "t9 is still awaited");
    }
}
