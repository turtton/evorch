//! Browser tool results that hold redacted page text reach the history as a
//! safe first part followed by the redaction notice, once.

use std::sync::{Arc, Mutex};

use browser::agent::{AgentError, CdpTarget, PageAgent, PageProvider, TabInfo};
use providers::{ContentBlock, ToolResultContent};
use runtime::{AgentContext, Role, RunId};
use serde_json::{Value, json};
use tools::result::REDACTION_NOTICE;
use tools::tool::Tool;
use tools::tools::browser::{BrowserToolOptions, browser_tools};

/// A credential after a tab: quoting its page text escapes the tab and hides
/// it from the secret guard. The pieces join at run time.
fn page_text() -> (String, String) {
    let sample = ["gh", "p_", &"c".repeat(36)].concat();
    (format!("note\t{sample}"), sample)
}

struct Target {
    label: String,
}

#[async_trait::async_trait]
impl CdpTarget for Target {
    async fn call(&self, method: &str, _: Value) -> Result<Value, AgentError> {
        Ok(match method {
            "Accessibility.getFullAXTree" => json!({"nodes": [{
                "nodeId": "1", "role": {"value": "button"}, "name": {"value": self.label},
                "backendDOMNodeId": 7
            }]}),
            "Runtime.evaluate" => json!({"result": {"value": "https://example.test/"}}),
            _ => json!({}),
        })
    }

    async fn navigate(&self, _: &str) -> Result<(), AgentError> {
        Ok(())
    }
}

struct Provider {
    page: Arc<PageAgent>,
    tabs: Mutex<Vec<TabInfo>>,
}

#[async_trait::async_trait]
impl PageProvider for Provider {
    async fn page(&self, _: &str) -> Result<Arc<PageAgent>, AgentError> {
        Ok(Arc::clone(&self.page))
    }

    async fn open_page(&self, _: &str) -> Option<Arc<PageAgent>> {
        Some(Arc::clone(&self.page))
    }

    async fn close(&self, _: &str) -> bool {
        true
    }

    fn release(&self, _: &str) {}

    async fn tabs(&self, _: &str) -> Result<Vec<TabInfo>, AgentError> {
        Ok(self.tabs.lock().unwrap().clone())
    }
}

fn provider(label: &str, title: &str) -> Arc<Provider> {
    Arc::new(Provider {
        page: Arc::new(PageAgent::new(Arc::new(Target {
            label: label.into(),
        }))),
        tabs: Mutex::new(vec![TabInfo {
            id: "t1".into(),
            url: "https://example.test/".into(),
            title: title.into(),
            active: true,
            opener: None,
        }]),
    })
}

/// The text parts the history holds for `call_id`.
async fn history_parts(provider: &Arc<Provider>, tool: &str, call_id: &str) -> Vec<String> {
    let tool = browser_tools(
        provider.clone() as Arc<dyn PageProvider>,
        BrowserToolOptions::default(),
    )
    .into_iter()
    .find(|candidate| candidate.name() == tool)
    .unwrap();
    let result = tool.execute(json!({})).await.unwrap();
    let mut context = AgentContext::new(RunId::new(1), Role::Worker);
    context.push_tool_result("other-call", tools::result::ToolResult::success("ok"));
    context.push_tool_result(call_id, result);
    context
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == call_id => Some(content),
            _ => None,
        })
        .expect("the result is in the history")
        .iter()
        .filter_map(|part| match part {
            ToolResultContent::Text { text } => Some(text.clone()),
            ToolResultContent::Image { .. } | ToolResultContent::Video { .. } => None,
        })
        .collect()
}

fn assert_safe_with_one_notice(parts: &[String], sample: &str, kept: &str) {
    let leaked = parts.iter().any(|part| part.contains(sample));
    assert!(!leaked, "credential reached the history");
    assert!(parts[0].contains(kept), "the first part lost its content");
    let notices = parts
        .iter()
        .filter(|part| part.as_str() == REDACTION_NOTICE)
        .count();
    assert!(
        parts.len() == 2 && notices == 1 && parts[1] == REDACTION_NOTICE,
        "expected one redaction notice as the second part"
    );
}

#[tokio::test]
async fn outline_names_end_with_one_notice_part() {
    let (text, sample) = page_text();
    let provider = provider(&text, "Page");

    let parts = history_parts(&provider, "browser_snapshot", "call-snapshot").await;

    assert_safe_with_one_notice(&parts, &sample, "[ref=e7]");
}

#[tokio::test]
async fn tab_titles_end_with_one_notice_part() {
    let (text, sample) = page_text();
    let provider = provider("Add", &text);

    let parts = history_parts(&provider, "browser_tabs", "call-tabs").await;

    assert_safe_with_one_notice(&parts, &sample, "- t1 (active) https://example.test/");
}

#[tokio::test]
async fn pages_without_credentials_have_no_notice_part() {
    let provider = provider("Add", "Page");

    let snapshot = history_parts(&provider, "browser_snapshot", "call-snapshot").await;
    let tabs = history_parts(&provider, "browser_tabs", "call-tabs").await;

    for parts in [snapshot, tabs] {
        let has_notice = parts.iter().any(|part| part == REDACTION_NOTICE);
        assert!(parts.len() == 1 && !has_notice, "unexpected notice part");
    }
}
