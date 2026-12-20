//! The workbench has exactly three GitHub CLI operations. Accept the
//! cross-platform argv only in those forms. No project may choose the
//! executable, its directory, an extension, a shell or a configuration.
use super::*;
use crate::installation::program_files;
use std::{collections::BTreeMap, ffi::OsString};

pub struct IssueCommand {
    args: Vec<String>,
    body: bool,
}

impl IssueCommand {
    fn path() -> io::Result<PathBuf> {
        Ok(program_files()?.join(r"GitHub CLI\gh.exe"))
    }

    pub fn available() -> bool {
        Self::path().and_then(|path| pin_executable(&path)).is_ok()
    }

    /// This is a second check at the Windows launch boundary. The shared
    /// issue service retains responsibility for approval and durable claims.
    pub fn new(args: &[String], body: bool) -> io::Result<Self> {
        let strings: Vec<_> = args.iter().map(String::as_str).collect();
        match (strings.as_slice(), body) {
            (["--version"], false)
            | (["auth", "status", "--active", "--hostname", "github.com"], false)
            | (
                [
                    "auth",
                    "status",
                    "--active",
                    "--hostname",
                    "github.com",
                    "--json",
                    "hosts",
                ],
                false,
            ) => {}
            (
                [
                    "issue",
                    "create",
                    "--repo",
                    repo,
                    "--title",
                    title,
                    "--body-file",
                    "-",
                ],
                true,
            ) if repository(repo) && !title.is_empty() && !title.contains(['\0', '\r', '\n']) => {}
            _ => return Err(denied()),
        }
        Ok(Self {
            args: args.to_owned(),
            body,
        })
    }

    pub fn piped(&self) -> bool {
        self.body
    }
}

fn repository(value: &str) -> bool {
    let Some((owner, repo)) = value
        .strip_prefix("github.com/")
        .and_then(|s| s.split_once('/'))
    else {
        return false;
    };
    !owner.is_empty()
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !matches!(repo, "" | "." | "..")
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

// An allowlist avoids casing ambiguities in Windows environment blocks.
// Preserve the user's standard gh account, configuration and proxy settings.
// No environment, command line or issue data is ever rendered for logs.
fn environment(mut get: impl FnMut(&str) -> Option<OsString>) -> io::Result<Vec<u16>> {
    let system = system_directory()?;
    let root = system.parent().ok_or_else(denied)?;
    let mut vars = BTreeMap::new();
    for key in [
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMDATA",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "HOME",
        "USERNAME",
        "TEMP",
        "TMP",
        "GH_CONFIG_DIR",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "NO_PROXY",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ] {
        if let Some(value) = get(key) {
            vars.insert(key, value);
        }
    }
    vars.insert("PATH", system.as_os_str().to_owned());
    vars.insert("SYSTEMROOT", root.as_os_str().to_owned());
    vars.insert("WINDIR", root.as_os_str().to_owned());
    for (key, value) in [
        ("GH_PROMPT_DISABLED", "1"),
        ("GH_PAGER", "cat"),
        ("PAGER", "cat"),
        ("NO_COLOR", "1"),
        ("CLICOLOR", "0"),
        ("GH_NO_UPDATE_NOTIFIER", "1"),
        ("GH_NO_EXTENSION_UPDATE_NOTIFIER", "1"),
        ("GH_SPINNER_DISABLED", "1"),
        ("GH_TELEMETRY", "0"),
        ("TERM", "dumb"),
    ] {
        vars.insert(key, OsString::from(value));
    }
    let mut env = Vec::new();
    for (key, value) in vars {
        env.extend(key.encode_utf16());
        env.push(b'=' as u16);
        env.extend(value.encode_wide());
        env.push(0);
    }
    env.push(0);
    Ok(env)
}

impl Host {
    pub fn issue(request: IssueCommand) -> io::Result<Self> {
        Self::prepare(
            IssueCommand::path()?,
            &request.args,
            environment(|key| std::env::var_os(key))?,
            request.body,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::{Read, Write},
        time::Duration,
    };

    fn spec(args: &[&str], input: bool) -> io::Result<IssueCommand> {
        IssueCommand::new(
            &args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
            input,
        )
    }

    const TITLE: &str = "🔍 日本語 \"quoted\" & %NAME% <file>";
    const BODY: &str = "reported text\r\n中文\nunchanged\n";
    const CREATE: [&str; 8] = [
        "issue",
        "create",
        "--repo",
        "github.com/owner/repo",
        "--title",
        TITLE,
        "--body-file",
        "-",
    ];

    #[test]
    fn only_the_three_issue_service_operations_accept_an_argv() {
        assert!(spec(&["--version"], false).is_ok());
        let mut auth = vec!["auth", "status", "--active", "--hostname", "github.com"];
        assert!(spec(&auth, false).is_ok());
        auth.extend(["--json", "hosts"]);
        assert!(spec(&auth, false).is_ok());
        auth.push("--show-token");
        assert!(spec(&auth, false).is_err());
        assert!(spec(&CREATE, true).unwrap().piped());
        assert!(spec(&CREATE, false).is_err());
        for (i, bad) in [
            (0, "extension"),
            (1, "delete"),
            (3, "other/owner/repo"),
            (3, "github.com/../repo"),
            (3, "github.com/account/repo/other"),
            (7, "local-file"),
        ] {
            let mut invalid = CREATE;
            invalid[i] = bad;
            assert!(spec(&invalid, true).is_err());
        }
        assert!(spec(&["--version"], true).is_err());
        assert!(spec(&["api", "user"], false).is_err());
    }

    #[test]
    #[ignore = "only launched in an owned Job with a synthetic environment"]
    fn issue_fixture() {
        assert_eq!(std::env::args().next_back().as_deref(), Some(TITLE));
        assert_eq!(std::env::var("GH_PROMPT_DISABLED").unwrap(), "1");
        assert_eq!(std::env::var("APPDATA").unwrap(), "user directory");
        for key in [
            "GH_DEBUG",
            "GH_HOST",
            "GH_REPO",
            "GH_ENTERPRISE_TOKEN",
            "GIT_TRACE",
            "DEBUG",
            "WORKSPACE_MARKER",
        ] {
            assert!(std::env::var_os(key).is_none());
        }
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input).unwrap();
        assert_eq!(input, BODY);
        println!("mock-issue-ok");
    }

    #[test]
    fn a_pinned_mock_receives_a_literal_title_and_only_the_reviewed_stdin() {
        let base = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
        let install = base.path().join("mock GitHub CLI");
        crate::create_private(&install).unwrap();
        let exe = install.join("gh.exe");
        std::io::copy(
            &mut File::open(std::env::current_exe().unwrap()).unwrap(),
            &mut File::create_new(&exe).unwrap(),
        )
        .unwrap();
        let args = [
            "--ignored",
            "--nocapture",
            "--exact",
            "job::host::issue::tests::issue_fixture",
            TITLE,
        ]
        .map(str::to_owned);
        let mut job = Host::prepare(
            exe.clone(),
            &args,
            environment(|name| match name {
                "APPDATA" => Some("user directory".into()),
                "GH_DEBUG"
                | "GH_HOST"
                | "GH_REPO"
                | "GH_ENTERPRISE_TOKEN"
                | "GIT_TRACE"
                | "DEBUG"
                | "WORKSPACE_MARKER" => Some("forbidden".into()),
                _ => None,
            })
            .unwrap(),
            true,
        )
        .unwrap();
        let Pipes {
            mut input,
            mut output,
            mut error,
            group,
        } = job.start().unwrap();
        assert!(group.leader().is_some());
        assert!(fs::rename(&exe, exe.with_extension("other")).is_err());
        job.resume().unwrap();
        input.write_all(BODY.as_bytes()).unwrap();
        drop(input);
        let code = job.wait(Duration::from_secs(15)).unwrap();
        let mut text = String::new();
        output.read_to_string(&mut text).unwrap();
        error.read_to_string(&mut text).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("mock-issue-ok"), "{text}");
        job.retire().unwrap().cleanup.unwrap();
        assert!(group.leader().is_none());
        base.close().unwrap();
    }
}
