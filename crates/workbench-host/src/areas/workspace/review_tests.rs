//! How a new thread gets its sandbox review setting, which only the host can observe: the one
//! copy at creation, the retry of a reservation whose start failed, and a lane whose record the
//! sidebar cannot take.
use super::review::{CreateError, copy_of, explicit, inherited, value_from_wire};
use super::*;
use workbench_protocol::namespaces::settings::{SandboxEscalationFeature, SandboxEscalationMode};
use workspace_state::{ReviewValue, ThreadReview};

fn feature(mode: SandboxEscalationMode, ask: bool) -> SandboxEscalationFeature {
    SandboxEscalationFeature {
        mode,
        escalate_to_user_on_deny: ask,
    }
}

fn yolo() -> ReviewValue {
    value_from_wire(feature(SandboxEscalationMode::Yolo, false))
}

fn off() -> ReviewValue {
    value_from_wire(feature(SandboxEscalationMode::Off, true))
}

struct World {
    _dir: tempfile::TempDir,
    store: SidebarStore,
    area: WorkspaceArea,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo").canonicalize_or_create();
    let store = SidebarStore::new(dir.path().join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(workspace_state::ProjectId::new("p"), "repo", &root)
        .unwrap();
    document.sidebar.refresh_derived();
    {
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    let area = WorkspaceArea::with_store(
        SidebarStore::new(dir.path().join("sidebar.json")),
        None,
        vec![],
        None,
        |_| false,
    );
    World {
        _dir: dir,
        store,
        area,
    }
}

trait CanonicalizeOrCreate {
    fn canonicalize_or_create(self) -> PathBuf;
}

impl CanonicalizeOrCreate for PathBuf {
    fn canonicalize_or_create(self) -> PathBuf {
        std::fs::create_dir_all(&self).unwrap();
        self.canonicalize().unwrap()
    }
}

impl World {
    fn service(&self) -> &Service {
        self.area.inner.as_ref().unwrap()
    }

    fn document(&self) -> SidebarDocument {
        self.store.read_unlocked().unwrap()
    }

    fn set_default(&self, value: Option<ReviewValue>) {
        let lock = self.store.lock().unwrap();
        let mut document = self.store.read(&lock).unwrap();
        document.sidebar.projects[0].next_thread_sandbox_review = value;
        self.store.write(&lock, &document).unwrap();
    }

    fn default(&self) -> Option<ReviewValue> {
        self.document().sidebar.projects[0].next_thread_sandbox_review
    }

    fn review_of(&self, thread: &str) -> Option<ThreadReview> {
        self.document()
            .sidebar
            .threads
            .iter()
            .find(|t| t.id == ThreadId::new(thread))
            .unwrap_or_else(|| panic!("{thread} is not listed"))
            .sandbox_review
    }

    fn create(
        &self,
        thread: &str,
        review: ReviewCreation,
        begun: bool,
        fork: Option<&str>,
    ) -> Result<(), CreateError> {
        let project = WireProject::new("p").unwrap();
        let wire = WireThread::new(thread).unwrap();
        self.service().register_thread(
            &NewThread {
                project: &project,
                thread: &wire,
                title_hint: thread,
                title_by_model: false,
                project_root: None,
                orchestrator: false,
                fork: fork.map(|_| ("run-1".to_owned(), 2)),
                review,
                begun,
            },
            None,
        )
    }
}

// Given: a project default Yolo / When: an ordinary thread is created without a statement
// Then: it holds an inherited copy and the default stays for the next one
#[test]
fn an_ordinary_thread_copies_the_project_default_as_inherited() {
    let w = world();
    w.set_default(Some(yolo()));
    w.create("a", ReviewCreation::ProjectDefault, false, None)
        .unwrap();
    w.create("b", ReviewCreation::ProjectDefault, false, None)
        .unwrap();
    assert_eq!(w.review_of("a"), Some(inherited(yolo())));
    assert_eq!(w.review_of("b"), Some(inherited(yolo())));
    assert_eq!(w.default(), Some(yolo()));
}

// Given: no default / When: a thread is created / Then: it follows the global setting
#[test]
fn without_a_default_a_new_thread_follows_the_global_setting() {
    let w = world();
    w.create("a", ReviewCreation::ProjectDefault, false, None)
        .unwrap();
    assert_eq!(w.review_of("a"), None);
}

// Given: a default / When: the first send chooses, or resets / Then: the thread and the default
// are replaced together in one saved document
#[test]
fn a_choice_with_the_first_send_pins_the_thread_and_replaces_the_default() {
    let w = world();
    w.set_default(Some(yolo()));
    w.create("a", ReviewCreation::Set(off()), false, None)
        .unwrap();
    assert_eq!(w.review_of("a"), Some(explicit(off())));
    assert_eq!(w.default(), Some(off()));
    w.create("b", ReviewCreation::Reset, false, None).unwrap();
    assert_eq!(w.review_of("b"), None);
    assert_eq!(w.default(), None);
    assert_eq!(w.review_of("a"), Some(explicit(off())));
}

// Given: the shown default is not the one saved / Then: nothing is created
#[test]
fn a_default_that_changed_since_it_was_shown_creates_nothing() {
    let w = world();
    w.set_default(Some(yolo()));
    let before = std::fs::read(w.store.path()).unwrap();
    let error = w
        .create("a", ReviewCreation::Expect(Some(off())), false, None)
        .unwrap_err();
    assert!(matches!(error, CreateError::DefaultChanged));
    assert_eq!(std::fs::read(w.store.path()).unwrap(), before);
    w.create("a", ReviewCreation::Expect(Some(yolo())), false, None)
        .unwrap();
    assert_eq!(w.review_of("a"), Some(inherited(yolo())));
}

// Given: a reserved thread whose start failed, and a default another thread changed since
// When: the same request is sent again / Then: the reservation is kept as it is and nothing is
// copied again; a request that would have made another setting, or one for a thread that
// began, is a conflict
#[test]
fn a_retry_of_a_failed_first_send_keeps_the_reservation() {
    let w = world();
    w.set_default(Some(yolo()));
    let shown = ReviewCreation::Expect(Some(yolo()));
    w.create("a", shown, false, None).unwrap();
    w.set_default(Some(off()));
    w.create("a", shown, false, None).unwrap();
    assert_eq!(w.review_of("a"), Some(inherited(yolo())));
    assert_eq!(w.default(), Some(off()));
    assert!(matches!(
        w.create("a", ReviewCreation::Expect(Some(off())), false, None),
        Err(CreateError::Conflict)
    ));
    assert!(matches!(
        w.create("a", ReviewCreation::Set(yolo()), false, None),
        Err(CreateError::Conflict)
    ));
    assert!(matches!(
        w.create("a", shown, true, None),
        Err(CreateError::Conflict)
    ));
    assert_eq!(w.review_of("a"), Some(inherited(yolo())));
    assert_eq!(w.default(), Some(off()));
}

// Given: a reserved thread that was set by the first send / When: the same choice comes again
// Then: it is the same reservation, and the default another thread set meanwhile stays
#[test]
fn a_retry_of_a_chosen_first_send_does_not_overwrite_a_later_default() {
    let w = world();
    w.create("a", ReviewCreation::Set(yolo()), false, None)
        .unwrap();
    w.set_default(Some(off()));
    w.create("a", ReviewCreation::Set(yolo()), false, None)
        .unwrap();
    assert_eq!(w.review_of("a"), Some(explicit(yolo())));
    assert_eq!(w.default(), Some(off()));
    assert!(matches!(
        w.create("a", ReviewCreation::Reset, false, None),
        Err(CreateError::Conflict)
    ));
}

// A fork or a lane copies its source thread's own setting as inherited, whatever the source's
// origin was, and a source without one gives nothing.
#[test]
fn a_thread_made_from_another_copies_only_that_threads_own_setting() {
    let w = world();
    w.create("pinned", ReviewCreation::Set(yolo()), false, None)
        .unwrap();
    w.create("plain", ReviewCreation::Reset, false, None)
        .unwrap();
    let document = w.document();
    let find = |id: &str| {
        document
            .sidebar
            .threads
            .iter()
            .find(|t| t.id == ThreadId::new(id))
            .unwrap()
    };
    assert_eq!(copy_of(find("pinned")), Some(inherited(yolo())));
    assert_eq!(copy_of(find("plain")), None);
}

// Given: a project default and a fork whose source cannot be resolved
// Then: the default is not used for it: the fork follows the global setting
#[test]
fn a_fork_never_takes_the_project_default() {
    let w = world();
    w.set_default(Some(yolo()));
    w.create(
        "child",
        ReviewCreation::ProjectDefault,
        false,
        Some("parent"),
    )
    .unwrap();
    assert_eq!(w.review_of("child"), None);
    assert_eq!(w.default(), Some(yolo()));
}

// Given: a lane the sidebar cannot list
// When: its creator has its own setting / Then: the lane is not started (the copy cannot be
// saved); when the creator has none it starts following the global setting
#[test]
fn a_lane_that_cannot_be_listed_starts_only_if_its_creator_has_no_setting() {
    let w = world();
    w.create("origin", ReviewCreation::ProjectDefault, false, None)
        .unwrap();
    w.service().settle_lane("lane", "origin").unwrap();
    {
        let lock = w.store.lock().unwrap();
        let mut document = w.store.read(&lock).unwrap();
        document.sidebar.threads[0].sandbox_review = Some(explicit(off()));
        w.store.write(&lock, &document).unwrap();
    }
    let before = std::fs::read(w.store.path()).unwrap();
    let reason = w.service().settle_lane("lane", "origin").unwrap_err();
    assert!(reason.contains("cannot be copied"), "{reason}");
    assert_eq!(std::fs::read(w.store.path()).unwrap(), before);
}

// Given: the sidebar lock is held elsewhere for good / When: a lane settles
// Then: it gives up with an error after the bounded attempts and never proceeds without the value
#[test]
fn a_lane_settlement_gives_up_when_the_sidebar_stays_busy() {
    let w = world();
    let _held = w.store.lock().unwrap();
    let reason = w.service().settle_lane("lane", "origin").unwrap_err();
    assert!(reason.contains("busy"), "{reason}");
}

// Given: the sidebar lock is released while the lane waits / Then: the settlement succeeds
#[test]
fn a_lane_settlement_takes_the_lock_once_it_is_released() {
    let w = world();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let path = w.store.path().to_owned();
    let holder = std::thread::spawn(move || {
        let store = SidebarStore::new(path);
        let _lock = store.lock().unwrap();
        held_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    held_rx.recv().unwrap();
    // Released from the side once the settlement has started; either order succeeds.
    let releaser = std::thread::spawn(move || {
        release_tx.send(()).unwrap();
    });
    w.service().settle_lane("lane", "origin").unwrap();
    releaser.join().unwrap();
    holder.join().unwrap();
}

impl World {
    /// The first send of a new thread, as the wire sees it.
    fn register_on_wire(&self, thread: &str) -> Result<(), WorkbenchError> {
        let project = WireProject::new("p").unwrap();
        let wire = WireThread::new(thread).unwrap();
        self.area.register_thread(&NewThread {
            project: &project,
            thread: &wire,
            title_hint: thread,
            title_by_model: false,
            project_root: None,
            orchestrator: false,
            fork: None,
            review: ReviewCreation::ProjectDefault,
            begun: false,
        })
    }
}

// Given: another holder takes the sidebar lock for an instant / When: a new thread is first sent
// Then: the send waits for it and succeeds instead of reporting a storage failure
#[test]
fn registering_a_thread_waits_for_a_briefly_held_sidebar_lock() {
    let w = world();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let path = w.store.path().to_owned();
    let holder = std::thread::spawn(move || {
        let store = SidebarStore::new(path);
        let _lock = store.lock().unwrap();
        held_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    held_rx.recv().unwrap();
    // Released from the side once the send has started; either order succeeds.
    let releaser = std::thread::spawn(move || {
        release_tx.send(()).unwrap();
    });
    w.register_on_wire("first").unwrap();
    releaser.join().unwrap();
    holder.join().unwrap();
    assert!(
        w.document()
            .sidebar
            .threads
            .iter()
            .any(|t| t.id == ThreadId::new("first"))
    );
}

// Given: the sidebar lock stays held past the bounded wait / Then: the send is Busy with
// same-request advice, never StorageUnavailable
#[test]
fn registering_a_thread_is_busy_when_the_sidebar_lock_stays_held() {
    let w = world();
    let _held = w.store.lock().unwrap();
    let error = w.register_on_wire("first").unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy, "{error:?}");
    assert_eq!(error.retry, RetryAdvice::SameRequest);
}

// Given: a sidebar file that cannot be read / Then: the send still reports StorageUnavailable
#[test]
fn registering_a_thread_reports_an_unreadable_sidebar_as_a_storage_failure() {
    let w = world();
    std::fs::write(w.store.path(), b"not a sidebar").unwrap();
    let error = w.register_on_wire("first").unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageUnavailable, "{error:?}");
}
