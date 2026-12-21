//! Keep the real Git for Windows write path behind the existing host review.
//! Only the two synthetic repositories can participate in this round trip.
use super::*;
use std::{fs, time::Instant};
use windows_security::installation::{Directory, MachineGit};

const SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
$git = '__PINNED_IMAGE__'
$usr = '__GIT_HELPERS__'
$system = [Environment]::SystemDirectory
$bin = [IO.Path]::GetDirectoryName($git)
$here = $PWD.ProviderPath
foreach ($key in [Environment]::GetEnvironmentVariables().Keys) {
    [Environment]::SetEnvironmentVariable($key, [System.Management.Automation.Language.NullString]::Value, 'Process')
}
$env:SystemRoot = [IO.Path]::GetDirectoryName($system)
$env:ComSpec = "$system\cmd.exe"
$env:PATH = "$bin;$usr;$system"
$env:HOME = $here
$env:TEMP = $here
$env:TMP = $here
$env:GIT_CONFIG_GLOBAL = "$here\empty-config"
$env:GIT_CONFIG_NOSYSTEM = '1'
$env:GIT_ATTR_NOSYSTEM = '1'
$env:GIT_TERMINAL_PROMPT = '0'
$env:GIT_ALLOW_PROTOCOL = 'file'
$env:GIT_CEILING_DIRECTORIES = [IO.Path]::GetDirectoryName($here)
function Invoke-FixtureGit {
    & $git --no-pager -c core.hooksPath=no-hooks -c core.autocrlf=false -c credential.helper= -c user.name=Fixture -c user.email=fixture@example.invalid -c commit.gpgSign=false -c gc.auto=0 @args
    if ($LASTEXITCODE) { throw "Git failed ($LASTEXITCODE) on $args" }
}
Invoke-FixtureGit init --template= --initial-branch=fixture
Invoke-FixtureGit init --template= --bare --initial-branch=fixture ../remote.git
Invoke-FixtureGit add -- sample.txt
Invoke-FixtureGit commit -m fixture
Invoke-FixtureGit push ../remote.git refs/heads/fixture:refs/heads/fixture
Invoke-FixtureGit fetch --no-tags ../remote.git refs/heads/fixture:refs/check/fetched
$source = Invoke-FixtureGit hash-object --no-filters -- sample.txt
$read = Invoke-FixtureGit rev-parse refs/check/fetched:sample.txt
if (!$source -or $source -cne $read) { throw 'Fetched file differs' }
[Console]::WriteLine('local-git-ok')"#;

pub(super) async fn approved_local_round_trip() {
    let (root, project, git, helpers) = tokio::task::spawn_blocking(|| {
        let temp = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
        let root = temp.path().join("private");
        windows_security::create_private(&root).unwrap();
        let project = root.join("作業 with spaces");
        windows_security::create_private(&project).unwrap();
        fs::write(project.join("sample.txt"), b"synthetic input\n").unwrap();
        // The file transport uses sh.exe and Git's local pack helpers.
        // Resolve them only inside the same machine installation.
        let git = MachineGit::pin().unwrap();
        let base = git.path().ancestors().nth(3).unwrap();
        let helpers = Directory::pin(&base.join(r"usr\bin")).unwrap();
        windows_security::validate_installation(&helpers.dos_path().unwrap().join("sh.exe"))
            .unwrap();
        (temp, project, git, helpers)
    })
    .await
    .unwrap();

    let ledger = SpawnLedger::new();
    let boundary = sandbox::SandboxBoundary::new(project.clone()).scratch_only_writes();
    let policy = platform::detect_owned(SandboxConfig::from_boundary(boundary), &ledger).unwrap();
    let shell = Shell::new(policy)
        .with_spawn_ledger(ledger.clone())
        .with_default_cwd(project.clone());
    let review = Arc::new(Review::default());
    shell.set_shell_escalation(review.clone(), composition::unsandboxed());
    assert!(
        shell
            .execute(json!({"command":"git add -- sample.txt"}))
            .await
            .is_err()
    );
    assert!(review.0.lock().unwrap().is_empty());
    let quoted = |path: &std::path::Path| path.to_str().unwrap().replace('\'', "''");
    let command = SCRIPT
        .replace("__PINNED_IMAGE__", &quoted(git.path()))
        .replace("__GIT_HELPERS__", &quoted(helpers.dos_path().unwrap()));
    let script = format!(
        "# Windows PowerShell -NoProfile -NonInteractive\n[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)\n{command}"
    );
    let mut call = json!({
        "command":command, "sandbox_access":"unsandboxed",
        "justification":"refuse this", "timeout_ms":30000
    });
    let denied = shell.execute(call.clone()).await.unwrap();
    assert!(denied.is_error && denied.content.contains("fixture refused"));
    assert_eq!(ledger.child_stats().registered, 0);
    let remote = project.parent().unwrap().join("remote.git");
    assert!(!project.join(".git").try_exists().unwrap() && !remote.try_exists().unwrap());
    assert_eq!(
        fs::read(project.join("sample.txt")).unwrap(),
        b"synthetic input\n"
    );

    call["justification"] = json!("test an approved invocation");
    let start = Instant::now();
    let result = shell.execute(call).await.unwrap();
    eprintln!("Reviewed local Git round trip took {:?}", start.elapsed());
    assert!(
        !result.is_error && result.content.contains("local-git-ok"),
        "{}",
        result.content
    );
    assert_eq!(*review.0.lock().unwrap(), [script.clone(), script]);
    shell.drain_shell_jobs("").await.unwrap();
    ledger.join_workers().await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0)
    );

    drop(shell);
    drop(ledger);
    tokio::task::spawn_blocking(move || {
        let index = project.join(".git");
        assert!(index.join("index").is_file());
        let head = fs::read_to_string(index.join("refs/heads/fixture")).unwrap();
        assert_eq!(head.trim().len(), 40);
        assert!(head.trim().bytes().all(|ch| ch.is_ascii_hexdigit()));
        for path in [
            remote.join("refs/heads/fixture"),
            index.join("refs/check/fetched"),
        ] {
            assert_eq!(fs::read_to_string(path).unwrap(), head);
        }
        assert_eq!(
            fs::read(project.join("sample.txt")).unwrap(),
            b"synthetic input\n"
        );
        drop((git, helpers));
        root.close().unwrap();
    })
    .await
    .unwrap();
}
