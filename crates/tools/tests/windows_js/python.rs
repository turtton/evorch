//! Exercise the real Windows embeddable interpreter from a private test
//! installation. The launch goes through the ordinary isolated shell.
use sandbox::{SandboxConfig, SpawnLedger, platform};
use serde_json::json;
use std::{fs, time::Instant};
use tools::{Tool, tools::Shell};

#[path = "python_loader.rs"]
mod loader;

const REPORT: &str = r#"
import csv, json, os, sys, time
assert sys.flags.isolated and sys.flags.ignore_environment and sys.flags.no_site
assert 'site' not in sys.modules
archive = os.path.join(os.path.dirname(sys.executable), 'python314.zip')
assert [os.path.normcase(p) for p in sys.path] == [os.path.normcase(archive)], sys.path
assert os.path.normcase(json.__file__).startswith(os.path.normcase(archive + os.sep))
assert os.path.basename(os.getcwd()) == '試験'
with open('rows.csv', encoding='utf-8') as f:
    rows = list(csv.reader(f))
try:
    with open('rows.csv', 'ab') as f:
        f.write(b'changed')
except PermissionError:
    pass
else:
    raise AssertionError('writable project')
with open(os.path.join(os.environ['EVORCH_SCRATCH'], 'result'), 'w') as f:
    f.write('scratch')
if sys.argv[1] == 'wait':
    print('python-ready', flush=True)
    time.sleep(60)
else:
    assert sys.argv[1:] == ['a|b & c']
    print(json.dumps([int(a) + int(b) for a, b in rows]))
"#;

#[tokio::test]
async fn portable_python_uses_the_pinned_standard_library() {
    if std::env::var_os("EVORCH_TEST_JS_REQUIRED").is_none() {
        return;
    }
    super::configure_shell_handles();
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project with spaces");
    let cwd = project.join("試験");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join("report.py"), REPORT).unwrap();
    fs::write(cwd.join("json.py"), "raise RuntimeError('shadowed')").unwrap();
    fs::write(cwd.join("python314._pth"), ".\nimport site\n").unwrap();
    fs::write(cwd.join("rows.csv"), b"1,2\n3,4\n").unwrap();
    let ledger = SpawnLedger::new();
    let policy = platform::detect_owned(SandboxConfig::new(project.clone()), &ledger).unwrap();
    let shell = Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project);
    let start = Instant::now();
    let first = json!(["@python-test", "report.py", "a|b & c"]);
    let second = json!([
        "@python-test",
        "-c",
        "import json, sys; print('total', sum(json.load(sys.stdin)))"
    ]);
    let result = shell
        .execute(json!({
            "command": format!("argv {first} | argv {second}"),
            "cwd":"試験",
            "timeout_ms":30000,
        }))
        .await
        .unwrap();
    if result.is_error || !result.content.contains("total 10") {
        loader::diagnose(&shell, &ledger).await;
    }
    assert!(
        !result.is_error && result.content.contains("total 10"),
        "{}",
        result.content
    );
    eprintln!("Isolated Python pipeline took {:?}", start.elapsed());
    assert_eq!(fs::read(cwd.join("rows.csv")).unwrap(), b"1,2\n3,4\n");

    // A registered consumer does not enlarge an explicit search. It
    // receives only the listed subtree, even with an intervening filter.
    fs::create_dir(cwd.join("data")).unwrap();
    fs::write(cwd.join("data/selected.csv"), b"42\n").unwrap();
    let inspect = json!([
        "@python-test",
        "-c",
        "import os, sys; assert not os.path.exists('report.py'); p, = sys.stdin.read().splitlines(); assert os.path.basename(p) == 'selected.csv'; print('selected', open(p).read().strip())"
    ]);
    let scoped = shell
        .execute(json!({
            "command":format!("rg --files data | sort | argv {inspect}"),
            "cwd":"試験","timeout_ms":30000,
        }))
        .await
        .unwrap();
    assert!(
        !scoped.is_error && scoped.content.contains("selected 42"),
        "{}",
        scoped.content
    );

    let result = shell
        .execute(json!({
            "command":r#"argv ["@python-test","report.py","wait"]"#,
            "cwd":"試験","yield_ms":0,"timeout_ms":30000,
        }))
        .await
        .unwrap();
    let job = &result.detail.as_ref().unwrap()["shell_job"]["job_id"];
    let ready = shell
        .execute(json!({
            "action":"poll","job_id":job,"return_on":"output","cursor":0,"max_wait_ms":15000
        }))
        .await
        .unwrap();
    assert!(ready.content.contains("python-ready"), "{}", ready.content);
    let bundle = std::env::current_exe()
        .unwrap()
        .with_file_name("shell-tools")
        .join("python-test");
    let data = ["python314.zip", "python314._pth"].map(|name| bundle.join(name));
    for path in &data {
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
        (3, 3, 0)
    );
    for path in data {
        fs::File::options().write(true).open(path).unwrap();
    }
}
