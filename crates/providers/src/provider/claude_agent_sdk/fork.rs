//! A side question (`/btw`) answered by a fork of the run's session (ADR 0048 §1, the one
//! exception that lets a session start from another's transcript copy).
//!
//! The fork starts from a *fork point* the hub published when the host and the SDK confirmed a
//! position of the run (see [`super::hub::ForkPoint`]). Before anything starts, the question's
//! conversation is judged against it ([`judge`]): a different instruction text, tool catalog,
//! model, setting, account, build or conversation is refused. What the fork reads is the
//! confirmed bytes of the copy, copied into a private directory of its own ([`copy_into`]); the
//! run's copy is only read, and it keeps growing past those bytes while the run goes on.

use std::path::Path;

use super::{
    hub::{ForkKey, ForkPoint},
    store,
};

/// Why a question cannot be answered from the fork point, as the text the user sees.
fn mismatch(what: &str) -> String {
    format!(
        "the run's last confirmed position no longer matches this question ({what}); ask again once the run is at rest"
    )
}

/// Whether the conversation of a question (`history`: the content digests of its messages
/// without the instructions and without the question itself) can be answered from `point`.
///
/// A settled question is about exactly the conversation the point stands for. An unsettled one
/// (the run's turn is still going) is about a longer conversation of which the point is a
/// prefix: it is answered from the point, which does not hold the turn in progress.
///
/// # Errors
/// What differs, in words.
pub(super) fn judge(
    point: &ForkPoint,
    expected: &ForkKey,
    history: &[String],
    settled: bool,
) -> Result<(), String> {
    let key = &point.key;
    if key.profile != expected.profile || key.account != expected.account {
        return Err(mismatch("another profile or account"));
    }
    if key.versions != expected.versions {
        return Err(mismatch("another build of the bundle"));
    }
    if key.model != expected.model || key.generation != expected.generation {
        return Err(mismatch("another model or generation setting"));
    }
    if key.system_digest != expected.system_digest {
        return Err(mismatch("other instructions"));
    }
    if key.catalog_digest != expected.catalog_digest {
        return Err(mismatch("another tool catalog"));
    }
    let held = point.host.messages;
    let conversation_matches = if settled {
        history.len() == held
    } else {
        history.len() >= held
    } && store::fingerprint(&history[..held.min(history.len())])
        == point.host.fingerprint;
    if !conversation_matches {
        return Err(mismatch(if settled {
            "the conversation moved on"
        } else {
            "another conversation"
        }));
    }
    Ok(())
}

/// Copies the confirmed bytes of the run's copy into `config_dir` (the fork's own) at the same
/// relative path, and checks that what was copied holds exactly the position the point stands
/// for. Only the first `extent.bytes` bytes are read: whatever the CLI has appended since is not
/// part of the confirmed position.
///
/// # Errors
/// The copy is shorter than the confirmed bytes, cannot be read or written, or does not hold the
/// confirmed position (the run's copy was replaced).
#[cfg(unix)]
pub(super) fn copy_into(point: &ForkPoint, config_dir: &Path) -> Result<(), String> {
    use super::store::Transcript;
    use std::{
        io::{Read as _, Write as _},
        os::unix::fs::OpenOptionsExt as _,
    };

    let from = point.config_dir.join(&point.extent.rel);
    let to = config_dir.join(&point.extent.rel);
    if let Some(parent) = to.parent() {
        super::client::create_private_dirs(parent)
            .map_err(|error| format!("the fork's directory cannot be created: {error}"))?;
    }
    let mut source = std::fs::File::open(&from)
        .map_err(|error| format!("the run's copy cannot be read: {error}"))?;
    let mut bytes = Vec::new();
    let wanted = usize::try_from(point.extent.bytes).map_err(|error| error.to_string())?;
    (&mut source)
        .take(point.extent.bytes)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("the run's copy cannot be read: {error}"))?;
    if bytes.len() != wanted {
        return Err(format!(
            "the run's copy holds {} of its {wanted} confirmed bytes",
            bytes.len()
        ));
    }
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&to)
        .map_err(|error| format!("the fork's copy cannot be written: {error}"))?;
    target
        .write_all(&bytes)
        .map_err(|error| format!("the fork's copy cannot be written: {error}"))?;
    match store::read_transcript(config_dir, &point.session_id) {
        Transcript::Found(position) if position == point.sdk => Ok(()),
        _ => Err(
            "the run's copy does not hold its confirmed position any more (it was replaced)"
                .to_owned(),
        ),
    }
}

#[cfg(windows)]
pub(super) fn copy_into(_point: &ForkPoint, _config_dir: &Path) -> Result<(), String> {
    Err(super::NO_ISOLATION.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::claude_agent_sdk::{client::Generation, store::Versions};

    fn key() -> ForkKey {
        ForkKey {
            profile: "claude".into(),
            account: "a".into(),
            versions: Versions {
                protocol: 12,
                sdk: "1".into(),
                claude_code: "2".into(),
                node: "3".into(),
            },
            model: "m".into(),
            system_digest: "s".into(),
            catalog_digest: "c".into(),
            generation: Generation {
                max_output_tokens: None,
                effort: None,
            },
        }
    }

    fn point(messages: &[&str]) -> ForkPoint {
        let digests: Vec<String> = messages.iter().map(|m| (*m).to_owned()).collect();
        ForkPoint {
            session_id: "s".into(),
            config_dir: "/nowhere".into(),
            extent: store::CopyExtent {
                rel: "projects/p/s.jsonl".into(),
                bytes: 0,
            },
            sdk: store::SdkPosition::default(),
            host: store::HostPosition {
                messages: digests.len(),
                fingerprint: store::fingerprint(&digests),
            },
            key: key(),
        }
    }

    fn of(messages: &[&str]) -> Vec<String> {
        messages.iter().map(|m| (*m).to_owned()).collect()
    }

    #[test]
    fn a_settled_question_is_about_exactly_the_confirmed_conversation() {
        let point = point(&["u1", "a1"]);
        assert!(judge(&point, &key(), &of(&["u1", "a1"]), true).is_ok());
        assert!(judge(&point, &key(), &of(&["u1", "a1", "u2"]), true).is_err());
        assert!(judge(&point, &key(), &of(&["u1"]), true).is_err());
        assert!(judge(&point, &key(), &of(&["u1", "other"]), true).is_err());
    }

    #[test]
    fn an_unsettled_question_may_be_about_a_longer_conversation_with_the_point_as_prefix() {
        let point = point(&["u1", "a1"]);
        assert!(judge(&point, &key(), &of(&["u1", "a1", "u2", "a2"]), false).is_ok());
        assert!(judge(&point, &key(), &of(&["u1"]), false).is_err());
        assert!(judge(&point, &key(), &of(&["u1", "x", "u2"]), false).is_err());
    }

    #[test]
    fn any_one_difference_of_what_the_wire_carries_is_refused() {
        let point = point(&["u1", "a1"]);
        let history = of(&["u1", "a1"]);
        let mut cases = Vec::new();
        for change in 0..7 {
            let mut other = key();
            match change {
                0 => other.profile = "x".into(),
                1 => other.account = "x".into(),
                2 => other.versions.claude_code = "x".into(),
                3 => other.model = "x".into(),
                4 => other.generation.effort = Some("high".into()),
                5 => other.system_digest = "x".into(),
                _ => other.catalog_digest = "x".into(),
            }
            cases.push(other);
        }
        for other in cases {
            assert!(judge(&point, &other, &history, true).is_err(), "{other:?}");
        }
    }
}
