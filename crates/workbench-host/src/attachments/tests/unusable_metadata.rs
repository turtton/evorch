//! Spools whose metadata is missing or unreadable: counted while their owner holds
//! them, reclaimed once nothing does.
use super::*;
use std::path::Path;
use workbench_protocol::conversation::ATTACHMENT_FILE_BYTES;

const LARGE: u64 = VIDEO_ATTACHMENT_FILE_BYTES;

fn begin_in(
    s: &mut AttachmentService,
    thread: &str,
    filename: &str,
    byte_length: u64,
) -> Result<AttachmentId, WorkbenchError> {
    s.begin(
        project(),
        ThreadId::new(thread).unwrap(),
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

fn meta_path(s: &AttachmentService, name: &str) -> PathBuf {
    thread_path(s).join("meta").join(name)
}

fn staging_path(s: &AttachmentService, name: &str) -> PathBuf {
    thread_path(s).join("staging").join(name)
}

fn append_all(s: &mut AttachmentService, id: &AttachmentId, byte_length: u64) {
    let chunk = vec![0; CHUNK_BYTES];
    for offset in (0..byte_length).step_by(CHUNK_BYTES) {
        let length = (byte_length - offset).min(CHUNK_BYTES as u64) as usize;
        s.append(id, offset, &chunk[..length]).unwrap();
    }
}

fn directory(s: &AttachmentService, name: &str) -> PrivateDirectory {
    s.root
        .thread(thread().as_str())
        .unwrap()
        .directory(name)
        .unwrap()
}

fn create(directory: &PrivateDirectory, name: &str, contents: &[u8]) {
    directory
        .file(name, OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY)
        .unwrap()
        .write_all(contents)
        .unwrap();
}

/// `a` holds a large video of `thread()` whose metadata `damage` has broken.
fn assert_counted_as_the_largest(damage: impl FnOnce(&Path)) {
    let (_temp, mut a) = service();
    let id = begin_in(&mut a, "thread", "a.mp4", LARGE).unwrap();
    let meta = meta_path(&a, &format!("{id}.json"));
    damage(&meta);
    let mut b = AttachmentService::new(a.root.clone());

    // One more large video in the thread, and 56 MiB of other files beside its 8.
    begin_in(&mut b, "thread", "b.mp4", LARGE).unwrap();
    let refused = begin_in(&mut b, "thread", "c.mp4", LARGE).unwrap_err();
    assert!(refused.message.starts_with("at most 2 videos over 8 MiB"));
    for _ in 0..7 {
        begin_in(&mut b, "thread", "doc.pdf", ATTACHMENT_FILE_BYTES).unwrap();
    }
    assert!(begin_in(&mut b, "thread", "doc.pdf", 1).is_err());
    // The store holds 50 + 50 + 56 MiB, so exactly 100 MiB remain.
    let others = [
        begin_in(&mut b, "other", "d.mp4", LARGE).unwrap(),
        begin_in(&mut b, "other", "e.mp4", LARGE).unwrap(),
    ];
    let refused = begin_in(&mut b, "third", "f.bin", 1).unwrap_err();
    assert!(
        refused.message.contains("all conversations"),
        "{}",
        refused.message
    );

    // The owner writes its declaration back and every limit still holds.
    append_all(&mut a, &id, LARGE);
    a.finish(&id).unwrap();
    assert!(meta.is_file());
    for other in others {
        b.discard(&other).unwrap();
    }
    assert!(begin_in(&mut b, "thread", "c.mp4", LARGE).is_err());
    begin_in(&mut b, "thread", "doc.pdf", ATTACHMENT_FILE_BYTES).unwrap();
    assert!(begin_in(&mut b, "thread", "doc.pdf", 1).is_err());
}

#[test]
fn a_live_upload_without_metadata_is_counted_as_the_largest() {
    assert_counted_as_the_largest(|meta| std::fs::remove_file(meta).unwrap());
}

#[test]
fn a_live_upload_with_unparsable_metadata_is_counted_as_the_largest() {
    assert_counted_as_the_largest(|meta| std::fs::write(meta, b"{").unwrap());
}

#[test]
fn an_unheld_spool_without_usable_metadata_is_reclaimed() {
    let (_temp, s) = service();
    let staging = directory(&s, "staging");
    let meta = directory(&s, "meta");
    create(&staging, "missing.part", b"bytes");
    create(&meta, "missing.tmp", b"{");
    create(&staging, "broken.ready", b"bytes");
    create(&meta, "broken.json", b"{");
    s.recover_dead_uploads().unwrap();
    assert!(staging.names().unwrap().is_empty());
    assert!(meta.names().unwrap().is_empty());
}

#[test]
fn a_failed_metadata_write_leaves_no_temporary() {
    let (_temp, mut s) = service();
    let staging = directory(&s, "staging");
    let meta = directory(&s, "meta");
    // A directory in the metadata's place fails the final rename.
    let value = Metadata {
        project: project(),
        thread: thread(),
        client_upload_id: "draft".into(),
        creator_pid: std::process::id(),
        disk_name: "blocked.bin".into(),
        reference: AttachmentRef {
            id: AttachmentId::new("blocked").unwrap(),
            filename: "a.bin".into(),
            media_type: "application/octet-stream".into(),
            byte_length: 1,
            sha256: String::new(),
        },
    };
    meta.directory("blocked.json").unwrap();
    assert!(create_spool(&staging, &meta, &value).is_err());
    assert!(staging.names().unwrap().is_empty());
    assert_eq!(meta.names().unwrap(), ["blocked.json"]);

    let id = begin_in(&mut s, "thread", "a.bin", 1).unwrap();
    s.append(&id, 0, b"a").unwrap();
    let path = meta_path(&s, &format!("{id}.json"));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(s.finish(&id).is_err());
    assert!(!meta_path(&s, &format!("{id}.tmp")).exists());
    std::fs::remove_dir(&path).unwrap();
    assert_eq!(s.finish(&id).unwrap().byte_length, 1);
}

#[test]
fn discarding_an_unpublished_upload_removes_a_stale_temporary() {
    let (_temp, mut s) = service();
    let id = begin_in(&mut s, "thread", "a.bin", 1).unwrap();
    let temporary = format!("{id}.tmp");
    create(&directory(&s, "meta"), &temporary, b"{");
    s.discard(&id).unwrap();
    assert!(directory(&s, "meta").names().unwrap().is_empty());
    assert!(directory(&s, "staging").names().unwrap().is_empty());
}

#[test]
fn an_owner_that_publishes_after_the_entry_was_judged_keeps_its_files() {
    let (_temp, mut owner) = service();
    let id = begin_in(&mut owner, "thread", "a.mp4", 5).unwrap();
    owner.append(&id, 0, b"video").unwrap();
    std::fs::write(meta_path(&owner, &format!("{id}.json")), b"{").unwrap();
    let staging = directory(&owner, "staging");
    let meta = directory(&owner, "meta");
    let root = owner.root.clone();
    let mut published = None;
    reclaim_unknown(&staging, &meta, &format!("{id}.part"), id.as_str(), || {
        owner.finish(&id).unwrap();
        let _lock = root.lock_thread(thread().as_str()).unwrap();
        published = Some(
            owner
                .commit_locked(&project(), &thread(), std::slice::from_ref(&id))
                .unwrap()
                .remove(0),
        );
    })
    .unwrap();
    assert!(owner.uploads.is_empty(), "the owner let go of its lock");
    let (reference, path) = published.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"video");
    assert_eq!(
        owner
            .references(&project(), &thread(), std::slice::from_ref(&id))
            .unwrap(),
        [reference]
    );
}

#[test]
fn a_spool_its_owner_still_holds_is_not_removed() {
    let (_temp, mut owner) = service();
    let id = begin_in(&mut owner, "thread", "a.mp4", 5).unwrap();
    owner.append(&id, 0, b"video").unwrap();
    std::fs::write(meta_path(&owner, &format!("{id}.json")), b"{").unwrap();
    let staging = directory(&owner, "staging");
    let meta = directory(&owner, "meta");
    reclaim_unknown(&staging, &meta, &format!("{id}.part"), id.as_str(), || {
        owner.finish(&id).unwrap();
    })
    .unwrap();
    assert!(staging_path(&owner, &format!("{id}.ready")).is_file());
    assert!(meta_path(&owner, &format!("{id}.json")).is_file());
}
