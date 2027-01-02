//! Measurement only (#1789): how long the host mutex is held by `FinishAttachment` of a 50 MiB
//! video and by the `SendChat` that commits attachments, with the files in the page cache and
//! evicted from it. Nothing here asserts anything about time.
//!
//! An uncontended `HostBackend::request` holds the host mutex for the command handler, so its
//! duration is the hold time. Run it with `TMPDIR` on the disk to be measured (a tmpfs cannot be
//! evicted), in release mode for the numbers of a shipped build:
//!
//! `cargo test --release -p evorch-core --lib attachment_measure -- --ignored --nocapture`
//!
//! Only the measured files are evicted (`fsync`, then `POSIX_FADV_DONTNEED`); the pages still
//! resident afterwards are counted with `mincore` and printed.
use super::web_send_tests::{open, run_of, send, web_session};
use super::*;
use sandbox::attachments::AttachmentRoot;
use std::{fs::File, os::fd::AsRawFd, path::Path, time::Instant};
use workbench_protocol::{
    commands::{Command, CommandResult},
    conversation::{
        ATTACHMENT_CHUNK_BYTES, ATTACHMENT_FILE_BYTES, ConversationResult,
        VIDEO_ATTACHMENT_FILE_BYTES,
    },
    namespaces::ConversationCommand,
};

const ROUNDS: usize = 10;

/// Flushes and evicts one file, and returns the pages of it that stayed in memory.
fn evict(path: &Path) -> usize {
    let file = File::open(path).unwrap();
    // Dirty pages cannot be dropped.
    file.sync_all().unwrap();
    let length = file.metadata().unwrap().len() as usize;
    // SAFETY: the descriptor is open, the mapping covers exactly the file and is unmapped
    // before return, and `resident` holds one byte for each of its pages.
    unsafe {
        assert_eq!(
            libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED),
            0
        );
        let page = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let address = libc::mmap(
            std::ptr::null_mut(),
            length,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        );
        assert_ne!(address, libc::MAP_FAILED);
        let mut resident = vec![0u8; length.div_ceil(page)];
        assert_eq!(libc::mincore(address, length, resident.as_mut_ptr()), 0);
        assert_eq!(libc::munmap(address, length), 0);
        resident.iter().filter(|state| *state & 1 == 1).count()
    }
}

struct Fixture {
    backend: Arc<HostBackend>,
    attachments: AttachmentRoot,
    requests: usize,
}

impl Fixture {
    /// One command and the milliseconds it held the host mutex.
    async fn timed(&mut self, body: RequestBody) -> (ReplyEnvelope, f64) {
        self.requests += 1;
        let request = RequestEnvelope {
            request_id: RequestId::new(format!("measure-{}", self.requests)).unwrap(),
            session_id: SessionId::new("web-session").unwrap(),
            body,
        };
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let context = web_session().1;
            let begin = Instant::now();
            let reply = backend.request(request, context);
            (reply, begin.elapsed().as_secs_f64() * 1000.0)
        })
        .await
        .unwrap()
    }

    async fn conversation(&mut self, command: ConversationCommand) -> (ConversationResult, f64) {
        let (reply, milliseconds) = self
            .timed(RequestBody::Command(Command::Conversation(command)))
            .await;
        let ReplyResult::Success(ReplyPayload::Command(reply)) = reply.result else {
            panic!("{:?}", reply.result)
        };
        let Some(CommandResult::Conversation(result)) = reply.result.map(|result| *result) else {
            panic!("a conversation result")
        };
        (result, milliseconds)
    }

    /// Begins and appends a whole file; the caller times its Finish.
    async fn append(&mut self, thread: &str, filename: &str, length: u64) -> AttachmentId {
        let (begun, _) = self
            .conversation(ConversationCommand::BeginAttachment {
                project: ProjectId::new("p").unwrap(),
                thread: ThreadId::new(thread).unwrap(),
                client_upload_id: format!("draft-{}", self.requests),
                filename: filename.into(),
                media_type_hint: "application/octet-stream".into(),
                byte_length: length,
            })
            .await;
        let ConversationResult::AttachmentBegun { upload_id, .. } = begun else {
            panic!("the upload begins")
        };
        // Every measured length is whole chunks. A chunk of zeros is one byte more than a
        // multiple of three, so its base64 ends in "AA==".
        assert_eq!(length % ATTACHMENT_CHUNK_BYTES as u64, 0);
        let chunk = "A".repeat(ATTACHMENT_CHUNK_BYTES / 3 * 4) + "AA==";
        for offset in (0..length).step_by(ATTACHMENT_CHUNK_BYTES) {
            self.conversation(ConversationCommand::AppendAttachment {
                upload_id: upload_id.clone(),
                offset,
                data_base64: chunk.clone(),
            })
            .await;
        }
        upload_id
    }

    fn staged(&self, thread: &str, id: &AttachmentId, state: &str) -> std::path::PathBuf {
        self.attachments
            .path()
            .join(AttachmentRoot::thread_name(thread))
            .join("staging")
            .join(format!("{id}.{state}"))
    }

    /// Sends `ids` to `thread`, times it and waits for the turn to end.
    async fn send(
        &mut self,
        events: &mut event_bus::EventReceiver,
        thread: &str,
        ids: Vec<AttachmentId>,
    ) -> f64 {
        self.requests += 1;
        let mut request = send(thread, self.requests);
        let RequestBody::Command(Command::Conversation(ConversationCommand::SendChat(chat))) =
            &mut request.body
        else {
            unreachable!()
        };
        chat.attachments = ids;
        let (reply, milliseconds) = self.timed(request.body).await;
        let run = run_of(&reply);
        loop {
            let event = events.recv().await.unwrap();
            if matches!(event.kind, event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::TurnCompleted { run_id, .. }) if run_id == run)
            {
                return milliseconds;
            }
        }
    }
}

fn report(what: &str, mut milliseconds: Vec<f64>) {
    milliseconds.sort_by(f64::total_cmp);
    println!(
        "MEASURE_ATTACHMENT {what} n={} p50_ms={:.1} max_ms={:.1}",
        milliseconds.len(),
        milliseconds[milliseconds.len().div_ceil(2) - 1],
        milliseconds.last().unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn measure_attachment_host_mutex_hold() {
    let (_dir, core) = open(0).await;
    let scratch = tempfile::tempdir().unwrap();
    core.runtime
        .set_thread_scratch(Arc::new(runtime::scratch::ThreadScratch::at(
            scratch.path().join("scratch"),
        )));
    let mut fixture = Fixture {
        backend: Arc::new(HostBackend::new(core.host.clone(), "measure".into())),
        attachments: core.runtime.attachment_root().unwrap(),
        requests: 0,
    };
    let mut events = core.runtime.event_bus().subscribe();

    let mut plain = Vec::new();
    for round in 0..ROUNDS {
        let thread = format!("plain-{round}");
        plain.push(fixture.send(&mut events, &thread, vec![]).await);
    }
    report("send_without_attachment", plain);

    for first_read in [false, true] {
        let condition = if first_read { "first_read" } else { "warm" };
        let (mut finishes, mut commits, mut large_commits) = (Vec::new(), Vec::new(), Vec::new());
        let mut resident = 0;
        for round in 0..ROUNDS {
            let thread = format!("{condition}-{round}");
            let id = fixture
                .append(&thread, "clip.mp4", VIDEO_ATTACHMENT_FILE_BYTES)
                .await;
            if first_read {
                resident = resident.max(evict(&fixture.staged(&thread, &id, "part")));
            }
            let (_, milliseconds) = fixture
                .conversation(ConversationCommand::FinishAttachment {
                    upload_id: id.clone(),
                })
                .await;
            finishes.push(milliseconds);
            if first_read {
                resident = resident.max(evict(&fixture.staged(&thread, &id, "ready")));
            }
            commits.push(fixture.send(&mut events, &thread, vec![id]).await);

            // The most one ordinary send can newly commit: 2 x 50 MiB and 8 x 8 MiB.
            let thread = format!("{condition}-164-{round}");
            let mut ids = Vec::new();
            for (filename, length) in std::iter::repeat_n(("v.mp4", VIDEO_ATTACHMENT_FILE_BYTES), 2)
                .chain(std::iter::repeat_n(("d.bin", ATTACHMENT_FILE_BYTES), 8))
            {
                let id = fixture.append(&thread, filename, length).await;
                fixture
                    .conversation(ConversationCommand::FinishAttachment {
                        upload_id: id.clone(),
                    })
                    .await;
                ids.push(id);
            }
            if first_read {
                for id in &ids {
                    resident = resident.max(evict(&fixture.staged(&thread, id, "ready")));
                }
            }
            large_commits.push(fixture.send(&mut events, &thread, ids).await);
        }
        report(&format!("finish_50mib {condition}"), finishes);
        report(&format!("send_commit_50mib {condition}"), commits);
        report(&format!("send_commit_164mib {condition}"), large_commits);
        if first_read {
            println!("MEASURE_ATTACHMENT resident_pages_after_evict_max={resident}");
        }
        // Published files are not needed again, and the disk should not keep growing.
        for thread in std::fs::read_dir(fixture.attachments.path()).unwrap() {
            let files = thread.unwrap().path().join("files");
            if files.is_dir() {
                std::fs::remove_dir_all(files).unwrap();
            }
        }
    }
}
