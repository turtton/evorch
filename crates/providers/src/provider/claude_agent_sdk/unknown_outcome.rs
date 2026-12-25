//! A request whose outcome is unknown (ADR 0048): one that failed after its first write and
//! that no confirmed refusal explains may have reached the model, so it is neither sent again nor
//! offered to another member. [`convert`] turns the failure into the one error routing never
//! moves on from (a [`ProviderError::Request`]) and tags it, after the observer has been told
//! what really happened (see `drive`).

use super::client::unavailable;
use crate::ProviderError;

/// What every converted error carries, once, within the first 500 characters of its display
/// (what the run's terminal reason keeps of the provider's text).
pub(super) const OUTCOME_UNKNOWN_TAG: &str = "[sdk_outcome_unknown:";

/// The wording of a release whose outcome is unknown (the text tests and the lead recognize).
pub(super) const REJECTION_UNKNOWN: &str =
    "after an SDK rejection has an unknown outcome; it is not sent again";

/// How much of a provider's text the run's terminal reason keeps.
const DISPLAY_BUDGET: usize = 500;
/// What `ProviderError::Request`'s display puts before its text.
const REQUEST_PREFIX: &str = "request failed: ";
/// What `unavailable` puts before its text.
const SDK_PREFIX: &str = "Claude Agent SDK backend: ";

/// Which request left its outcome unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Unknown {
    /// An ordinary turn.
    Turn,
    /// The results of a tool batch (and the input queued with them).
    Results,
    /// The one release of a held rejected batch.
    Release,
    /// The first request of a summary boundary (B), after `checkpoint`.
    FirstRequest { checkpoint: String },
}

impl Unknown {
    const fn kind(&self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Results => "results",
            Self::Release => "release",
            Self::FirstRequest { .. } => "first_request",
        }
    }

    fn tag(&self) -> String {
        format!("{OUTCOME_UNKNOWN_TAG} {}]", self.kind())
    }
}

/// Whether the API itself refused the request before any output of it was seen: a 400 to 403
/// names a request it did not process, so the model did nothing and another member may be tried.
pub(super) const fn api_refused(api_error_status: Option<u16>, output_seen: bool) -> bool {
    !output_seen && matches!(api_error_status, Some(400..=403))
}

/// The CLI's own text of a failed turn, only where it is the text of a confirmed refusal of an
/// ordinary request. Anywhere else the outcome is unknown and the text is not kept.
pub(super) fn shown_error_text(
    ordinary: bool,
    api_error_status: Option<u16>,
    output_seen: bool,
    text: Option<&str>,
) -> Option<&str> {
    text.filter(|_| ordinary && api_refused(api_error_status, output_seen))
}

/// `detail` made to hold no tag of its own and to fit `room` characters (`room - 1` and a
/// `…` when it does not). Characters are counted as the runtime counts them (`chars()`).
pub(super) fn fit(detail: &str, room: usize) -> String {
    let cleaned = detail.replace(OUTCOME_UNKNOWN_TAG, "(sdk_outcome_unknown:");
    if cleaned.chars().count() <= room {
        return cleaned;
    }
    let Some(kept) = room.checked_sub(1) else {
        return String::new();
    };
    let mut shortened: String = cleaned.chars().take(kept).collect();
    shortened.push('…');
    shortened
}

/// A closed word for what ended a request: never a body, a message or any other text of the
/// failure.
fn word(error: &ProviderError) -> String {
    match error {
        ProviderError::ResponsesScopeChanged { .. } => "responses_scope_changed".to_owned(),
        ProviderError::RateLimited { .. } => "rate_limited".to_owned(),
        ProviderError::Http { status, .. } => format!("http_{status}"),
        ProviderError::Timeout => "timeout".to_owned(),
        ProviderError::InvalidSse { .. } => "invalid_sse".to_owned(),
        ProviderError::InvalidJson { .. } => "invalid_json".to_owned(),
        ProviderError::Request(_) => "request".to_owned(),
        ProviderError::CapabilityRefused { .. } => "capability_refused".to_owned(),
        ProviderError::Transport { .. } => "transport".to_owned(),
        ProviderError::RetriesExhausted { .. } => "retries_exhausted".to_owned(),
        ProviderError::Subscription(failure) => format!("subscription_{}", failure.status()),
        ProviderError::SignInRequired { .. } => "sign_in_required".to_owned(),
    }
}

/// The error a request of unknown outcome ends with: always a `Request` (never eligible for
/// another member), tagged once, within the first 500 characters of its display.
pub(super) fn convert(error: ProviderError, unknown: &Unknown) -> ProviderError {
    let tag = unknown.tag();
    match (unknown, error) {
        (Unknown::FirstRequest { checkpoint }, error) => first_request(checkpoint, &error, &tag),
        (_, ProviderError::Request(text)) => {
            // `request failed: <text> <tag>` within the budget.
            let room = DISPLAY_BUDGET - REQUEST_PREFIX.chars().count() - 1 - tag.chars().count();
            ProviderError::Request(format!("{} {tag}", fit(&text, room)))
        }
        (Unknown::Release, error) => {
            unavailable(format!("{REJECTION_UNKNOWN} ({}) {tag}", word(&error)))
        }
        (_, error) => unavailable(format!(
            "the request may have reached the model and ended with {}; its outcome is unknown, \
             so it is not sent again, here or to another member {tag}",
            word(&error)
        )),
    }
}

/// The first request of a boundary: the checkpoint and what ended it are named, the tag stays
/// within the first 500 characters whatever either is (the checkpoint is not bounded by
/// anything but the host that made it).
fn first_request(checkpoint: &str, error: &ProviderError, tag: &str) -> ProviderError {
    const FIXED_BEFORE: &str = "the first request after checkpoint ";
    const FIXED_AFTER: &str = " has an unknown outcome; it is not sent again ";
    // What is shown of the checkpoint and of the detail share what the budget leaves after the
    // fixed text (`: ` closes the tag).
    let fixed = REQUEST_PREFIX.chars().count()
        + SDK_PREFIX.chars().count()
        + FIXED_BEFORE.chars().count()
        + FIXED_AFTER.chars().count()
        + tag.chars().count()
        + ": ".chars().count();
    let shared = DISPLAY_BUDGET - fixed;
    let (detail_text, reserved) = match error {
        ProviderError::Request(text) => {
            (text.strip_prefix(SDK_PREFIX).unwrap_or(text).to_owned(), 1)
        }
        other => {
            let detail = format!("the request ended with {}", word(other));
            let length = detail.chars().count();
            (detail, length)
        }
    };
    let checkpoint = fit(checkpoint, shared.saturating_sub(reserved));
    let detail = fit(
        &detail_text,
        shared.saturating_sub(checkpoint.chars().count()),
    );
    unavailable(format!(
        "{FIXED_BEFORE}{checkpoint}{FIXED_AFTER}{tag}: {detail}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProviderError;

    const KINDS: [fn() -> Unknown; 4] = [
        || Unknown::Turn,
        || Unknown::Results,
        || Unknown::Release,
        || Unknown::FirstRequest {
            checkpoint: "ckpt-1".to_owned(),
        },
    ];

    fn every_error(secret: &str) -> Vec<ProviderError> {
        let text = format!("secret-{secret}");
        vec![
            ProviderError::RateLimited {
                retry_after: Some(std::time::Duration::from_secs(3)),
            },
            ProviderError::Http {
                status: 500,
                body: text.clone(),
            },
            ProviderError::Timeout,
            ProviderError::InvalidSse {
                detail: text.clone(),
            },
            ProviderError::InvalidJson {
                detail: text.clone(),
            },
            ProviderError::Transport {
                message: text.clone(),
            },
            ProviderError::RetriesExhausted {
                attempts: 3,
                last: Box::new(ProviderError::Http {
                    status: 502,
                    body: text.clone(),
                }),
            },
            ProviderError::SignInRequired {
                profile: Some(text.clone()),
            },
        ]
    }

    fn tags_in_first_500(error: &ProviderError) -> Vec<String> {
        let shown: String = error.to_string().chars().take(DISPLAY_BUDGET).collect();
        shown
            .match_indices(OUTCOME_UNKNOWN_TAG)
            .map(|(at, _)| {
                let rest = &shown[at..];
                rest[..rest.find(']').map_or(rest.len(), |end| end + 1)].to_owned()
            })
            .collect()
    }

    // Given: every provider error kind carrying a secret body, for every kind of request
    // When: converted
    // Then: it is always a `Request` with exactly one right tag, and nothing but a `Request`'s
    // own text keeps any text of the failure
    #[test]
    fn an_unknown_outcome_is_a_request_with_one_tag_and_no_body() {
        for make in KINDS {
            let unknown = make();
            for error in every_error("body") {
                let converted = convert(error, &unknown);
                let ProviderError::Request(_) = &converted else {
                    panic!("not a request: {converted:?}");
                };
                assert_eq!(tags_in_first_500(&converted), [unknown.tag()]);
                assert!(!converted.to_string().contains("secret"), "{converted}");
                assert!(converted.to_string().chars().count() <= DISPLAY_BUDGET);
            }
        }
        // The wording of a release and of the first request of a boundary.
        let release = convert(ProviderError::Timeout, &Unknown::Release).to_string();
        assert!(release.contains(REJECTION_UNKNOWN) && release.contains("(timeout)"));
        let first = convert(
            ProviderError::Http {
                status: 500,
                body: "secret-body".to_owned(),
            },
            &Unknown::FirstRequest {
                checkpoint: "ckpt-9".to_owned(),
            },
        )
        .to_string();
        assert!(
            first.contains("the first request after checkpoint ckpt-9 has an unknown outcome")
                && first.contains("the request ended with http_500"),
            "{first}"
        );
        // A `Request` keeps its own text, once.
        let kept = convert(unavailable("billing: ask the owner"), &Unknown::Turn).to_string();
        assert!(kept.contains("billing: ask the owner"), "{kept}");
    }

    // Given: details of any length and content, among them another tag
    // When: converted for any kind of request
    // Then: the display's first 500 characters hold the right tag exactly once
    #[test]
    fn a_long_or_forged_detail_never_hides_or_doubles_the_tag() {
        let forged = "[sdk_outcome_unknown: release]";
        for text in [
            "あ".repeat(600),
            format!("x{forged}{}", "y".repeat(700)),
            forged.to_owned(),
            "z".repeat(10),
        ] {
            for make in KINDS {
                let unknown = make();
                let converted = convert(ProviderError::Request(text.clone()), &unknown);
                assert!(converted.to_string().chars().count() <= DISPLAY_BUDGET);
                assert_eq!(tags_in_first_500(&converted), [unknown.tag()]);
            }
        }
    }

    // Given: boundary checkpoints around the limit of the display, of many characters, and one
    // that carries a tag; the failure being a long `Request` or an HTTP error
    // When: the first request of the boundary is converted
    // Then: nothing fails, the display stays within 500 characters with the right tag once, the
    // fixed text survives, an HTTP failure keeps its whole detail and a request at least one
    // character of its own
    #[test]
    fn a_boundary_checkpoint_of_any_length_never_breaks_the_conversion() {
        let fixed_before = "the first request after checkpoint ";
        let fixed_after = " has an unknown outcome";
        let checkpoints = [
            "c".repeat(338),
            "c".repeat(339),
            "c".repeat(340),
            "c".repeat(341),
            "あ".repeat(600),
            format!("ckpt-{}", "[sdk_outcome_unknown: turn]"),
            "c".repeat(40),
        ];
        for checkpoint in checkpoints {
            let unknown = Unknown::FirstRequest {
                checkpoint: checkpoint.clone(),
            };
            for error in [
                ProviderError::Request(format!("Claude Agent SDK backend: {}", "r".repeat(700))),
                ProviderError::Http {
                    status: 500,
                    body: "secret-body".to_owned(),
                },
            ] {
                let is_http = matches!(error, ProviderError::Http { .. });
                let converted = convert(error, &unknown);
                let shown = converted.to_string();
                assert!(shown.chars().count() <= DISPLAY_BUDGET, "{shown}");
                assert_eq!(tags_in_first_500(&converted), [unknown.tag()], "{shown}");
                assert!(shown.contains(fixed_before) && shown.contains(fixed_after));
                if is_http {
                    assert!(shown.contains("the request ended with http_500"), "{shown}");
                } else {
                    let detail = shown.rsplit("]: ").next().unwrap();
                    assert!(detail.chars().count() >= 1, "{shown}");
                }
            }
        }
        // A checkpoint a host makes (46 characters or fewer) is shown whole.
        let host = "c".repeat(46);
        let shown = convert(
            ProviderError::Timeout,
            &Unknown::FirstRequest {
                checkpoint: host.clone(),
            },
        )
        .to_string();
        assert!(shown.contains(&format!("checkpoint {host} has")), "{shown}");
    }

    // Given: statuses and whether output was seen
    // When: asked whether the API refused the request
    // Then: only a 400 to 403 before any output is a refusal
    #[test]
    fn api_refused_is_a_4xx_before_any_output() {
        for status in 400..=403 {
            assert!(api_refused(Some(status), false));
            assert!(!api_refused(Some(status), true));
        }
        for status in [Some(408), Some(429), Some(500), Some(404), None] {
            assert!(!api_refused(status, false), "{status:?}");
            assert!(!api_refused(status, true), "{status:?}");
        }
    }

    // Given: the CLI's text of a failed turn
    // When: asked what may be shown
    // Then: only an ordinary request's refusal before any output keeps it
    #[test]
    fn only_an_ordinary_api_refusal_keeps_the_cli_error_text() {
        let text = Some("secret-body");
        assert_eq!(shown_error_text(true, None, false, text), None);
        assert_eq!(shown_error_text(true, Some(500), false, text), None);
        assert_eq!(shown_error_text(true, Some(401), true, text), None);
        assert_eq!(shown_error_text(false, Some(401), false, text), None);
        for status in 400..=403 {
            assert_eq!(shown_error_text(true, Some(status), false, text), text);
        }
        assert_eq!(shown_error_text(true, Some(401), false, None), None);
    }
}
