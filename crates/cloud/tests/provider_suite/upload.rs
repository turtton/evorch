//! C3: the single-file upload, with its failures injected by wrapping the provider's exec.
//! Every provider runs every case through [`upload_cases`].

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use async_trait::async_trait;
use cloud::{
    Capabilities, CheckpointId, CheckpointRef, CloudError, CloudProvider, CreateSpec,
    EnvironmentId, EnvironmentInfo, ExecControl, ExecOutcome, ExecSpec, ExecStream, Op,
    ProviderKind, RelPath, SpendLimit, UploadReject, UsageQuery, UsageReport,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};

use crate::{Harness, create, shell};

/// What the upload cases need of a provider beyond the common harness.
pub trait UploadHarness: Harness {
    /// Where the file `rel` of an environment's workspace is on this machine.
    fn file(&self, env: &EnvironmentId, rel: &str) -> PathBuf;
}

#[derive(Debug, Clone, Default)]
pub struct UploadFixture {
    /// Searched before `PATH` for the commands of the environment.
    pub path_prefix: Option<PathBuf>,
}

/// Which stage of the upload an exec belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Transfer,
    Publish,
    Remove,
    Other,
}

fn stage_of(spec: &ExecSpec) -> Stage {
    if spec.argv()[0] == "rm" {
        return Stage::Remove;
    }
    match spec.argv().get(2) {
        Some(script) if script.contains("mktemp") => Stage::Transfer,
        Some(script) if script.contains("published") => Stage::Publish,
        _ => Stage::Other,
    }
}

/// Makes the error an exec is answered with.
type MakeError = fn() -> CloudError;

enum Fault {
    /// Flips one byte of what is transferred.
    CorruptTransfer,
    /// The transfer answers with this instead of running.
    TransferAnswer(Mutex<Option<Box<dyn AsyncRead + Send + Unpin>>>),
    /// A path line, then endless output, while the input is never read.
    FloodingTransfer(Mutex<Option<DuplexStream>>),
    /// Publishes for real and replaces what it printed.
    ReplacePublishOutput(&'static [u8]),
    /// `mv` renames and then reports a failure.
    FailingAfterRename,
    /// Publishes for real, reads all it prints, and then fails to open with this.
    PublishStartUnknown(MakeError),
    /// Fails to open the publishing exec without running it.
    PublishStartRefused(MakeError),
    /// The transfer may have started and is not run.
    TransferStartUnknown,
}

struct Faulty<'a> {
    inner: &'a dyn CloudProvider,
    fault: Fault,
    publishes: AtomicUsize,
    removes: AtomicUsize,
}

impl<'a> Faulty<'a> {
    fn new(inner: &'a dyn CloudProvider, fault: Fault) -> Self {
        Self {
            inner,
            fault,
            publishes: AtomicUsize::new(0),
            removes: AtomicUsize::new(0),
        }
    }
}

struct Ended;

#[async_trait]
impl ExecControl for Ended {
    async fn wait(&mut self) -> Result<ExecOutcome, CloudError> {
        Ok(ExecOutcome::TransportEnded)
    }

    fn kill(&mut self) -> Result<(), CloudError> {
        Ok(())
    }
}

/// Inverts the first byte written.
struct Corrupting {
    inner: Box<dyn AsyncWrite + Send + Unpin>,
    done: bool,
}

impl AsyncWrite for Corrupting {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.done || data.is_empty() {
            return Pin::new(&mut self.inner).poll_write(context, data);
        }
        let flipped = [!data[0]];
        let written = Pin::new(&mut self.inner).poll_write(context, &flipped);
        if matches!(written, Poll::Ready(Ok(1))) {
            self.done = true;
        }
        written
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(context)
    }
}

#[async_trait]
impl CloudProvider for Faulty<'_> {
    fn kind(&self) -> ProviderKind {
        self.inner.kind()
    }
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    async fn create(&self, spec: &CreateSpec) -> Result<EnvironmentInfo, CloudError> {
        self.inner.create(spec).await
    }
    async fn fork(
        &self,
        from: &CheckpointRef,
        spec: &CreateSpec,
    ) -> Result<EnvironmentInfo, CloudError> {
        self.inner.fork(from, spec).await
    }
    async fn checkpoint(
        &self,
        env: &EnvironmentId,
        comment: Option<&str>,
    ) -> Result<CheckpointId, CloudError> {
        self.inner.checkpoint(env, comment).await
    }
    async fn sleep(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.inner.sleep(env).await
    }
    async fn wake(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.inner.wake(env).await
    }
    async fn destroy(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.inner.destroy(env).await
    }
    async fn list(&self) -> Result<Vec<EnvironmentInfo>, CloudError> {
        self.inner.list().await
    }
    async fn usage(&self, query: &UsageQuery) -> Result<UsageReport, CloudError> {
        self.inner.usage(query).await
    }
    async fn spend_limit(&self, env: &EnvironmentId) -> Result<SpendLimit, CloudError> {
        self.inner.spend_limit(env).await
    }

    async fn exec(&self, env: &EnvironmentId, spec: &ExecSpec) -> Result<ExecStream, CloudError> {
        let stage = stage_of(spec);
        match stage {
            Stage::Publish => {
                self.publishes.fetch_add(1, Ordering::SeqCst);
            }
            Stage::Remove => {
                self.removes.fetch_add(1, Ordering::SeqCst);
            }
            Stage::Transfer | Stage::Other => {}
        }
        match (stage, &self.fault) {
            (Stage::Transfer, Fault::CorruptTransfer) => {
                let mut stream = self.inner.exec(env, spec).await?;
                stream.stdin = Box::new(Corrupting {
                    inner: stream.stdin,
                    done: false,
                });
                Ok(stream)
            }
            (Stage::Transfer, Fault::TransferAnswer(answer)) => Ok(ExecStream {
                stdin: Box::new(tokio::io::sink()),
                stdout: answer.lock().unwrap().take().unwrap(),
                control: Box::new(Ended),
            }),
            (Stage::Transfer, Fault::FloodingTransfer(unread)) => {
                let (stdin, never_read) = tokio::io::duplex(64);
                *unread.lock().unwrap() = Some(never_read);
                let (stdout, mut output) = tokio::io::duplex(64);
                tokio::spawn(async move {
                    let path = b"./.evorch-upload.AAAAAAAAAA\n";
                    if output.write_all(path).await.is_ok() {
                        // Ends when the reader is dropped.
                        while output.write_all(&[b'x'; 32]).await.is_ok() {}
                    }
                });
                Ok(ExecStream {
                    stdin: Box::new(stdin),
                    stdout: Box::new(stdout),
                    control: Box::new(Ended),
                })
            }
            (Stage::Publish, Fault::ReplacePublishOutput(replacement)) => {
                let mut stream = self.inner.exec(env, spec).await?;
                let mut printed = Vec::new();
                stream.stdout.read_to_end(&mut printed).await.unwrap();
                assert_eq!(printed, b"published\n");
                stream.stdout = Box::new(*replacement);
                Ok(stream)
            }
            (Stage::Publish, Fault::FailingAfterRename) => {
                let mut argv = spec.argv().to_vec();
                argv[2] = format!("mv() {{ command mv \"$@\"; return 1; }}\n{}", argv[2]);
                self.inner.exec(env, &ExecSpec::new(argv)?).await
            }
            (Stage::Publish, Fault::PublishStartUnknown(error)) => {
                let mut stream = self.inner.exec(env, spec).await?;
                let mut printed = Vec::new();
                stream.stdout.read_to_end(&mut printed).await.unwrap();
                assert_eq!(printed, b"published\n");
                Err(error())
            }
            (Stage::Publish, Fault::PublishStartRefused(error)) => Err(error()),
            (Stage::Transfer, Fault::TransferStartUnknown) => {
                Err(CloudError::OutcomeUnknown { op: Op::Exec })
            }
            _ => self.inner.exec(env, spec).await,
        }
    }
}

/// A source that counts what is taken from it, to show how much was read.
struct Counted(std::sync::Arc<AtomicUsize>, usize);

impl AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let length = buffer.remaining().min(self.1);
        buffer.put_slice(&vec![b'a'; length]);
        self.1 -= length;
        self.0.fetch_add(length, Ordering::SeqCst);
        Poll::Ready(Ok(()))
    }
}

/// Some data, then an error.
struct Failing(bool);

impl AsyncRead for Failing {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if std::mem::replace(&mut self.0, true) {
            return Poll::Ready(Err(io::Error::other("source broke")));
        }
        buffer.put_slice(b"partial");
        Poll::Ready(Ok(()))
    }
}

fn path(name: &str) -> RelPath {
    RelPath::new(name).unwrap()
}

async fn upload(
    provider: &dyn CloudProvider,
    env: &EnvironmentId,
    dest: &str,
    data: impl AsRef<[u8]>,
) -> Result<(), CloudError> {
    let data = io::Cursor::new(data.as_ref().to_vec());
    provider
        .upload(env, &path(dest), 0o640, Box::new(data))
        .await
}

fn reason(result: Result<(), CloudError>) -> UploadReject {
    match result {
        Err(CloudError::UploadRejected { reason }) => reason,
        other => panic!("not rejected: {other:?}"),
    }
}

async fn temporaries(provider: &dyn CloudProvider, env: &EnvironmentId) -> String {
    shell(provider, env, "find . -name '.evorch-upload.*'").await
}

pub async fn content_and_mode_arrive_and_replace_the_file(harness: &dyn UploadHarness) {
    let provider = harness.provider();
    let env = create(provider, "c3").await;
    let data: Vec<u8> = (0..=255).cycle().take(300_000).collect();
    for dest in ["dir with space/nested/file", "-n"] {
        upload(provider, &env, dest, b"old").await.unwrap();
        upload(provider, &env, dest, &data).await.unwrap();
        let file = harness.file(&env, dest);
        assert!(std::fs::read(&file).unwrap() == data, "{dest}");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o640, "{dest}");
    }
    assert_eq!(temporaries(provider, &env).await, "");
}

pub async fn a_failing_source_publishes_nothing(harness: &dyn UploadHarness) {
    let provider = harness.provider();
    let env = create(provider, "c3").await;
    upload(provider, &env, "file", b"old").await.unwrap();
    let result = provider
        .upload(&env, &path("file"), 0o644, Box::new(Failing(false)))
        .await;
    assert!(matches!(reason(result), UploadReject::SourceFailed(_)));
    assert_eq!(shell(provider, &env, "cat file").await, "old");
    assert_eq!(temporaries(provider, &env).await, "");
}

pub async fn a_digest_mismatch_stops_before_publishing(harness: &dyn UploadHarness) {
    let env = create(harness.provider(), "c3").await;
    let provider = Faulty::new(harness.provider(), Fault::CorruptTransfer);
    let result = upload(&provider, &env, "file", b"content").await;
    assert!(matches!(reason(result), UploadReject::DigestMismatch));
    assert_eq!(provider.publishes.load(Ordering::SeqCst), 0);
    assert_eq!(shell(harness.provider(), &env, "ls -A").await, "");
}

pub async fn an_endless_first_line_is_read_only_to_the_limit(harness: &dyn UploadHarness) {
    let env = create(harness.provider(), "c3").await;
    let taken = std::sync::Arc::new(AtomicUsize::new(0));
    let answer: Box<dyn AsyncRead + Send + Unpin> = Box::new(Counted(taken.clone(), 1 << 20));
    let provider = Faulty::new(
        harness.provider(),
        Fault::TransferAnswer(Mutex::new(Some(answer))),
    );
    let result = upload(&provider, &env, "file", b"content").await;
    assert!(matches!(reason(result), UploadReject::ResponseTooLarge));
    assert!(taken.load(Ordering::SeqCst) <= 4097);
    assert_eq!(provider.publishes.load(Ordering::SeqCst), 0);
}

pub async fn a_path_outside_the_destination_directory_is_refused(harness: &dyn UploadHarness) {
    let env = create(harness.provider(), "c3").await;
    for line in [
        "/etc/.evorch-upload.AAAAAAAAAA\n",
        "./sub/.evorch-upload.AAAAAAAAAA\n",
        "./.evorch-upload.short\n",
        "./file\n",
    ] {
        let answer: Box<dyn AsyncRead + Send + Unpin> =
            Box::new(io::Cursor::new(line.as_bytes().to_vec()));
        let provider = Faulty::new(
            harness.provider(),
            Fault::TransferAnswer(Mutex::new(Some(answer))),
        );
        let result = upload(&provider, &env, "file", b"content").await;
        assert!(
            matches!(reason(result), UploadReject::MalformedResponse),
            "{line}"
        );
        assert_eq!(provider.publishes.load(Ordering::SeqCst), 0);
    }
}

pub async fn output_while_the_input_is_not_read_does_not_stall_the_upload(
    harness: &dyn UploadHarness,
) {
    let env = create(harness.provider(), "c3").await;
    let provider = Faulty::new(
        harness.provider(),
        Fault::FloodingTransfer(Mutex::new(None)),
    );
    // Far more than the unread input pipe holds.
    let result = upload(&provider, &env, "file", vec![0; 1 << 20]).await;
    assert!(matches!(reason(result), UploadReject::ResponseTooLarge));
    assert_eq!(provider.publishes.load(Ordering::SeqCst), 0);
}

pub async fn a_lost_publication_line_is_an_unknown_outcome(harness: &dyn UploadHarness) {
    let env = create(harness.provider(), "c3").await;
    for (replacement, content) in [(&b""[..], "first"), (&b"publ"[..], "second")] {
        let provider = Faulty::new(harness.provider(), Fault::ReplacePublishOutput(replacement));
        let result = upload(&provider, &env, "file", content).await;
        assert!(
            matches!(result, Err(CloudError::OutcomeUnknown { .. })),
            "{result:?}"
        );
        assert_eq!(shell(harness.provider(), &env, "cat file").await, content);
    }
}

pub async fn an_mv_that_fails_after_renaming_is_an_unknown_outcome(harness: &dyn UploadHarness) {
    let env = create(harness.provider(), "c3").await;
    let provider = Faulty::new(harness.provider(), Fault::FailingAfterRename);
    let result = upload(&provider, &env, "file", b"content").await;
    assert!(
        matches!(result, Err(CloudError::OutcomeUnknown { .. })),
        "{result:?}"
    );
    assert_eq!(shell(harness.provider(), &env, "cat file").await, "content");
}

pub async fn a_directory_destination_is_refused_and_left_alone(harness: &dyn UploadHarness) {
    let provider = harness.provider();
    let env = create(provider, "c3").await;
    shell(provider, &env, "mkdir dest && echo kept > dest/kept").await;
    let result = upload(provider, &env, "dest", b"content").await;
    assert!(matches!(reason(result), UploadReject::DestinationNotFile));
    assert_eq!(shell(provider, &env, "ls -A dest").await, "kept\n");
    assert_eq!(temporaries(provider, &env).await, "");
}

pub async fn an_mv_without_atomic_replacement_publishes_nothing(
    make: impl AsyncFnOnce(UploadFixture) -> Box<dyn UploadHarness>,
) {
    let tools = tempfile::tempdir().unwrap();
    let mv = tools.path().join("mv");
    std::fs::write(&mv, "#!/bin/sh\nexit 64\n").unwrap();
    std::fs::set_permissions(&mv, std::fs::Permissions::from_mode(0o755)).unwrap();
    let harness = make(UploadFixture {
        path_prefix: Some(tools.path().to_owned()),
    })
    .await;
    let provider = harness.provider();
    let env = create(provider, "c3").await;
    shell(provider, &env, "printf old > file").await;
    let result = upload(provider, &env, "file", b"new").await;
    assert!(matches!(reason(result), UploadReject::PublishFailed));
    assert_eq!(shell(provider, &env, "cat file").await, "old");
    assert_eq!(temporaries(provider, &env).await, "");
}

pub async fn concurrent_uploads_leave_one_whole_file(harness: &dyn UploadHarness) {
    let provider = harness.provider();
    let env = create(provider, "c3").await;
    let (first, second) = (vec![b'a'; 500_000], vec![b'b'; 400_000]);
    let (one, two) = tokio::join!(
        upload(provider, &env, "file", &first),
        upload(provider, &env, "file", &second),
    );
    one.unwrap();
    two.unwrap();
    let content = std::fs::read(harness.file(&env, "file")).unwrap();
    assert!(content == first || content == second);
    assert_eq!(temporaries(provider, &env).await, "");
}

/// An exec that may have started the publication makes the outcome of the upload unknown,
/// and nothing is sent again or removed.
pub async fn a_publish_that_may_have_started_is_an_unknown_outcome(harness: &dyn UploadHarness) {
    let env = create(harness.provider(), "c3").await;
    let starts: [(MakeError, &str); 2] = [
        (
            || CloudError::Io {
                op: Op::Exec,
                source: io::Error::other("after the start"),
            },
            "first",
        ),
        (|| CloudError::OutcomeUnknown { op: Op::Exec }, "second"),
    ];
    for (start, content) in starts {
        let provider = Faulty::new(harness.provider(), Fault::PublishStartUnknown(start));
        let result = upload(&provider, &env, "file", content).await;
        assert!(
            matches!(result, Err(CloudError::OutcomeUnknown { op: Op::Upload })),
            "{result:?}"
        );
        assert_eq!(shell(harness.provider(), &env, "cat file").await, content);
        assert_eq!(provider.publishes.load(Ordering::SeqCst), 1);
        assert_eq!(provider.removes.load(Ordering::SeqCst), 0);
    }
}

/// The error of a publishing exec that did not start is returned as it is.
pub async fn a_publish_that_did_not_start_keeps_its_error(harness: &dyn UploadHarness) {
    let env = create(harness.provider(), "c3").await;
    upload(harness.provider(), &env, "file", b"old")
        .await
        .unwrap();
    let refusals: [MakeError; 5] = [
        || CloudError::NotConfirmed { op: Op::Exec },
        || CloudError::Unreachable { op: Op::Exec },
        || CloudError::Unauthorized { op: Op::Exec },
        || CloudError::NotAwake { op: Op::Exec },
        || CloudError::Provider {
            op: Op::Exec,
            status: Some(400),
        },
    ];
    for refusal in refusals {
        let provider = Faulty::new(harness.provider(), Fault::PublishStartRefused(refusal));
        let error = upload(&provider, &env, "file", b"new").await.unwrap_err();
        assert_eq!(format!("{error:?}"), format!("{:?}", refusal()));
        assert_eq!(shell(harness.provider(), &env, "cat file").await, "old");
    }
}

/// What is not known to precede the start is taken as possibly after it.
pub async fn an_unlisted_publish_error_is_an_unknown_outcome(harness: &dyn UploadHarness) {
    let env = create(harness.provider(), "c3").await;
    upload(harness.provider(), &env, "file", b"old")
        .await
        .unwrap();
    let errors: [MakeError; 2] = [
        || CloudError::Provider {
            op: Op::Exec,
            status: Some(503),
        },
        || CloudError::Provider {
            op: Op::Exec,
            status: None,
        },
    ];
    for error in errors {
        let provider = Faulty::new(harness.provider(), Fault::PublishStartRefused(error));
        let result = upload(&provider, &env, "file", b"new").await;
        assert!(
            matches!(result, Err(CloudError::OutcomeUnknown { op: Op::Upload })),
            "{result:?}"
        );
        assert_eq!(shell(harness.provider(), &env, "cat file").await, "old");
    }
}

pub async fn a_transfer_that_may_have_started_publishes_nothing(harness: &dyn UploadHarness) {
    let env = create(harness.provider(), "c3").await;
    let provider = Faulty::new(harness.provider(), Fault::TransferStartUnknown);
    let result = upload(&provider, &env, "file", b"content").await;
    assert!(matches!(reason(result), UploadReject::TransferFailed));
    assert_eq!(provider.publishes.load(Ordering::SeqCst), 0);
    assert_eq!(provider.removes.load(Ordering::SeqCst), 0);
}

/// One test for every upload case, over the harness `$harness` builds from a fixture.
macro_rules! upload_cases {
    ($harness:ident) => {
        crate::upload::upload_case!(
            $harness,
            content_and_mode_arrive_and_replace_the_file,
            a_failing_source_publishes_nothing,
            a_digest_mismatch_stops_before_publishing,
            an_endless_first_line_is_read_only_to_the_limit,
            a_path_outside_the_destination_directory_is_refused,
            output_while_the_input_is_not_read_does_not_stall_the_upload,
            a_lost_publication_line_is_an_unknown_outcome,
            an_mv_that_fails_after_renaming_is_an_unknown_outcome,
            a_directory_destination_is_refused_and_left_alone,
            concurrent_uploads_leave_one_whole_file,
            a_publish_that_may_have_started_is_an_unknown_outcome,
            a_publish_that_did_not_start_keeps_its_error,
            an_unlisted_publish_error_is_an_unknown_outcome,
            a_transfer_that_may_have_started_publishes_nothing,
        );

        #[tokio::test]
        async fn an_mv_without_atomic_replacement_publishes_nothing() {
            crate::upload::an_mv_without_atomic_replacement_publishes_nothing(async |fixture| {
                Box::new($harness(fixture).await) as Box<dyn crate::upload::UploadHarness>
            })
            .await;
        }
    };
}

macro_rules! upload_case {
    ($harness:ident, $($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                crate::upload::$name(&$harness(crate::upload::UploadFixture::default()).await)
                    .await;
            }
        )+
    };
}

pub(crate) use {upload_case, upload_cases};
