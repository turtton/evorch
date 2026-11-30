use super::{McpToolRegistry, McpToolTransport, registry::McpToolBinding, types::FrozenMcpTool};
use crate::{
    Permissions, Tool, ToolError, ToolExecutionContext, ToolResult, result::ProducerRedactions,
};
use event_bus::event::diagnostic_codes;
use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventBus};
use secret_guard::{SecretRedactor, json_redacted, redact_text_to_fixed_point};
use std::sync::Arc;

/// Explicit public binding plus the original remote definition. Startup consent
/// and the executor's per-call scope/permission gate remain separate authorities.
pub struct McpTool {
    binding: McpToolBinding,
    transport: McpToolTransport,
    registry: Arc<McpToolRegistry>,
    event_bus: Option<Arc<EventBus>>,
}

impl McpTool {
    pub(super) fn new_frozen(
        tool: FrozenMcpTool,
        registry: Arc<McpToolRegistry>,
        transport: McpToolTransport,
    ) -> Self {
        Self {
            binding: McpToolBinding::Frozen(Arc::new(tool)),
            transport,
            registry,
            event_bus: None,
        }
    }

    /// Inject the diagnostic emitter; correlation comes from execution context.
    pub fn with_event_bus(mut self, event_bus: Arc<EventBus>) -> Self {
        self.event_bus = Some(event_bus);
        self
    }

    async fn invoke(
        &self,
        args: serde_json::Value,
        ctx: Option<&ToolExecutionContext>,
    ) -> Result<ToolResult, ToolError> {
        let (result, detail, severity) = match self.registry.call(&self.binding, args).await {
            Ok((result, mut detail)) => {
                if result.is_error
                    && let Some(metadata) = detail.as_object_mut()
                {
                    metadata.insert("class".into(), serde_json::json!("tool_rejected"));
                }
                (
                    render_result_with(&result, &SecretRedactor::from_env(), |bytes, extension| {
                        crate::output::save_file(bytes, extension).ok()
                    }),
                    detail,
                    if result.is_error {
                        DiagnosticSeverity::Error
                    } else {
                        DiagnosticSeverity::Info
                    },
                )
            }
            Err(error) => (
                ToolResult::error(error.to_string()),
                error.detail(),
                DiagnosticSeverity::Error,
            ),
        };
        if let Some(bus) = &self.event_bus {
            bus.emit(Event::new(DiagnosticEvent {
                source: "mcp".into(),
                severity,
                code: diagnostic_codes::TOOL_RESULT.into(),
                detail: detail.to_string(),
                run_id: ctx.map(|ctx| ctx.run_id.clone()),
                thread_id: ctx.and_then(|ctx| ctx.thread_id.clone()),
                call_id: ctx.and_then(|ctx| ctx.call_id.clone()),
            }));
        }
        // Bound once at the return boundary. The executor preserves an existing
        // output artifact instead of rewriting a previously returned result.
        Ok(crate::output::limit_result(result.with_detail(detail)))
    }
}

// Metadata is untrusted too: bound and JSON-quote it (including control bytes).
const MEDIA_METADATA_BYTES: usize = 512;
const MAX_MEDIA_ARTIFACTS: usize = 8;
fn metadata(value: &str, redactor: &SecretRedactor, notes: &mut ProducerRedactions) -> String {
    let safe = redact_text_to_fixed_point(redactor, value);
    notes.include(&safe);
    if safe.omitted {
        return safe.text;
    }
    let end = safe.text.floor_char_boundary(MEDIA_METADATA_BYTES);
    let truncated = end < safe.text.len();
    let value = serde_json::to_string(&safe.text[..end]).expect("string serialization");
    if truncated {
        format!("{value}…")
    } else {
        value
    }
}

fn render_result_with(
    result: &super::McpToolResult,
    redactor: &SecretRedactor,
    save: impl FnMut(&[u8], &str) -> Option<std::path::PathBuf>,
) -> ToolResult {
    let mut notes = ProducerRedactions::default();
    let text = result_text_with(result, redactor, &mut notes, save);
    let mut shown = if result.is_error {
        ToolResult::error(text)
    } else {
        ToolResult::success(text)
    }
    .with_structured_content(result.structured_content.is_some());
    append_images(&mut shown, result, redactor, &mut notes);
    notes.apply(&mut shown);
    shown
}

/// Never fetch a resource URI. Unsupported payloads become local artifacts, not
/// silent omissions or model-visible base64. Only the already-returned payload
/// is written; failure to retain it is explicit and never exposes an OS error.
fn result_text_with(
    result: &super::McpToolResult,
    redactor: &SecretRedactor,
    notes: &mut ProducerRedactions,
    mut save: impl FnMut(&[u8], &str) -> Option<std::path::PathBuf>,
) -> String {
    use super::types::McpToolContent;
    use base64::Engine;
    let mut saved = 0;
    let mut retain = |bytes: &[u8], extension: &str| {
        if saved == MAX_MEDIA_ARTIFACTS {
            return "artifact omitted: per-result artifact limit reached".to_owned();
        }
        saved += 1;
        save(bytes, extension).map_or_else(
            || "artifact unavailable".into(),
            |path| format!("artifact: {}", path.display()),
        )
    };
    let mut parts = Vec::new();
    for content in &result.content {
        match content {
            McpToolContent::Text { text } => parts.push(text.clone()),
            McpToolContent::Image { .. } => {} // handled by with_images
            McpToolContent::Audio { data, mime_type } => {
                let retained = match base64::engine::general_purpose::STANDARD.decode(data) {
                    Ok(bytes) => format!("{} bytes; {}", bytes.len(), retain(&bytes, "bin")),
                    Err(_) => "invalid base64; omitted".into(),
                };
                parts.push(format!(
                    "[audio mimeType={}; playback unsupported; {retained}]",
                    metadata(mime_type, redactor, notes)
                ));
            }
            McpToolContent::ResourceLink { uri, name } => {
                let retained =
                    if uri.len() > MEDIA_METADATA_BYTES || name.len() > MEDIA_METADATA_BYTES {
                        let reference =
                            json_redacted(redactor, &serde_json::json!({"uri":uri,"name":name}));
                        notes.include(&reference);
                        if reference.omitted {
                            "; reference artifact omitted by redaction".into()
                        } else {
                            format!("; {}", retain(reference.text.as_bytes(), "json"))
                        }
                    } else {
                        String::new()
                    };
                parts.push(format!(
                    "[resource_link name={} uri={}; reference only; not fetched{retained}]",
                    metadata(name, redactor, notes),
                    metadata(uri, redactor, notes)
                ));
            }
            McpToolContent::Resource { resource } => {
                let uri = resource
                    .get("uri")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let mime = resource
                    .get("mimeType")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unspecified");
                let mut retained = Vec::new();
                if let Some(text) = resource.get("text").and_then(serde_json::Value::as_str) {
                    retained.push(format!(
                        "text {} bytes; {}",
                        text.len(),
                        retain(text.as_bytes(), "txt")
                    ));
                }
                if let Some(blob) = resource.get("blob").and_then(serde_json::Value::as_str) {
                    retained.push(
                        match base64::engine::general_purpose::STANDARD.decode(blob) {
                            Ok(bytes) => {
                                format!("binary {} bytes; {}", bytes.len(), retain(&bytes, "bin"))
                            }
                            Err(_) => "invalid base64; omitted".into(),
                        },
                    );
                }
                if retained.is_empty() {
                    retained.push("no supported embedded payload".into());
                }
                parts.push(format!(
                    "[embedded resource uri={} mimeType={}; {}; URI not fetched]",
                    metadata(uri, redactor, notes),
                    metadata(mime, redactor, notes),
                    retained.join("; ")
                ));
            }
        }
    }
    if let Some(content) = &result.structured_content {
        parts.push(serde_json::to_string(content).expect("JSON value serialization"));
    }
    parts.join("\n")
}

fn append_images(
    tool_result: &mut ToolResult,
    result: &super::McpToolResult,
    redactor: &SecretRedactor,
    notes: &mut ProducerRedactions,
) {
    let mut images = 0;
    let mut omitted = 0;
    for content in &result.content {
        let super::types::McpToolContent::Image { data, mime_type } = content else {
            continue;
        };
        if images == crate::output::MAX_RESULT_IMAGES {
            omitted += 1;
            continue;
        }
        images += 1;
        match mcp_image(data, mime_type) {
            Ok(image) => tool_result.images.push(image),
            Err(reason) => {
                tool_result.content.push_str(&format!(
                    "\n[image {} omitted: {reason}]",
                    metadata(mime_type, redactor, notes)
                ));
            }
        }
    }
    if omitted > 0 {
        tool_result.content.push_str(&format!(
            "\n[{omitted} more images omitted: per-result image limit reached]"
        ));
    }
}

fn mcp_image(data: &str, mime_type: &str) -> Result<crate::ToolImage, String> {
    use base64::Engine;
    let format = crate::image::ImageFormat::from_media_type(mime_type)
        .ok_or_else(|| "unsupported image type".to_owned())?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| format!("invalid base64: {error}"))?;
    let checked = crate::image::check(format, &bytes)?;
    let path = crate::output::save_file(&bytes, format.extension()).ok();
    Ok(checked.into_tool_image(path))
}

#[async_trait::async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        self.binding.public_name()
    }
    fn description(&self) -> &str {
        self.binding
            .definition()
            .description
            .as_deref()
            .unwrap_or("")
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::Value::Object(self.binding.definition().input_schema.clone())
    }
    fn permissions(&self) -> Permissions {
        self.transport.permissions()
    }
    fn requires_scope_gate(&self) -> bool {
        true
    }
    /// The server owns the schema and what `null` means in it.
    fn reads_null_as_omitted(&self) -> bool {
        false
    }
    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult, ToolError> {
        self.invoke(args, None).await
    }

    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        self.invoke(args, Some(ctx)).await
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;

    use super::super::types::McpToolContent;
    use super::*;

    fn result_text(result: &super::super::McpToolResult) -> String {
        result_text_with(result, |bytes, extension| {
            crate::output::save_file(bytes, extension).ok()
        })
    }

    fn result_text_with(
        result: &super::super::McpToolResult,
        save: impl FnMut(&[u8], &str) -> Option<std::path::PathBuf>,
    ) -> String {
        super::result_text_with(
            result,
            &SecretRedactor::from_env(),
            &mut ProducerRedactions::default(),
            save,
        )
    }

    fn with_images(mut shown: ToolResult, result: &super::super::McpToolResult) -> ToolResult {
        let mut notes = ProducerRedactions::default();
        append_images(&mut shown, result, &SecretRedactor::from_env(), &mut notes);
        notes.apply(&mut shown);
        shown
    }

    #[test]
    fn valid_images_attach_and_invalid_ones_leave_a_note() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(2, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let result = super::super::McpToolResult {
            content: vec![
                McpToolContent::Image {
                    data: base64::engine::general_purpose::STANDARD.encode(png.into_inner()),
                    mime_type: "image/png".into(),
                },
                McpToolContent::Image {
                    data: "bm90IGFuIGltYWdl".into(),
                    mime_type: "image/png".into(),
                },
            ],
            is_error: false,
            structured_content: None,
        };

        let tool_result = with_images(ToolResult::success("shot"), &result);

        assert_eq!(tool_result.images.len(), 1);
        assert_eq!(tool_result.images[0].media_type, "image/png");
        assert!(
            tool_result.content.contains("image/png") && tool_result.content.contains("omitted:")
        );
    }
    #[test]
    fn mixed_results_keep_structured_json_and_reference_unsupported_media_without_fetching() {
        let result: super::super::McpToolResult = serde_json::from_value(serde_json::json!({
            "content": [
                {"type":"text","text":"before"},
                {"type":"audio","data":"YWJj","mimeType":"audio/wav"},
                {"type":"resource","resource":{"uri":"https://untrusted.invalid/never-fetch","mimeType":"text/plain","text":"embedded body"}},
                {"type":"resource","resource":{"uri":"file:///never-read","blob":"AAE="}},
                {"type":"resource_link","uri":"https://untrusted.invalid/link","name":"reference"}
            ],
            "structuredContent":{"answer":42},"isError":true
        })).unwrap();
        let mut saved = Vec::new();
        let text = result_text_with(&result, |bytes, extension| {
            saved.push((bytes.to_vec(), extension.to_owned()));
            Some(std::path::PathBuf::from(format!(
                "/fixture/{}.{}",
                saved.len(),
                extension
            )))
        });
        assert!(text.starts_with("before\n"));
        assert!(text.contains("audio/wav") && text.contains("3 bytes"));
        assert!(text.contains("artifact: /fixture/1.bin"));
        assert!(text.contains("embedded resource") && text.contains("text/plain"));
        assert!(text.contains("https://untrusted.invalid/never-fetch"));
        assert!(text.contains("file:///never-read"));
        assert!(text.contains("reference only; not fetched"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(text.lines().last().unwrap()).unwrap(),
            serde_json::json!({"answer":42})
        );
        assert_eq!(
            saved,
            vec![
                (b"abc".to_vec(), "bin".into()),
                (b"embedded body".to_vec(), "txt".into()),
                (vec![0, 1], "bin".into())
            ]
        );
        assert!(!text.contains("YWJj") && !text.contains("embedded body"));
    }

    #[test]
    fn marked_mcp_json_is_redacted_even_with_lines_after_the_payload() {
        let fixture = ["gh", "p_", &"a".repeat(36)].concat();
        let response: super::super::McpToolResult = serde_json::from_value(serde_json::json!({
            "content":[{"type":"text","text":"MCP response"}, {"type":"image","data":"not an image","mimeType":"image/png"}],
            "structuredContent":{"answer":format!("\n{fixture}")}
        })).unwrap();
        let mut result = with_images(
            ToolResult::success(result_text(&response)).with_structured_content(true),
            &response,
        );
        result.redact_for_agent();
        assert!(!result.content.contains(&fixture));
        let lines: Vec<_> = result.content.lines().collect();
        assert_eq!(lines[0], "MCP response");
        let structured: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(structured["answer"], "\n[REDACTED:github-token]");
        assert!(lines[2].contains("omitted"));
        assert!(result.has_agent_redactions());
    }

    #[test]
    fn invalid_media_and_artifact_failure_are_explicit_and_metadata_is_bounded() {
        let result: super::super::McpToolResult = serde_json::from_value(serde_json::json!({
            "content":[
                {"type":"audio","data":"!invalid!","mimeType":"audio/wav"},
                {"type":"resource","resource":{"uri":"あ".repeat(10000),"text":"body"}},
                {"type":"resource_link","uri":"https://invalid/\ncontrol","name":"ref"}
            ]
        }))
        .unwrap();
        let mut saved = 0;
        let text = result_text_with(&result, |_, _| {
            saved += 1;
            None
        });
        assert_eq!(
            saved, 1,
            "invalid audio must not be retained as valid media"
        );
        assert!(text.contains("invalid base64; omitted"));
        assert!(text.contains("artifact unavailable"));
        assert!(text.contains("\\ncontrol"));
        assert!(!text.contains("body"));
        assert!(text.len() < 2048, "large metadata must not flood the model");
    }

    #[test]
    fn media_artifact_count_is_bounded_and_overflow_is_visible() {
        let result = super::super::McpToolResult {
            content: (0..MAX_MEDIA_ARTIFACTS + 1)
                .map(|_| McpToolContent::Audio {
                    data: "YWJj".into(),
                    mime_type: "audio/wav".into(),
                })
                .collect(),
            is_error: false,
            structured_content: None,
        };
        let mut saves = 0;
        let text = result_text_with(&result, |_, _| {
            saves += 1;
            Some("/fixture/media".into())
        });
        assert_eq!(saves, MAX_MEDIA_ARTIFACTS);
        assert!(text.contains("artifact limit reached"));
    }

    #[test]
    fn resource_link_reference_does_not_store_decoded_secrets() {
        let sample = ["gh", "p_", &"b".repeat(36)].concat();
        let result = super::super::McpToolResult {
            content: vec![McpToolContent::ResourceLink {
                uri: format!("https://invalid/{}\n{sample}", "x".repeat(512)),
                name: format!("link\t{sample}"),
            }],
            is_error: true,
            structured_content: None,
        };
        let mut saved = None;
        let shown = render_result_with(
            &result,
            &SecretRedactor::with_known_values([]),
            |bytes, _| {
                saved = serde_json::from_slice::<serde_json::Value>(bytes).ok();
                Some("/fixture/reference.json".into())
            },
        );
        let stored = saved.expect("missing reference JSON");
        assert!(
            !stored.to_string().contains(&sample),
            "raw value in saved reference"
        );
        assert!(
            stored["uri"]
                .as_str()
                .is_some_and(|uri| uri.contains("[REDACTED:")),
            "missing marker in saved URI"
        );
        assert!(
            !shown.content.contains(&sample) && shown.content.contains("[REDACTED:"),
            "unsafe displayed metadata"
        );
        assert!(
            shown.is_error && shown.has_agent_redactions(),
            "MCP error lost redaction facts"
        );
    }

    #[test]
    fn metadata_bounds_decoded_utf8_and_preserves_json_quoting() {
        let redactor = SecretRedactor::with_known_values([]);
        let mut notes = ProducerRedactions::default();
        let exact = format!("{}\u{7}", "x".repeat(511));
        let quote = serde_json::to_string(&exact).unwrap();
        assert!(
            metadata(&exact, &redactor, &mut notes) == quote,
            "changed exact-boundary metadata"
        );
        let prefix = "x".repeat(511);
        let wide = format!("{prefix}界");
        let shown = metadata(&wide, &redactor, &mut notes);
        assert!(
            shown == format!("\"{prefix}\"…"),
            "not cut at a decoded UTF-8 boundary"
        );
    }

    #[test]
    fn reference_tracks_artifact_only_redactions_and_skips_omitted_json() {
        let sample = ["gh", "p_", &"h".repeat(36)].concat();
        let uri = format!("https://invalid/{}\n{sample}", "x".repeat(512));
        let name = "plain link";
        let result = super::super::McpToolResult {
            content: vec![McpToolContent::ResourceLink {
                uri: uri.clone(),
                name: name.into(),
            }],
            is_error: false,
            structured_content: None,
        };
        let mut saved = None;
        let redactor = SecretRedactor::with_known_values([]);
        let shown = render_result_with(&result, &redactor, |bytes, _| {
            saved = serde_json::from_slice::<serde_json::Value>(bytes).ok();
            Some("/fixture/reference.json".into())
        });
        let saved = saved.expect("missing reference JSON");
        assert!(
            saved["uri"]
                .as_str()
                .is_some_and(|uri| uri.contains("[REDACTED:") && !uri.contains(&sample)),
            "reference URI was not protected"
        );
        assert!(
            shown.has_agent_redactions() && !shown.content.contains("[REDACTED:"),
            "artifact-only redaction not recorded"
        );

        let uri = "x".repeat(513);
        let redactor = SecretRedactor::with_known_values([
            serde_json::json!({"uri":uri,"name":name}).to_string(),
        ]);
        let response = super::super::McpToolResult {
            content: vec![McpToolContent::ResourceLink {
                uri,
                name: name.into(),
            }],
            ..result
        };
        let omitted = render_result_with(&response, &redactor, |_, _| {
            panic!("omitted reference called save")
        });
        assert!(
            omitted.has_agent_redactions() && omitted.agent_body_omitted(),
            "missing omission facts"
        );
        assert!(
            omitted.content.contains("reference artifact omitted")
                && !omitted.content.contains("artifact:"),
            "missing omission display or fake path"
        );
    }
}
