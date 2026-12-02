//! A model's shell start waits for the same input as a poll, then hands the
//! running job over. Real processes are held behind FIFOs, never sleeps; the
//! virtual clock stays paused until the wake has been observed.
use super::*;
use sandbox::DirectSandbox;
use serde_json::{Value, json};
use std::future::Future;
use std::task::Poll;

const NOTICE: &str = "A message arrived, so this wait ended";

fn shell() -> Shell {
    Shell::new(Arc::new(DirectSandbox::new_unchecked()))
}

fn fifo(directory: &std::path::Path, name: &str) -> std::path::PathBuf {
    let path = directory.join(name);
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    path
}

/// Releases a process blocked reading `fifo`. Opening a FIFO for writing
/// completes when the reader opens it, so this is itself the readiness signal.
async fn release(fifo: std::path::PathBuf) {
    use std::io::Write;
    tokio::task::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(fifo)
            .unwrap()
            .write_all(b"go\n")
            .unwrap();
    })
    .await
    .unwrap();
}

#[derive(Debug)]
struct Wake(tokio::sync::watch::Sender<bool>);
impl crate::executor::ShellInputControl for Wake {
    fn begin_wait(&self) -> tokio::sync::watch::Receiver<bool> {
        self.0.subscribe()
    }
}

fn model_context(
    run: &str,
    wake: &tokio::sync::watch::Sender<bool>,
    policy: crate::executor::ShellWaitPolicy,
) -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: run.into(),
        thread_id: Some("thread".into()),
        call_id: Some("call".into()),
        shell_wait_policy: policy,
        shell_input: Some(Arc::new(Wake(wake.clone()))),
        ..Default::default()
    }
}

/// The same owner as [`model_context`] without an input source, so later
/// control calls wait on the job alone.
fn plain_context(run: &str) -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: run.into(),
        thread_id: Some("thread".into()),
        call_id: Some("call".into()),
        ..Default::default()
    }
}

fn detail(result: &ToolResult) -> &Value {
    &result.detail.as_ref().unwrap()["shell_job"]
}

async fn pending<F: Future>(future: std::pin::Pin<&mut F>) {
    let mut future = future;
    std::future::poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn input_ends_an_omitted_yield_start_and_a_poll_collects_the_same_process() {
    let shell = shell();
    let directory = tempfile::tempdir().unwrap();
    let gate = fifo(directory.path(), "gate");
    let (wake, _) = tokio::sync::watch::channel(false);
    let ctx = model_context(
        "omitted",
        &wake,
        crate::executor::ShellWaitPolicy::AutoYield,
    );
    let command = format!(
        "printf 'x\\n' >> starts; IFS= read -r _ < '{}'; printf 'done\\n'; exit 7",
        gate.display()
    );
    let mut starting = std::pin::pin!(
        shell.execute_with_context(&ctx, json!({"command": command, "cwd": directory.path()}))
    );
    pending(starting.as_mut()).await;
    wake.send_replace(true);
    let result = ready_now(starting.as_mut()).await.unwrap();
    assert_eq!(detail(&result)["status"], "running");
    let handle = detail(&result)["job_id"].as_str().unwrap().to_owned();
    assert!(result.content.contains(NOTICE), "{}", result.content);
    assert!(
        result
            .content
            .contains(&format!("action:poll with job_id:{handle}"))
    );
    assert!(result.content.contains("Stdin is closed"));
    assert!(!result.content.contains("10000 ms"));
    // The process lives on: release it and collect its end from the same handle.
    tokio::time::resume();
    release(gate).await;
    let end = shell
        .execute_with_context(
            &plain_context("omitted"),
            json!({"action":"poll","job_id":handle}),
        )
        .await
        .unwrap();
    assert_eq!(detail(&end)["exit_code"], 7);
    assert!(end.content.contains("done"));
    assert!(!end.content.contains(NOTICE));
    // The first result was returned before the end and is not rewritten.
    assert_eq!(detail(&result)["status"], "running");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("starts")).unwrap(),
        "x\n"
    );
    shell.drain_shell_jobs("omitted").await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn input_ends_an_explicit_yield_start_and_keeps_stdin_open() {
    let shell = shell();
    let (wake, _) = tokio::sync::watch::channel(false);
    let ctx = model_context(
        "explicit",
        &wake,
        crate::executor::ShellWaitPolicy::AutoYield,
    );
    let mut starting = std::pin::pin!(shell.execute_with_context(
        &ctx,
        json!({"command":"IFS= read -r line; printf 'got:%s' \"$line\"", "yield_ms":600_000})
    ));
    pending(starting.as_mut()).await;
    wake.send_replace(true);
    let result = ready_now(starting.as_mut()).await.unwrap();
    let handle = detail(&result)["job_id"].as_str().unwrap().to_owned();
    assert_eq!(detail(&result)["status"], "running");
    assert!(result.content.contains(NOTICE), "{}", result.content);
    assert!(result.content.contains(&format!("job_id:{handle}")));
    assert!(!result.content.contains("Stdin is closed"));
    tokio::time::resume();
    let plain = plain_context("explicit");
    shell
        .execute_with_context(
            &plain,
            json!({"action":"stdin","job_id":handle,"input":"go\n","yield_ms":0}),
        )
        .await
        .unwrap();
    let end = shell
        .execute_with_context(&plain, json!({"action":"poll","job_id":handle}))
        .await
        .unwrap();
    assert_eq!(detail(&end)["exit_code"], 0);
    assert!(end.content.contains("got:go"));
    shell.drain_shell_jobs("explicit").await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn input_that_arrived_before_the_start_returns_the_handle_at_once() {
    let shell = shell();
    let (wake, _) = tokio::sync::watch::channel(true);
    let ctx = model_context("early", &wake, crate::executor::ShellWaitPolicy::AutoYield);
    let mut starting = std::pin::pin!(shell.execute_with_context(
        &ctx,
        json!({"command":"IFS= read -r _", "yield_ms":600_000})
    ));
    let result = ready_now(starting.as_mut()).await.unwrap();
    assert_eq!(detail(&result)["status"], "running");
    assert!(result.content.contains(NOTICE), "{}", result.content);
    shell.drain_shell_jobs("early").await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_zero_yield_and_an_internal_terminal_wait_ignore_input() {
    let shell = shell();
    let directory = tempfile::tempdir().unwrap();
    let gate = fifo(directory.path(), "gate");
    let (wake, _) = tokio::sync::watch::channel(true);

    let zero = shell
        .execute_with_context(
            &model_context("zero", &wake, crate::executor::ShellWaitPolicy::AutoYield),
            json!({"command":"IFS= read -r _", "yield_ms":0}),
        )
        .await
        .unwrap();
    assert_eq!(detail(&zero)["status"], "running");
    assert!(!zero.content.contains(NOTICE));
    shell.drain_shell_jobs("zero").await.unwrap();

    // `UntilTerminal` (run_js, verifiers) never returns a handle for input.
    let command = format!("IFS= read -r _ < '{}'; printf finished", gate.display());
    let ctx = model_context(
        "terminal",
        &wake,
        crate::executor::ShellWaitPolicy::UntilTerminal,
    );
    let mut waiting = std::pin::pin!(shell.execute_with_context(&ctx, json!({"command":command})));
    pending(waiting.as_mut()).await;
    tokio::time::resume();
    release(gate).await;
    let result = waiting.await.unwrap();
    assert!(result.content.contains("finished"), "{}", result.content);
    assert!(!result.content.contains(NOTICE));
}

/// Drives `future` once and requires it to finish: a wake must end a wait by
/// itself, not by letting the paused clock advance to a deadline.
async fn ready_now<F: Future>(mut future: std::pin::Pin<&mut F>) -> F::Output {
    std::future::poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(output) => Poll::Ready(output),
        Poll::Pending => panic!("the wake must end the wait without a timer"),
    })
    .await
}
