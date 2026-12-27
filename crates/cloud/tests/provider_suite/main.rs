//! The provider contract (ADR 0056 §9), run against the local test provider and against the
//! Fly provider over a local fake.
//!
//! [`contract`] holds what every provider must satisfy; [`Expect`] adds the guarantees a
//! particular implementation gives on top. Another provider reuses the cases with its own
//! harness.
#![cfg(unix)]

mod contract;
mod fly;
mod fly_tls;
mod fly_ws;
mod local;
mod support {
    pub mod fly_fake;
}
// It reads `/proc`.
#[cfg(target_os = "linux")]
mod token_isolation;
// The default upload needs GNU coreutils on the far side (`mv -T`, `sha256sum`), which only
// the Linux test host has.
#[cfg(target_os = "linux")]
mod upload;

use cloud::{CloudProvider, CreateSpec, EnvironmentId, EnvironmentName, ExecOutcome, ExecSpec};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What a harness claims about its provider beyond the common contract.
#[derive(Debug, Clone, Copy)]
pub struct Expect {
    pub exits_proven: bool,
    pub machine_verified: bool,
    pub confirms_stop_and_start: bool,
    pub checks_before_exec: bool,
    pub reports_not_found: bool,
    pub kills_exec_on_sleep: bool,
    pub command_runs_locally: bool,
    pub confirms_destroy: bool,
}

pub trait Harness: Send + Sync {
    fn provider(&self) -> &dyn CloudProvider;
    fn expect(&self) -> Expect;
}

pub async fn create(provider: &dyn CloudProvider, name: &str) -> EnvironmentId {
    let spec = CreateSpec {
        name: EnvironmentName::new(name).unwrap(),
    };
    provider.create(&spec).await.unwrap().id
}

/// Runs a command to its end, writing `input` and reading the output together.
pub async fn run(
    provider: &dyn CloudProvider,
    env: &EnvironmentId,
    argv: &[&str],
    input: &[u8],
) -> (Vec<u8>, ExecOutcome) {
    let spec = ExecSpec::new(argv.iter().copied()).unwrap();
    let mut stream = provider.exec(env, &spec).await.unwrap();
    let mut stdin = stream.stdin;
    let mut output = Vec::new();
    let ((), read) = tokio::join!(
        async move {
            // A command that does not read its input may end first.
            let _ = stdin.write_all(input).await;
        },
        stream.stdout.read_to_end(&mut output),
    );
    read.unwrap();
    (output, stream.control.wait().await.unwrap())
}

/// The output of a shell script that must succeed.
pub async fn shell(provider: &dyn CloudProvider, env: &EnvironmentId, script: &str) -> String {
    let (output, outcome) = run(provider, env, &["sh", "-c", script], b"").await;
    assert_eq!(outcome, ExecOutcome::Exited(0), "{script}");
    String::from_utf8(output).unwrap()
}
