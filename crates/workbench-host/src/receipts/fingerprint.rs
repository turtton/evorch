//! A digest of a whole chat message, to tell a resend from a different message.

use sha2::{Digest, Sha256};

use crate::commands::{ChatInput, ComposerRole};
use workbench_protocol::namespaces::settings::{SandboxEscalationFeature, SandboxEscalationMode};
use workbench_protocol::namespaces::workspace::NewThreadReview;

/// Bump when the encoding changes, so digests of the old encoding never match.
const VERSION: &str = "chat-v2-attachments";

fn field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn optional(hasher: &mut Sha256, value: Option<&[u8]>) {
    match value {
        Some(bytes) => {
            hasher.update([1]);
            field(hasher, bytes);
        }
        None => hasher.update([0]),
    }
}

fn feature_byte(value: SandboxEscalationFeature) -> [u8; 2] {
    [
        match value.mode {
            SandboxEscalationMode::Auto => 0,
            SandboxEscalationMode::User => 1,
            SandboxEscalationMode::Off => 2,
            SandboxEscalationMode::Yolo => 3,
        },
        u8::from(value.escalate_to_user_on_deny),
    ]
}

/// The digest of every field of `chat` that makes it this message: where it goes
/// (project root, thread, composer role), what it says (text, skills, images) and
/// how it runs (model preference, fork seed), plus its submission id.
///
/// Fields are length-prefixed, so no two different messages share an encoding.
pub fn chat_fingerprint(chat: &ChatInput) -> String {
    let mut hasher = Sha256::new();
    field(&mut hasher, VERSION.as_bytes());
    field(&mut hasher, chat.submission_id.as_bytes());
    optional(
        &mut hasher,
        chat.project_root
            .as_ref()
            .map(|root| root.as_os_str().as_encoded_bytes()),
    );
    field(&mut hasher, chat.thread_id.as_bytes());
    field(
        &mut hasher,
        match chat.composer_role {
            ComposerRole::Worker => b"worker".as_slice(),
            ComposerRole::Orchestrator => b"orchestrator".as_slice(),
        },
    );
    field(&mut hasher, chat.text.as_bytes());
    hasher.update((chat.skills.len() as u64).to_be_bytes());
    for skill in &chat.skills {
        field(&mut hasher, skill.as_bytes());
    }
    match &chat.model_preference {
        runtime::ModelPreferenceUpdate::Explicit(preference) => {
            hasher.update([1]);
            field(&mut hasher, preference.profile.as_bytes());
            optional(&mut hasher, preference.model.as_deref().map(str::as_bytes));
            field(&mut hasher, preference.speed.as_str().as_bytes());
            field(&mut hasher, preference.daybreak.as_str().as_bytes());
            optional(
                &mut hasher,
                preference.reasoning_effort.as_deref().map(str::as_bytes),
            );
        }
        runtime::ModelPreferenceUpdate::RoleDefault => hasher.update([0]),
        runtime::ModelPreferenceUpdate::Keep => hasher.update([2]),
    }
    match &chat.fork_seed {
        Some(seed) => {
            hasher.update([1]);
            field(&mut hasher, seed.source_run_id.as_bytes());
            hasher.update(seed.context_len.to_be_bytes());
        }
        None => hasher.update([0]),
    }
    // Only a message that asks for a review setting adds bytes, so every digest saved before
    // the request existed still matches the same message.
    if let Some(review) = &chat.thread_review {
        hasher.update([3]);
        match review {
            NewThreadReview::Inherit { expected_default } => {
                hasher.update([1]);
                optional(
                    &mut hasher,
                    expected_default
                        .map(feature_byte)
                        .as_ref()
                        .map(|b| b.as_slice()),
                );
            }
            NewThreadReview::Set { value } => {
                hasher.update([2]);
                field(&mut hasher, &feature_byte(*value));
            }
            NewThreadReview::Reset => hasher.update([3]),
        }
    }
    let mut wire = hasher.clone();
    hasher.update((chat.attachments.len() as u64).to_be_bytes());
    wire.update((chat.attachments.len() as u64).to_be_bytes());
    for attachment in &chat.attachments {
        let (filename, media_type, byte_length, sha256) = attachment.immutable_metadata();
        field(&mut hasher, filename.as_bytes());
        field(&mut hasher, media_type.as_bytes());
        hasher.update(byte_length.to_be_bytes());
        field(&mut hasher, sha256.as_bytes());
        let id = match attachment {
            crate::attachments::ChatAttachment::Uploaded(r) => r.id.as_str(),
            crate::attachments::ChatAttachment::Native(d) => &d.draft_id,
        };
        field(&mut wire, id.as_bytes());
    }
    format!("{VERSION}:{:x}:{:x}", wire.finalize(), hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn chat() -> ChatInput {
        ChatInput {
            submission_id: "sub-1".into(),
            project_root: Some(PathBuf::from("/work/a")),
            composer_role: ComposerRole::Worker,
            attachments: Vec::new(),
            thread_id: "thread-1".into(),
            text: "hello".into(),
            skills: vec!["review".into()],
            model_preference: runtime::ModelPreferenceUpdate::Keep,
            fork_seed: None,
            thread_review: None,
        }
    }

    #[test]
    fn the_same_message_has_the_same_fingerprint() {
        assert_eq!(chat_fingerprint(&chat()), chat_fingerprint(&chat()));
    }

    #[test]
    fn every_field_of_the_message_changes_the_fingerprint() {
        let base = chat_fingerprint(&chat());
        type Edit = fn(&mut ChatInput);
        let edits: [(&str, Edit); 10] = [
            ("submission", |c| c.submission_id = "sub-2".into()),
            ("project", |c| {
                c.project_root = Some(PathBuf::from("/work/b"))
            }),
            ("no project", |c| c.project_root = None),
            ("thread", |c| c.thread_id = "thread-2".into()),
            ("role", |c| c.composer_role = ComposerRole::Orchestrator),
            ("text", |c| c.text = "bye".into()),
            ("skills", |c| c.skills.clear()),
            ("attachment", |c| {
                c.attachments
                    .push(crate::attachments::ChatAttachment::Native(
                        crate::attachments::NativeAttachment {
                            draft_id: "draft".into(),
                            filename: "a.png".into(),
                            media_type: "image/png".into(),
                            bytes: vec![0],
                        },
                    ));
            }),
            ("model", |c| {
                c.model_preference =
                    runtime::ModelPreferenceUpdate::explicit(runtime::ModelPreference {
                        profile: "fast".into(),
                        model: None,
                        reasoning_effort: None,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    });
            }),
            ("fork", |c| {
                c.fork_seed = Some(runtime::ChatForkSeed {
                    source_run_id: "run-1".into(),
                    context_len: 1,
                });
            }),
        ];
        for (field, edit) in edits {
            let mut changed = chat();
            edit(&mut changed);
            assert_ne!(chat_fingerprint(&changed), base, "{field}");
        }
    }

    #[test]
    fn moving_text_between_neighbouring_fields_changes_the_fingerprint() {
        let mut a = chat();
        a.skills = vec!["ab".into(), "c".into()];
        let mut b = chat();
        b.skills = vec!["a".into(), "bc".into()];
        let mut c = chat();
        c.thread_id = "thread-".into();
        c.text = "1hello".into();
        assert_ne!(chat_fingerprint(&a), chat_fingerprint(&b));
        assert_ne!(chat_fingerprint(&c), chat_fingerprint(&chat()));
    }
}
