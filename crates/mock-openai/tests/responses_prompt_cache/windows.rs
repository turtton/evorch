//! Exercise the real tool specifications and Windows interpreter between
//! provider requests, including a denied action and the following turn.
use super::*;
use tools::{
    Tool,
    tools::{RunJs, Shell, run_js::description},
};

fn request(messages: Vec<Message>, shell: &Shell) -> ChatRequest {
    let mut request = chat_request(messages);
    let js = RunJs::new();
    let callable = [(shell.name().to_owned(), shell.schema())];
    let mut shell_description = shell.description().to_owned();
    shell_description.push_str(description::SHELL_HINT);
    request.tools = [
        (shell as &dyn Tool, shell_description),
        (
            &js as &dyn Tool,
            description::render(&callable, &Default::default()),
        ),
    ]
    .into_iter()
    .map(|(tool, description)| providers::ToolSpec {
        description_overridden: false,
        codex_nullable_closed_v1: false,
        name: tool.name().into(),
        description,
        input_schema: tool.schema(),
    })
    .collect();
    request
}

#[tokio::test]
async fn isolated_shell_keeps_the_wire_prefix_across_denial_and_success() {
    let root = tempfile::tempdir().unwrap();
    tools::set_shell_job_handle_dir(root.path().join("handles")).unwrap();
    let project = root.path().join("work");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("marker.txt"), "stable-input\r\n").unwrap();
    std::fs::write(project.join("example.rs"), "// old\r\n").unwrap();
    let ledger = sandbox::SpawnLedger::new();
    let extra = root.path().join("資料");
    std::fs::create_dir(&extra).unwrap();
    let extra = extra.canonicalize().unwrap();
    std::fs::write(extra.join("marker.txt"), "stable-input-extra\r\n").unwrap();
    // An explicit read-only declaration protects even an overlapping project.
    let paths = sandbox::LivePaths::new(vec![project.clone()]);
    let boundary = sandbox::SandboxBoundary::new(project.clone())
        .with_allowed(paths.clone(), sandbox::PathAccess::ReadOnly);
    let policy =
        sandbox::platform::detect_owned(sandbox::SandboxConfig::from_boundary(boundary), &ledger)
            .unwrap();
    let shell = Shell::new(policy)
        .with_default_cwd(project.clone())
        .with_spawn_ledger(ledger.clone());
    let server = StreamingMockOpenAi::spawn_with_prompt_cache(vec![
        ScriptedResponse::tool_call(
            "resp-1",
            "m",
            0,
            "call-1",
            "shell",
            [r#"{"command":"echo denied>example.rs&&echo other>>marker.txt"}"#],
        ),
        ScriptedResponse::tool_call(
            "resp-2",
            "m",
            0,
            "call-2",
            "shell",
            [r#"{"command":"type marker.txt"}"#],
        ),
        ScriptedResponse::tool_call(
            "resp-3",
            "m",
            0,
            "call-3",
            "shell",
            [r#"{"command":"findstr stable marker.txt"}"#],
        ),
        ScriptedResponse::tool_call(
            "resp-4",
            "m",
            0,
            "call-4",
            "shell",
            [r#"{"command":"type marker.txt | findstr stable | sort | findstr /i STABLE"}"#],
        ),
        ScriptedResponse::tool_call(
            "resp-5",
            "m",
            0,
            "call-5",
            "shell",
            [r#"{"command":"echo stable-input", "interactive":true}"#],
        ),
        ScriptedResponse::tool_call(
            "resp-6",
            "m",
            0,
            "call-6",
            "shell",
            [json!({"command":"type marker.txt","cwd":extra}).to_string()],
        ),
        ScriptedResponse::tool_call(
            "resp-7",
            "m",
            0,
            "call-7",
            "shell",
            [
                r#"{"command":"echo // new>example.rs&&echo stable-input-new>>marker.txt&&type marker.txt"}"#,
            ],
        ),
        ScriptedResponse::tool_call(
            "resp-8",
            "m",
            0,
            "call-8",
            "shell",
            [r#"{"command":"type marker.txt"}"#],
        ),
        ScriptedResponse::tool_call(
            "resp-9",
            "m",
            0,
            "call-9",
            "shell",
            [json!({
                "command": r#"curl "https://example.org/items?page=2&limit=10""#,
                "sandbox_access": "network",
                "justification": "read public metadata"
            })
            .to_string()],
        ),
        ScriptedResponse::text_stream("resp-10", "m", ["Done."]),
    ]);
    let client = OpenAiClient::new(OpenAiConfig {
        base_url: server.base_url(),
        ..Default::default()
    })
    .unwrap();
    let auth = ProviderAuth::new("fixture");
    let mut messages = vec![Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: "Read marker.txt through the isolated shell.".into(),
        }],
    }];
    let mut previous = 0;
    for step in 0..10 {
        match step {
            5 => paths.set(vec![extra.clone()]),
            1 | 6 => paths.set(vec![]),
            _ => (),
        }
        let response = client
            .send(&auth, &request(messages.clone(), &shell))
            .await
            .unwrap();
        assert_eq!(response.usage.cache_read_tokens, previous);
        assert!(response.usage.input_tokens > previous);
        previous = response.usage.input_tokens;
        if step == 9 {
            assert_eq!(response.finish_reason, FinishReason::Stop);
            break;
        }
        let [ContentBlock::ToolUse { id, name, input }] = response.message.content.as_slice()
        else {
            panic!("expected a shell tool call")
        };
        assert_eq!(name, "shell");
        let result = shell.execute(input.clone()).await.unwrap();
        assert_eq!(result.is_error, matches!(step, 0 | 8), "{}", result.content);
        let expected = if step < 6 { "// old\r\n" } else { "// new\r\n" };
        assert_eq!(
            std::fs::read_to_string(project.join("example.rs")).unwrap(),
            expected
        );
        if step < 6 {
            assert_eq!(
                std::fs::read(project.join("marker.txt")).unwrap(),
                b"stable-input\r\n"
            );
        } else if step == 8 {
            assert!(result.content.contains("no escalation gate configured"));
        } else {
            assert!(
                result.content.contains("stable-input-new"),
                "{}",
                result.content
            );
        }
        if step == 5 {
            assert!(result.content.contains("stable-input-extra"));
        }
        if !result.is_error {
            assert!(result.content.contains("stable-input"));
        }
        let tool_result = ContentBlock::ToolResult {
            tool_call_id: id.clone(),
            content: vec![providers::ToolResultContent::Text {
                text: result.content,
            }],
            is_error: result.is_error,
        };
        messages.push(response.message);
        messages.push(Message {
            role: Role::User,
            content: vec![tool_result],
        });
    }
    let requests = server.recorded_requests();
    assert_eq!(requests.len(), 10);
    assert!(
        requests[9].body["input"]
            .to_string()
            .contains("items?page=2&limit=10")
    );
    assert!(
        requests[9].body["input"]
            .to_string()
            .contains("no escalation gate configured")
    );
    assert!(
        !requests[6].body["input"]
            .to_string()
            .contains("stable-input-new")
    );
    assert!(
        requests[8].body["input"]
            .to_string()
            .contains("stable-input-new")
    );
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::Codex, &pair[0].body, &pair[1].body).unwrap();
    }
    // Responses orders declarations by name before serialization.
    let tools = requests[0].body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    let description = |name: &str| {
        let mut matches = tools.iter().filter(|tool| tool["name"] == name);
        let spec = matches.next().unwrap();
        assert!(matches.next().is_none());
        spec["description"].as_str().unwrap()
    };
    assert!(description("shell").contains("cmd.exe"));
    assert!(description("shell").contains(r#"curl "https://example.org/items?page=2&limit=10""#));
    assert!(!description("run_js").contains("items?page=2&limit=10"));
    for name in ["run_js", "shell"] {
        assert!(description(name).contains("thread attachment directory"));
        assert!(description(name).contains("up to eight existing"));
        assert!(description(name).contains("build.rs"));
        assert!(description(name).contains("git diff --cached"));
        assert!(description(name).contains("git diff HEAD for both"));
        assert!(description(name).contains("HEAD~N follows 1 to 100 first-parent links"));
        assert!(description(name).contains("stopping at shallow roots"));
        assert!(description(name).contains("git rev-parse --short HEAD~1"));
        assert!(description(name).contains("git show HEAD~1:./main.rs"));
        assert!(description(name).contains("working files via git diff HEAD~1,"));
        assert!(description(name).contains("index via git diff --cached HEAD~1"));
        assert!(description(name).contains("latest commit via git diff HEAD~1 HEAD"));
        assert!(description(name).contains("git diff HEAD^2 HEAD"));
        assert!(description(name).contains("git diff HEAD~1^2 HEAD"));
        assert!(description(name).contains("--name-only"));
        assert!(description(name).contains("--name-status"));
        assert!(description(name).contains("During conflicts use these lists without HEAD"));
        assert!(
            description(name).contains("collapsed directory as a whole for cached or HEAD diffs")
        );
        assert!(description(name).contains("git diff --cached --name-status"));
        assert!(description(name).contains("git diff --numstat"));
        assert!(description(name).contains("git diff --stat for graphs"));
        assert!(description(name).contains("git diff --shortstat"));
        assert!(description(name).contains("Add --minimal"));
        assert!(description(name).contains("--ignore-submodules=all for paired pointers"));
        assert!(description(name).contains("Git reads never fetch missing objects"));
        assert!(description(name).contains("git show HEAD:./main.rs"));
        assert!(description(name).contains("git ls-files --stage"));
        assert!(description(name).contains("git ls-files --unmerged"));
        assert!(description(name).contains("git ls-files | rg src - | sort"));
        assert!(description(name).contains("Never pipe Git to a registered tool"));
        assert!(description(name).contains("git status -sb for branch and local origin tracking"));
        assert!(
            description(name)
                .contains("If unsupported, use git status --short for changes and merge conflicts")
        );
        assert!(description(name).contains("git show :2:./main.rs"));
        assert!(description(name).contains("git log -5 --oneline"));
        assert!(description(name).contains(r#"argv ["./tool.exe","a&b"]"#));
        assert!(
            description(name)
                .contains(r#"type rows.csv | argv ["./parse.exe"] | argv ["./report.exe"]"#)
        );
        assert!(description(name).contains("read-only project copy for every stage"));
        assert!(description(name).contains("With the desktop package aliases installed"));
        assert!(!description(name).contains("@jq"));
        assert!(!description(name).contains("@python"));
        assert!(!description(name).contains("@coreutils"));
        for alias in [
            "@sort",
            "@uniq",
            "@head",
            "@tail",
            "@tr",
            "@nl",
            "@base64",
            "@fold",
            "@tac",
            "@printf",
            "@seq",
            "@paste",
            "@od",
            "@sha256sum",
            "@truncate",
        ] {
            assert!(description(name).contains(alias), "{name} missing {alias}");
        }
        assert!(
            description(name).contains(r#"argv ["@lua","script.lua"] | findstr /i total | sort"#)
        );
        assert!(
            description(name).contains(r#"argv ["@cat","rows.csv"] | argv ["@cut","-d,","-f1"]"#)
        );
        assert!(description(name).contains(r#"type rows.csv | argv ["@wc","-l"]"#));
        assert!(description(name).contains("git branch --show-current"));
        assert!(description(name).contains("git rev-parse HEAD"));
        assert!(description(name).contains("git diff -- src/main.rs"));
        assert!(description(name).contains("--no-renames"));
    }
    assert!(
        requests[6].body["input"]
            .to_string()
            .contains("stable-input-extra")
    );
    assert!(description("run_js").contains("dir /b | findstr"));
    assert!(description("shell").contains("type README.md | findstr"));
    assert!(description("shell").contains("single command in ConPTY"));
    assert!(
        requests[2].body["input"]
            .to_string()
            .contains("stable-input")
    );
    assert_eq!(
        std::fs::read_to_string(project.join("marker.txt")).unwrap(),
        "stable-input\r\nstable-input-new\r\n"
    );
    assert_eq!(ledger.child_stats().reaped, 8);
}
