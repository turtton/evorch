//! The installed shell must be able to run a real script interpreter
//! without DLLs beside it, a child process, or access to the host checkout.
use sandbox::{SandboxConfig, SpawnLedger, platform};
use serde_json::json;
use std::{fs, time::Instant};
use tools::{Tool, tools::Shell};

const REPORT: &str = r#"
assert(#arg == 5 and arg[2] == "a|b & c" and arg[3] == "" and arg[4] == "%PATH%")
assert(not io.open(arg[5], "rb"))
assert(not io.open("rows.csv", "ab"))
assert(not io.open("denied.txt", "wb"))
local temp = assert(os.getenv("EVORCH_SCRATCH")) .. "\\output"
local out = assert(io.open(temp, "wb"))
local total = 0
local rows = (arg[1] == "file") and io.lines("rows.csv") or io.lines()
for line in rows do
    local a, b = line:match("^(%d+),(%d+)$")
    total = total + assert(tonumber(a)) + assert(tonumber(b))
end
assert(out:write(tostring(total)))
assert(out:close())
local input = assert(io.open(temp, "rb"))
print("lua-" .. arg[1] .. "-" .. input:read("a"))
assert(input:close())
"#;

#[tokio::test]
async fn standalone_lua_reads_a_project_script_and_piped_data_in_isolation() {
    if std::env::var_os("EVORCH_TEST_JS_REQUIRED").is_none() {
        return;
    }
    super::configure_shell_handles();
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("script project");
    let outside = root.path().join("outside.txt");
    fs::create_dir(&project).unwrap();
    fs::write(&outside, "private").unwrap();
    fs::write(project.join("report.lua"), REPORT).unwrap();
    let data = b"1,2\r\n3,4\r\n";
    fs::write(project.join("rows.csv"), data).unwrap();

    let ledger = SpawnLedger::new();
    let policy = platform::detect_owned(SandboxConfig::new(project.clone()), &ledger).unwrap();
    let shell = Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project.clone());
    let start = Instant::now();
    for (input, prefix) in [("file", ""), ("pipe", "type rows.csv | ")] {
        let args = json!([
            "@lua",
            "report.lua",
            input,
            "a|b & c",
            "",
            "%PATH%",
            outside
        ]);
        let result = shell
            .execute(json!({"command":format!("{prefix}argv {args}"),"timeout_ms":15000}))
            .await
            .unwrap();
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            result.content.replace("\r\n", "\n"),
            format!("exit_code: 0\nlua-{input}-10\n")
        );
        assert_eq!(fs::read(project.join("rows.csv")).unwrap(), data);
        assert_eq!(
            fs::read(project.join("report.lua")).unwrap(),
            REPORT.as_bytes()
        );
        assert_eq!(fs::read(&outside).unwrap(), b"private");
        assert!(!project.join("denied.txt").exists());
    }
    let cwd = project.join("試験");
    fs::create_dir_all(cwd.join("data")).unwrap();
    fs::write(cwd.join("report.lua"), REPORT).unwrap();
    fs::write(cwd.join("rows.csv"), data).unwrap();
    fs::write(cwd.join("data/selected.csv"), b"42\n").unwrap();
    let first = json!([
        "@lua",
        "report.lua",
        "file",
        "a|b & c",
        "",
        "%PATH%",
        outside
    ]);
    let second = json!([
        "@lua",
        "-e",
        "assert(io.read('l') == 'lua-file-10'); print('total-10')"
    ]);
    // A registered consumer cannot expand the snapshot selected by an
    // explicit search, even if another stage filters the search output.
    let inspect = json!([
        "@lua",
        "-e",
        r#"
        assert(not io.open('report.lua', 'rb'))
        local path = assert(io.read('l'))
        assert(path:match('selected%.csv$'))
        print('selected-' .. assert(io.open(path)):read('l'))
    "#
    ]);
    for (command, expected) in [
        (format!("argv {first} | argv {second}"), "total-10"),
        (
            format!("rg --files data | sort | argv {inspect}"),
            "selected-42",
        ),
    ] {
        let result = shell
            .execute(json!({
                "command":command, "cwd":"試験", "timeout_ms":30000
            }))
            .await
            .unwrap();
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            result.content.replace("\r\n", "\n"),
            format!("exit_code: 0\n{expected}\n")
        );
    }
    assert_eq!(fs::read(cwd.join("rows.csv")).unwrap(), data);
    assert!(!cwd.join("denied.txt").exists());

    // Wait on the shell's open input pipe while the host verifies both
    // installation pins. The readiness marker avoids racing process startup.
    let _exclusive = super::LUA_INSTALLATION.lock().await;
    let wait = json!([
        "@lua",
        "-e",
        "print('lua-ready'); io.stdout:flush(); assert(io.read('l'))"
    ]);
    let pending = shell
        .execute(json!({
            "command":format!("argv {wait}"), "cwd":"試験", "yield_ms":0, "timeout_ms":30000
        }))
        .await
        .unwrap();
    let job = &pending.detail.as_ref().unwrap()["shell_job"]["job_id"];
    let ready = shell
        .execute(json!({
            "action":"poll", "job_id":job, "return_on":"output", "cursor":0, "max_wait_ms":15000
        }))
        .await
        .unwrap();
    assert!(ready.content.contains("lua-ready"), "{}", ready.content);
    let bundle = std::env::current_exe()
        .unwrap()
        .with_file_name("shell-tools")
        .join("lua");
    let pins = ["lua.exe", "tool.json"].map(|name| bundle.join(name));
    for path in &pins {
        assert!(fs::File::options().write(true).open(path).is_err());
    }
    let stopped = shell
        .execute(json!({
            "action":"stop","job_id":job,"yield_ms":15000
        }))
        .await
        .unwrap();
    assert_eq!(stopped.detail.unwrap()["shell_job"]["status"], "cancelled");
    shell.drain_shell_jobs("").await.unwrap();
    ledger.join_workers().await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (5, 5, 0)
    );
    for path in pins {
        fs::File::options().write(true).open(path).unwrap();
    }
    eprintln!("Isolated Lua scripts took {:?}", start.elapsed());
}
