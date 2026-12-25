//! A tool batch the Claude Code CLI itself rejected (ADR 0048, "Calls outside the catalog").
//!
//! The model asked for tools this session does not have. The CLI answers such a batch on its
//! own, before any MCP request, and would infer again at once; the bridge holds it at its
//! PostToolBatch hook and reports it. This module judges what the host may do with it: only a
//! pinned CLI, and only the CLI's own rejection text, are taken for the evidence, and the
//! results the host records are rebuilt from that text and nothing else.

use super::session::BridgeIdentity;
use crate::{ContentBlock, Message, Role, ToolResultContent};

/// The one build of the SDK and the CLI whose handling of a rejected batch was verified (the
/// `GATE.md` reading and the bridge tests). A bump of the pin leaves this behind, and then no
/// rejected batch is continued: the run stops as it did before.
pub(super) struct Verified {
    pub sdk: &'static str,
    pub claude_code: &'static str,
    pub sdk_mjs_sha256: &'static str,
    pub cli_sha256_x86_64_linux: &'static str,
    pub cli_sha256_aarch64_darwin: &'static str,
}

pub(super) const VERIFIED: Verified = Verified {
    sdk: "0.3.355",
    claude_code: "2.1.355",
    sdk_mjs_sha256: "b6e86f9a6a7b1c028616a7de9b4020d8b49d01c21c91a2e8e75fb7049a78741a",
    cli_sha256_x86_64_linux: "74c5538dddbdbacc701f55ada9b49f5b28790929678fcefe7e2e0c0331e48eb2",
    cli_sha256_aarch64_darwin: "6242fc4c883d615fa49ad051efe64b5879bc8d580252cf5e85ebb6860ee64853",
};

/// The verified CLI of this build's own target: the darwin one on macOS (its rejected-batch
/// handling verified on darwin, ADR 0053 D1), the Linux one elsewhere. A session never runs the
/// other platform's CLI, so the other hash is never taken here.
pub(super) const fn verified_cli_sha256() -> &'static str {
    if cfg!(target_os = "macos") {
        VERIFIED.cli_sha256_aarch64_darwin
    } else {
        VERIFIED.cli_sha256_x86_64_linux
    }
}

/// Whether the session runs exactly the verified build: all four values, the CLI's from the
/// bundle (whose executable was hashed when it was opened) and the SDK's from the bridge's own
/// hash of the `sdk.mjs` it imported.
pub(super) fn recognizes(identity: &BridgeIdentity) -> bool {
    identity.sdk == VERIFIED.sdk
        && identity.claude_code == VERIFIED.claude_code
        && identity.sdk_sha256 == VERIFIED.sdk_mjs_sha256
        && identity.cli_sha256 == verified_cli_sha256()
}

const PREFIX: &str = "<tool_use_error>Error: No such tool available: ";
const END: &str = "</tool_use_error>";
/// The longest rejection text taken for evidence.
pub(super) const MAX_REJECTION_BYTES: usize = 8192;

/// The CLI's own rejection of a call to the tool `name`: its fixed text, an optional hint after
/// the name (`. ...`), its fixed end. Nothing else is evidence.
pub(super) fn is_cli_rejection(name: &str, content: &str) -> bool {
    if content.len() > MAX_REJECTION_BYTES {
        return false;
    }
    let head = format!("{PREFIX}{name}");
    let Some(rest) = content.strip_prefix(&head) else {
        return false;
    };
    let Some(hint) = rest.strip_suffix(END) else {
        return false;
    };
    !hint.contains(END) && (hint.is_empty() || hint.starts_with(". "))
}

/// One call of the batch with the CLI's result for it, as the host records them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldCall {
    pub call_id: String,
    pub content: String,
    pub is_error: bool,
}

/// What the provider holds of a rejected batch between the response that ends the step and the
/// request that releases it. In memory only: it lives in the run's session and is gone with it.
#[derive(Debug, Clone)]
pub(super) struct HeldRejection {
    pub message_id: String,
    pub calls: Vec<HeldCall>,
    /// The runtime's permission to release, armed once after the pair was saved.
    pub fence: Option<crate::sdk_boundary::ReleaseFence>,
    /// How many batches outside the catalog in a row the session has held, this one included
    /// (in memory only): the release of the second is the last the host lets through.
    pub streak: u8,
}

impl HeldRejection {
    pub(super) fn call_ids(&self) -> Vec<String> {
        self.calls.iter().map(|call| call.call_id.clone()).collect()
    }
}

/// The messages the host records for the rejected calls, one per call, built from the CLI's own
/// text. The only builder of them: the runtime pushes these, and the release request must carry
/// exactly these.
pub fn result_messages(calls: &[HeldCall]) -> Vec<Message> {
    calls
        .iter()
        .map(|call| Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: call.call_id.clone(),
                content: vec![ToolResultContent::Text {
                    text: call.content.clone(),
                }],
                is_error: call.is_error,
            }],
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str =
        include_str!("../../../../../sidecars/claude-agent-sdk/test/rejection-fixtures.json");

    fn identity() -> BridgeIdentity {
        BridgeIdentity {
            bridge: "1".into(),
            node: "v24".into(),
            sdk: VERIFIED.sdk.into(),
            claude_code: VERIFIED.claude_code.into(),
            sdk_sha256: VERIFIED.sdk_mjs_sha256.into(),
            cli_sha256: verified_cli_sha256().into(),
            isolation: super::super::protocol::Isolation {
                interfaces: Vec::new(),
                direct: Default::default(),
            },
        }
    }

    #[test]
    fn the_verified_build_is_the_pin() {
        let pin: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../sidecars/claude-agent-sdk/pin.json"
        ))
        .unwrap();
        assert_eq!(pin["sdk"]["version"], VERIFIED.sdk);
        assert_eq!(pin["sdk"]["claudeCodeVersion"], VERIFIED.claude_code);
        assert_eq!(pin["sdk"]["sdkMjsSha256"], VERIFIED.sdk_mjs_sha256);
        assert_eq!(
            pin["platforms"]["x86_64-linux"]["cliSha256"],
            VERIFIED.cli_sha256_x86_64_linux
        );
        assert_eq!(
            pin["platforms"]["aarch64-darwin"]["cliSha256"],
            VERIFIED.cli_sha256_aarch64_darwin
        );
        assert_eq!(pin["platforms"]["aarch64-darwin"]["status"], "verified");
    }

    // Given: the verified build of this target
    // When: its CLI hash is replaced by the other platform's verified CLI hash
    // Then: it is not the verified build: each target recognizes only its own CLI
    #[test]
    fn the_other_platforms_cli_is_not_the_verified_build_here() {
        let other = if cfg!(target_os = "macos") {
            VERIFIED.cli_sha256_x86_64_linux
        } else {
            VERIFIED.cli_sha256_aarch64_darwin
        };
        let mut identity = identity();
        identity.cli_sha256 = other.into();

        assert!(!recognizes(&identity));
    }

    #[test]
    fn one_changed_value_is_not_the_verified_build() {
        assert!(recognizes(&identity()));
        for change in 0..4 {
            let mut other = identity();
            let field = match change {
                0 => &mut other.sdk,
                1 => &mut other.claude_code,
                2 => &mut other.sdk_sha256,
                _ => &mut other.cli_sha256,
            };
            field.push('x');
            assert!(!recognizes(&other), "value {change} alone must refuse");
        }
    }

    #[test]
    fn the_cli_texts_of_the_pinned_build_are_evidence() {
        let fixtures: Vec<serde_json::Value> = serde_json::from_str(FIXTURES).unwrap();
        assert!(!fixtures.is_empty());
        for fixture in fixtures {
            let (name, content) = (
                fixture["name"].as_str().unwrap(),
                fixture["content"].as_str().unwrap(),
            );
            assert!(is_cli_rejection(name, content), "{name}: {content}");
            assert!(!is_cli_rejection("other", content));
        }
    }

    #[test]
    fn only_the_cli_shape_is_evidence() {
        let ok = format!("{PREFIX}Tool{END}");
        assert!(is_cli_rejection("Tool", &ok));
        assert!(is_cli_rejection(
            "Tool",
            &format!("{PREFIX}Tool. Did you mean X?{END}")
        ));
        for bad in [
            format!("{PREFIX}Tool"),
            format!("{PREFIX}ToolX{END}"),
            format!("{PREFIX}Tool: hint{END}"),
            format!("{PREFIX}Tool. a{END}{END}"),
            format!("{PREFIX}Tool. {}{END}", "x".repeat(MAX_REJECTION_BYTES)),
            "未知のツールが指定されました: Tool".to_owned(),
        ] {
            assert!(!is_cli_rejection("Tool", &bad), "{bad}");
        }
    }

    #[test]
    fn the_host_records_one_error_result_per_call_from_the_cli_text() {
        let calls = vec![
            HeldCall {
                call_id: "a".into(),
                content: format!("{PREFIX}X{END}"),
                is_error: true,
            },
            HeldCall {
                call_id: "b".into(),
                content: format!("{PREFIX}Y{END}"),
                is_error: true,
            },
        ];
        let messages = result_messages(&calls);
        assert_eq!(messages.len(), 2);
        assert!(matches!(
            &messages[1].content[..],
            [ContentBlock::ToolResult { tool_call_id, is_error: true, content }]
                if tool_call_id == "b"
                    && matches!(&content[..], [ToolResultContent::Text { text }] if text == &calls[1].content)
        ));
    }
}
