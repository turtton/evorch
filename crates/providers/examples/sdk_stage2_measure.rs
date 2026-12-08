//! The stage 2 measurement of the Claude Agent SDK backend (ADR 0048), started by a person.
//!
//! It does nothing without a start file that names the question the allowance was given in, the
//! dedicated profile's credential store, the account the measurement is bound to, the bundle,
//! a private directory for the sheet, and the person's confirmation that Extra Usage is off for
//! the account. It is not built into any product and never runs in CI (an example is only
//! compiled there). It drives the same harness and product client as the rehearsals; the only
//! difference is where the client's requests go, and that is not a setting of this program.
//!
//! ```text
//! .agents/skills/sandbox-build/scripts/with-dev-env.sh \
//!     cargo run -p providers --example sdk_stage2_measure -- <start.json>
//! ```
//!
//! It must be started with the process-guard bundle in its environment
//! (`EVORCH_PROCESS_GUARD_BUNDLE`, an absolute path to `guard-bundle.json`): `with-dev-env.sh`
//! prepares and exports it, or export one made by `scripts/guard-artifact.sh prepare`. A binary
//! that is already built is started the same way, through `with-dev-env.sh` or with the variable
//! exported. Without it no launch can start a child.
//! After the sheet is made and before anything is reserved, the harness checks the host side of a
//! launch locally and writes the result to the sheet (`preflight`): the socket path under the
//! session directory, the guard bundle, bubblewrap and the bundle's hash. Anything missing ends the
//! run with nothing reserved or sent, and the sheet of that run stays: a second start of the same
//! question needs that sheet moved aside by the person first (a measurement is made once).
//!
//! The session directories are under a short fixed base (`$XDG_RUNTIME_DIR/evorch-s2`, else
//! `/tmp/evorch-s2`, mode 0700) and do not follow `TMPDIR`: a relay socket path is limited to
//! 107 bytes.
//!
//! The native comparison is not wired into this program (this PR is the SDK's only): a start file
//! that asks for it is refused. Allowing it needs a native driver wired and rehearsed first, in a
//! PR of its own.
//!
//! `window_began_unix_secs` is when the allowance's first official connection was made: the
//! login that was made for it counts, and the time it took is not given back. The measurement
//! ends `window_secs` after it, and no call outlives that.

use std::{
    path::PathBuf,
    time::{Duration, UNIX_EPOCH},
};

use providers::{
    ProviderAuth, ToolSpec,
    provider::claude_agent_sdk::{
        AccountId, ClaudeAgentSdkClient, SdkLaunch, SdkSettings, install_host_services,
        measure::{
            driver::{ClientDriver, RequestShape},
            plan::{Harness, Pace, Start},
        },
    },
};
use sandbox::SpawnLedger;
use serde::Deserialize;

const MODEL: &str = "claude-sonnet-4-6";
const SYSTEM: &str = "You are a measurement fixture. Answer as briefly as you can.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartFile {
    question_id: String,
    store: PathBuf,
    expected_account: String,
    bundle: PathBuf,
    sheet_dir: PathBuf,
    window_secs: u64,
    window_began_unix_secs: u64,
    #[serde(default)]
    native: bool,
    #[serde(default)]
    repeat: bool,
    extra_usage_off_confirmed: bool,
}

fn refuse(message: &str) -> ! {
    eprintln!("sdk_stage2_measure: {message}");
    std::process::exit(2);
}

/// The base of the session directories: short, fixed, and private to this user. A session's relay
/// socket lives under it, and the path of a unix socket is limited to 107 bytes, so it must not
/// follow `TMPDIR` (a thread's temporary directory alone can be 70 bytes).
fn work_base() -> PathBuf {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let own = std::fs::metadata("/proc/self")
        .unwrap_or_else(|e| refuse(&format!("the process's own user cannot be read: {e}")))
        .uid();
    let root = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.as_os_str().len() <= 24)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let base = root.join("evorch-s2");
    match std::fs::symlink_metadata(&base) {
        Ok(meta) => {
            if !meta.is_dir() || meta.uid() != own || meta.mode() & 0o077 != 0 {
                refuse(&format!(
                    "{} is not a private (0700) directory of this user",
                    base.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&base)
                .unwrap_or_else(|e| refuse(&format!("work directory: {e}")));
        }
        Err(e) => refuse(&format!("work directory: {e}")),
    }
    base
}

#[tokio::main]
async fn main() {
    let Some(path) = std::env::args().nth(1) else {
        refuse("needs a start file; nothing was started");
    };
    let file: StartFile = std::fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))
        .unwrap_or_else(|e| refuse(&format!("the start file cannot be read: {e}")));
    if file.native {
        refuse(
            "the native comparison is not wired into this program (it needs a native driver \
             wired and rehearsed in a PR of its own first); start with `native: false`",
        );
    }
    let Some(expected) = AccountId::parse(&file.expected_account) else {
        refuse("the expected account is not an account digest");
    };
    let base = work_base();
    let work = base.join(std::process::id().to_string());
    let start = Start {
        question_id: file.question_id,
        store: file.store.clone(),
        expected_account: file.expected_account,
        sheet_dir: file.sheet_dir,
        began_at: UNIX_EPOCH + Duration::from_secs(file.window_began_unix_secs),
        window: Duration::from_secs(file.window_secs),
        native: false,
        repeat: file.repeat,
        extra_usage_off_confirmed: file.extra_usage_off_confirmed,
    };
    let temp = std::env::temp_dir();
    let armed = start
        .arm(&[temp.as_path(), base.as_path()])
        .unwrap_or_else(|e| refuse(&format!("{e}; nothing was started")));
    install_host_services(SpawnLedger::new(), &base)
        .unwrap_or_else(|e| refuse(&format!("host services: {e}")));
    let settings = SdkSettings {
        profile: "stage2".into(),
        account_id: expected.as_str().to_owned(),
        models: vec![MODEL.into()],
        bundle_dir: file.bundle,
        launch: SdkLaunch::LiveMeasured {
            store: file.store,
            expected: expected.clone(),
        },
    };
    let shape = RequestShape {
        model: MODEL.into(),
        system: SYSTEM.into(),
        tools: vec![ToolSpec {
            name: "read".into(),
            description: "A host tool of the stage 2 measurement fixture".into(),
            description_overridden: false,
            codex_nullable_closed_v1: false,
            input_schema: serde_json::json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        }],
        reasoning_effort: "low".into(),
    };
    let driver = ClientDriver::new(
        ClaudeAgentSdkClient::new(settings.clone(), None),
        ProviderAuth::new(expected.as_str()),
        shape,
        true,
    )
    .with_local_check(settings);
    let report = Harness::new(armed, &driver, None, Pace::default())
        .run()
        .await;
    // Counts and closed words only: the sheet holds the rest, and it is the person's.
    println!("ending: {:?}", report.ending);
    println!(
        "calls: {} (sdk attempts left {}, native {})",
        report.calls.len(),
        report.sdk_left,
        report.native_left
    );
    println!("cache check passed: {:?}", report.cache_passed);
    println!("parallel pair (sent, never a 2/2): {:?}", report.parallel);
    println!("not measured: {:?}", report.unmeasured);
    println!(
        "refusals confirmed {}; most resends they can have caused {} (a maximum, not a count)",
        report.refusals_confirmed, report.resends_max_expected
    );
    println!("sessions ended and confirmed gone: {}", report.reclaimed);
    println!("sheet: {}", report.sheet.display());
    // The harness has ended every session and waited for its processes before it returned; the
    // directory is removed only after that, and kept when that could not be confirmed.
    if report.reclaimed {
        let _ = std::fs::remove_dir_all(&work);
    } else {
        eprintln!(
            "sdk_stage2_measure: not every session was confirmed gone; {} is kept",
            work.display()
        );
        std::process::exit(3);
    }
}
