use super::*;
use tools::video::VideoKind;
use workbench_protocol::conversation::{ATTACHMENT_FILE_BYTES, AttachmentKind};

const LARGE: u64 = ATTACHMENT_FILE_BYTES + 1;

fn named(
    s: &mut AttachmentService,
    filename: &str,
    byte_length: u64,
) -> Result<AttachmentId, WorkbenchError> {
    s.begin(
        project(),
        thread(),
        uuid::Uuid::new_v4().to_string(),
        filename.into(),
        String::new(),
        byte_length,
    )
}

fn thread_path(s: &AttachmentService) -> PathBuf {
    s.root
        .path()
        .join(AttachmentRoot::thread_name(thread().as_str()))
}

fn spool(s: &AttachmentService, id: &AttachmentId) -> [PathBuf; 2] {
    let thread = thread_path(s);
    [
        thread.join("staging").join(format!("{id}.part")),
        thread.join("meta").join(format!("{id}.json")),
    ]
}

fn upload(s: &mut AttachmentService, filename: &str, bytes: &[u8]) -> AttachmentRef {
    s.upload_bytes(
        project(),
        thread(),
        uuid::Uuid::new_v4().to_string(),
        filename.into(),
        String::new(),
        bytes,
    )
    .unwrap()
}

#[test]
fn a_video_may_declare_50_mib_and_other_files_8_mib() {
    let (_temp, mut s) = service();
    named(&mut s, "clip.mp4", VIDEO_ATTACHMENT_FILE_BYTES).unwrap();
    let refused = named(&mut s, "clip.mp4", VIDEO_ATTACHMENT_FILE_BYTES + 1).unwrap_err();
    assert_eq!(refused.code, ErrorCode::LimitExceeded);
    assert_eq!(refused.message, "video attachment exceeds 50 MiB");
    let refused = named(&mut s, "doc.pdf", LARGE).unwrap_err();
    assert_eq!(refused.code, ErrorCode::LimitExceeded);
    assert_eq!(refused.message, AttachmentKind::File.oversize_reason());
}

#[test]
fn two_large_videos_are_counted_apart_from_the_thread_byte_limit() {
    let (_temp, mut s) = service();
    named(&mut s, "a.mp4", LARGE).unwrap();
    named(&mut s, "b.mp4", VIDEO_ATTACHMENT_FILE_BYTES).unwrap();
    let refused = named(&mut s, "c.mp4", LARGE).unwrap_err();
    assert_eq!(refused.code, ErrorCode::LimitExceeded);
    assert!(
        refused.message.starts_with("at most 2 videos over 8 MiB"),
        "{}",
        refused.message
    );
    // The two large videos leave the whole 64 MiB to everything up to 8 MiB.
    named(&mut s, "small.mp4", ATTACHMENT_FILE_BYTES).unwrap();
    for _ in 1..THREAD_PENDING_BYTES / ATTACHMENT_FILE_BYTES {
        named(&mut s, "doc.pdf", ATTACHMENT_FILE_BYTES).unwrap();
    }
    assert_eq!(
        named(&mut s, "doc.pdf", 1).unwrap_err().message,
        "pending attachment capacity reached; discard unused attachments"
    );
    named(&mut s, "doc.pdf", 0).unwrap();
}

#[test]
fn a_large_video_upload_commits_under_a_path_the_video_reader_opens() {
    let (_temp, mut s) = service();
    let bytes = (0..LARGE).map(|n| n as u8).collect::<Vec<_>>();
    assert_eq!(bytes.chunks(CHUNK_BYTES).count(), 33);
    let reference = upload(&mut s, "clip.MP4", &bytes);
    let root = s.root.clone();
    let _lock = root.lock_thread(thread().as_str()).unwrap();
    let committed = s
        .commit_locked(&project(), &thread(), &[reference.id])
        .unwrap();
    let path = &committed[0].1;
    assert_eq!(path.extension().unwrap(), "mp4");
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    assert!(VideoKind::from_path(path).is_some());
}

#[test]
fn commit_refuses_metadata_above_the_limit_of_its_kind() {
    let (_temp, mut s) = service();
    let mut reference = upload(&mut s, "doc.pdf", b"pdf");
    // Consistent bytes, length and digest: only the kind's limit is broken.
    let bytes = vec![0; 9 * 1024 * 1024];
    reference.byte_length = bytes.len() as u64;
    reference.sha256 = format!("{:x}", Sha256::digest(&bytes));
    let thread_directory = thread_path(&s);
    std::fs::write(
        thread_directory
            .join("staging")
            .join(format!("{}.ready", reference.id)),
        &bytes,
    )
    .unwrap();
    let meta = thread_directory
        .join("meta")
        .join(format!("{}.json", reference.id));
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
    value["reference"] = serde_json::to_value(&reference).unwrap();
    std::fs::write(&meta, serde_json::to_vec(&value).unwrap()).unwrap();
    let root = s.root.clone();
    let _lock = root.lock_thread(thread().as_str()).unwrap();
    assert_eq!(
        s.commit_locked(&project(), &thread(), &[reference.id])
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
}

#[test]
fn the_video_kind_of_a_name_matches_what_the_video_reader_opens_once_stored() {
    for name in [
        "a.mp4",
        "A.MOV",
        "x.tar.webm",
        "v.m4v",
        ".mp4",
        "clip.mkv",
        "a.mp4.txt",
        "mp4",
        "a.",
        "a.avi",
        "a.pdf",
    ] {
        let stored = PathBuf::from(format!("id.{}", extension(name)));
        assert_eq!(
            AttachmentKind::of(name) == AttachmentKind::Video,
            VideoKind::from_path(&stored).is_some(),
            "{name}"
        );
    }
}

#[test]
fn discarding_a_partly_sent_video_frees_its_large_slot() {
    let (_temp, mut s) = service();
    let sent = named(&mut s, "a.mp4", LARGE).unwrap();
    named(&mut s, "b.mp4", LARGE).unwrap();
    s.append(&sent, 0, b"partly").unwrap();
    assert!(named(&mut s, "c.mp4", LARGE).is_err());
    s.discard(&sent).unwrap();
    assert!(spool(&s, &sent).iter().all(|path| !path.exists()));
    named(&mut s, "c.mp4", LARGE).unwrap();
}

#[test]
fn a_record_written_before_video_limits_is_counted_and_sent() {
    let (_temp, mut s) = service();
    let bytes = vec![7; 1024 * 1024];
    let directory = s.root.thread(thread().as_str()).unwrap();
    let write = |parent: &str, name: &str, contents: &[u8]| {
        directory
            .directory(parent)
            .unwrap()
            .file(name, OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY)
            .unwrap()
            .write_all(contents)
            .unwrap();
    };
    write("staging", "old-1.ready", &bytes);
    write(
        "meta",
        "old-1.json",
        format!(
            r#"{{"project":"project","thread":"thread","client_upload_id":"old","creator_pid":{},"reference":{{"id":"old-1","filename":"old.mp4","media_type":"video/mp4","byte_length":1048576,"sha256":"{:x}"}},"disk_name":"old-1.mp4"}}"#,
            std::process::id(),
            Sha256::digest(&bytes)
        )
        .as_bytes(),
    );
    // Counted in the 64 MiB byte limit: 63 MiB more fit beside it, not one byte more.
    for _ in 0..7 {
        named(&mut s, "doc.pdf", ATTACHMENT_FILE_BYTES).unwrap();
    }
    named(&mut s, "doc.pdf", 7 * 1024 * 1024).unwrap();
    assert!(named(&mut s, "doc.pdf", 1).is_err());

    let id = AttachmentId::new("old-1").unwrap();
    let ids = std::slice::from_ref(&id);
    let reference = s.references(&project(), &thread(), ids).unwrap().remove(0);
    assert_eq!(reference.filename, "old.mp4");
    let root = s.root.clone();
    let _lock = root.lock_thread(thread().as_str()).unwrap();
    let committed = s.commit_locked(&project(), &thread(), ids).unwrap();
    assert_eq!(std::fs::read(&committed[0].1).unwrap(), bytes);
}

#[tokio::test(start_paused = true)]
async fn an_unfinished_upload_left_idle_is_discarded_before_a_later_begin() {
    let (_temp, mut s) = service();
    let idle = named(&mut s, "a.mp4", LARGE).unwrap();
    let busy = named(&mut s, "b.mp4", LARGE).unwrap();
    let waiting = upload(&mut s, "notes.txt", b"waiting to be sent").id;
    let ready = thread_path(&s)
        .join("staging")
        .join(format!("{waiting}.ready"));

    tokio::time::advance(UNFINISHED_UPLOAD_IDLE - Duration::from_secs(1)).await;
    s.reclaim_idle(Instant::now());
    assert!(spool(&s, &idle).iter().all(|path| path.exists()));
    // An append is activity: only the other upload reaches the idle limit.
    s.append(&busy, 0, b"more").unwrap();
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(
        named(&mut s, "c.mp4", LARGE).is_ok(),
        "Begin gives the idle reservation back"
    );
    assert!(spool(&s, &idle).iter().all(|path| !path.exists()));
    assert!(!s.uploads.contains_key(idle.as_str()));
    assert!(spool(&s, &busy).iter().all(|path| path.exists()));

    tokio::time::advance(UNFINISHED_UPLOAD_IDLE).await;
    s.reclaim_idle(Instant::now());
    assert!(s.uploads.keys().eq([waiting.as_str()]));
    assert!(ready.exists(), "a finished upload waits for its message");
}

#[test]
fn discard_after_another_service_committed_keeps_the_sent_attachment() {
    let (_temp, mut a) = service();
    let reference = upload(&mut a, "clip.mp4", b"video");
    let root = a.root.clone();
    let commit = |s: &mut AttachmentService| {
        let _lock = root.lock_thread(thread().as_str()).unwrap();
        s.commit_locked(&project(), &thread(), std::slice::from_ref(&reference.id))
            .unwrap()
    };
    let mut b = AttachmentService::new(root.clone());
    let sent = commit(&mut b);
    a.discard(&reference.id).unwrap();
    assert!(a.uploads.is_empty());
    assert!(spool(&a, &reference.id)[1].exists(), "metadata is kept");
    let mut c = AttachmentService::new(root.clone());
    let ids = std::slice::from_ref(&reference.id);
    assert_eq!(c.references(&project(), &thread(), ids).unwrap().len(), 1);
    assert_eq!(commit(&mut c), sent);
}
