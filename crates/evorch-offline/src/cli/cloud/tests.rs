//! The token command against a fake host. The store and the existence check are the file
//! halves of the real ones, so no test reaches the developer's OS keyring.

use std::cell::Cell;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};

use sandbox::{FileCredentialStore, Secret};

use super::*;

const TOKEN: &str = "sentinel-token-7c1d";

type Hook = Arc<dyn Fn() + Send + Sync>;

/// Real guard and identity; a file store, or a shared in-memory one standing in for the
/// keyring every config directory shares.
#[derive(Default)]
struct Host {
    keyring: Option<Arc<Memory>>,
    input: String,
    terminal: bool,
    identities: AtomicUsize,
    opens: AtomicUsize,
    /// Writes (`set` or `delete`) that reached a store.
    writes: Arc<AtomicUsize>,
    read: Cell<bool>,
    after_guard: Option<Hook>,
    after_exists: Option<Hook>,
    before_set: Option<Hook>,
}

impl TokenCliHost for Host {
    type Guard = MaintenanceGuard;

    fn default_config_dir(&self) -> Option<PathBuf> {
        None
    }

    fn guard(&self, config_dir: &Path) -> Result<MaintenanceGuard, InstanceError> {
        let guard = MaintenanceGuard::acquire(config_dir)?;
        if let Some(hook) = &self.after_guard {
            hook();
        }
        Ok(guard)
    }

    fn guarded_dir<'a>(&self, guard: &'a MaintenanceGuard) -> &'a Path {
        SystemHost.guarded_dir(guard)
    }

    fn open_store(&self, store_dir: &Path) -> Result<Arc<dyn CredentialStore>, CredentialError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        let inner: Arc<dyn CredentialStore> = match &self.keyring {
            Some(keyring) => keyring.clone(),
            None => Arc::new(FileCredentialStore::open(store_dir)?),
        };
        Ok(Arc::new(Spy {
            inner,
            writes: self.writes.clone(),
            before_set: self.before_set.clone(),
        }))
    }

    fn secret_exists(&self, store_dir: &Path, key: &str) -> Result<bool, CredentialError> {
        let exists = match &self.keyring {
            Some(keyring) => keyring.get(key)?.is_some(),
            None => sandbox::credential::file_secret_exists(store_dir, key)?,
        };
        if let Some(hook) = &self.after_exists {
            hook();
        }
        Ok(exists)
    }

    fn identity(&self, config_dir: &Path) -> io::Result<String> {
        self.identities.fetch_add(1, Ordering::SeqCst);
        SystemHost.identity(config_dir)
    }

    fn stdin_is_terminal(&self) -> bool {
        self.terminal
    }

    fn stdin(&self) -> Box<dyn Read> {
        self.read.set(true);
        Box::new(io::Cursor::new(self.input.clone().into_bytes()))
    }
}

#[derive(Default)]
struct Memory(Mutex<HashMap<String, Secret>>);

impl CredentialStore for Memory {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.0.lock().unwrap().insert(key.to_owned(), value.clone());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

struct Spy {
    inner: Arc<dyn CredentialStore>,
    writes: Arc<AtomicUsize>,
    before_set: Option<Hook>,
}

impl CredentialStore for Spy {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        self.inner.get(key)
    }
    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        if let Some(hook) = &self.before_set {
            hook();
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.set(key, value)
    }
    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(key)
    }
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

fn command(action: &str, config_dir: &Path) -> Vec<String> {
    let config_dir = config_dir.to_str().unwrap();
    argv(&["cloud", "token", action, "--config-dir", config_dir])
}

fn setting() -> Host {
    Host {
        input: format!("{TOKEN}\n"),
        ..Host::default()
    }
}

/// A directory nobody else can write to, as the guard demands.
fn config_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn stored(config_dir: &Path) -> String {
    std::fs::read_to_string(config_dir.join("credentials/credentials.json")).unwrap()
}

#[test]
fn a_token_is_set_reported_and_deleted_in_the_cores_store() {
    let dir = config_dir();
    let status = || run(&command("status", dir.path()), &Host::default()).unwrap();
    assert_eq!(status(), "not-set");
    assert_eq!(
        run(&command("set", dir.path()), &setting()).unwrap(),
        "stored"
    );
    assert!(stored(dir.path()).contains(TOKEN));
    assert!(stored(dir.path()).contains("evorch-cloud-fly-"));
    assert_eq!(status(), "set");
    for _ in 0..2 {
        let deleted = run(&command("delete", dir.path()), &Host::default()).unwrap();
        assert_eq!(deleted, "deleted");
    }
    assert!(!stored(dir.path()).contains(TOKEN));
    assert_eq!(status(), "not-set");
}

/// The link is given, the guard takes the directory behind it, and then the link moves.
#[test]
fn a_link_moved_after_the_guard_does_not_redirect_set_or_delete() {
    let (first, second, parent) = (config_dir(), config_dir(), config_dir());
    let link = parent.path().join("link");
    let point = |link: &Path, target: &Path| {
        let _ = std::fs::remove_file(link);
        std::os::unix::fs::symlink(target, link).unwrap();
    };
    let moving = |input: &str| {
        let (link, target) = (link.clone(), second.path().to_owned());
        Host {
            input: input.to_owned(),
            after_guard: Some(Arc::new(move || point(&link, &target))),
            ..Host::default()
        }
    };
    let status = |dir: &Path| run(&command("status", dir), &Host::default()).unwrap();

    point(&link, first.path());
    run(&command("set", &link), &moving(TOKEN)).unwrap();
    assert_eq!(status(first.path()), "set");
    assert_eq!(status(second.path()), "not-set");
    assert!(!second.path().join("credentials").exists());

    run(&command("set", second.path()), &setting()).unwrap();
    point(&link, first.path());
    run(&command("delete", &link), &moving("")).unwrap();
    assert_eq!(status(first.path()), "not-set");
    assert_eq!(status(second.path()), "set");
}

#[test]
fn each_config_directory_has_its_own_token_in_a_shared_keyring() {
    let (first, second) = (config_dir(), config_dir());
    let keyring = Arc::new(Memory::default());
    let host = |input: &str| Host {
        keyring: Some(keyring.clone()),
        input: input.to_owned(),
        ..Host::default()
    };
    let status = |dir: &Path| run(&command("status", dir), &host("")).unwrap();

    run(&command("set", first.path()), &host("first-token")).unwrap();
    assert_eq!(status(first.path()), "set");
    assert_eq!(status(second.path()), "not-set");
    run(&command("set", second.path()), &host("second-token")).unwrap();
    run(&command("delete", first.path()), &host("")).unwrap();
    assert_eq!(status(first.path()), "not-set");
    assert_eq!(status(second.path()), "set");
}

#[test]
fn status_creates_nothing() {
    let parent = config_dir();
    let missing = parent.path().join("missing");
    let host = Host::default();
    assert_eq!(run(&command("status", &missing), &host).unwrap(), "not-set");
    assert!(!missing.exists());
    assert_eq!(host.identities.load(Ordering::SeqCst), 0);

    let dir = config_dir();
    assert_eq!(
        run(&command("status", dir.path()), &host).unwrap(),
        "not-set"
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    assert_eq!(host.opens.load(Ordering::SeqCst), 0);
}

/// `status` has seen that there is no file, and the first `set` saves before it returns.
#[test]
fn status_looking_before_the_first_save_does_not_disturb_it() {
    let dir = config_dir();
    let path = dir.path().to_owned();
    let (checked, on_checked) = mpsc::channel::<()>();
    let (saved, on_saved) = mpsc::channel::<()>();
    let on_saved = Mutex::new(on_saved);
    let status = std::thread::spawn(move || {
        let host = Host {
            after_exists: Some(Arc::new(move || {
                checked.send(()).unwrap();
                on_saved.lock().unwrap().recv().unwrap();
            })),
            ..Host::default()
        };
        let result = run(&command("status", &path), &host).unwrap();
        (
            result,
            host.opens.load(Ordering::SeqCst),
            host.writes.load(Ordering::SeqCst),
        )
    });
    on_checked.recv().unwrap();
    run(&command("set", dir.path()), &setting()).unwrap();
    saved.send(()).unwrap();
    assert_eq!(status.join().unwrap(), ("not-set", 0, 0));
    assert!(stored(dir.path()).contains(TOKEN));
}

/// `status` looks while the first `set` has created the store and not yet written.
#[test]
fn status_looking_during_the_first_save_does_not_disturb_it() {
    let dir = config_dir();
    let path = dir.path().to_owned();
    let (saving, on_saving) = mpsc::channel::<()>();
    let (looked, on_looked) = mpsc::channel::<()>();
    let on_looked = Mutex::new(on_looked);
    let set = std::thread::spawn(move || {
        let host = Host {
            before_set: Some(Arc::new(move || {
                saving.send(()).unwrap();
                on_looked.lock().unwrap().recv().unwrap();
            })),
            ..setting()
        };
        run(&command("set", &path), &host).unwrap()
    });
    on_saving.recv().unwrap();
    let host = Host::default();
    assert_eq!(
        run(&command("status", dir.path()), &host).unwrap(),
        "not-set"
    );
    assert_eq!(host.opens.load(Ordering::SeqCst), 0);
    assert_eq!(host.writes.load(Ordering::SeqCst), 0);
    looked.send(()).unwrap();
    assert_eq!(set.join().unwrap(), "stored");
    assert!(stored(dir.path()).contains(TOKEN));
}

#[test]
fn a_running_core_refuses_set_without_touching_the_store() {
    let dir = config_dir();
    let _core = MaintenanceGuard::acquire(dir.path()).unwrap();
    let host = setting();
    let error = run(&command("set", dir.path()), &host).unwrap_err();
    assert!(error.contains("core is running"), "{error}");
    assert!(!dir.path().join("credentials").exists());
    assert_eq!(host.opens.load(Ordering::SeqCst), 0);
    assert!(!host.read.get());
}

#[test]
fn a_running_core_refuses_delete_and_keeps_the_token() {
    let dir = config_dir();
    run(&command("set", dir.path()), &setting()).unwrap();
    let _core = MaintenanceGuard::acquire(dir.path()).unwrap();
    let host = Host::default();
    let error = run(&command("delete", dir.path()), &host).unwrap_err();
    assert!(error.contains("core is running"), "{error}");
    assert!(stored(dir.path()).contains(TOKEN));
    assert_eq!(host.writes.load(Ordering::SeqCst), 0);
}

#[test]
fn set_takes_the_token_from_a_pipe_only_and_validates_it() {
    let dir = config_dir();
    let terminal = Host {
        terminal: true,
        ..setting()
    };
    let error = run(&command("set", dir.path()), &terminal).unwrap_err();
    assert!(error.contains("terminal"), "{error}");
    assert!(!terminal.read.get());

    for input in [
        "short".to_owned(),
        "a".repeat(8193),
        format!("{}\n", "a".repeat(8193)),
        format!("{TOKEN}\nsecond line"),
    ] {
        let host = Host {
            input,
            ..Host::default()
        };
        let error = run(&command("set", dir.path()), &host).unwrap_err();
        assert!(error.contains("8 to 8192"), "{error}");
        assert!(!error.contains(TOKEN), "{error}");
        assert_eq!(host.opens.load(Ordering::SeqCst), 0);
    }
    assert!(!dir.path().join("credentials").exists());

    let longest = Host {
        input: format!("{}\n", "a".repeat(8192)),
        ..Host::default()
    };
    assert_eq!(
        run(&command("set", dir.path()), &longest).unwrap(),
        "stored"
    );
}

#[test]
fn usage_errors_do_not_repeat_the_arguments() {
    for words in [
        &["cloud"][..],
        &["cloud", "token"],
        &["cloud", "token", TOKEN],
        &["cloud", "token", "set", TOKEN],
        &["cloud", "token", "set", "--config-dir"],
        &["cloud", "token", "set", "--config-dir", "/d", TOKEN],
        &["cloud", TOKEN, "set"],
    ] {
        let error = run(&argv(words), &setting()).unwrap_err();
        assert!(error.starts_with("usage:"), "{words:?}: {error}");
        assert!(!error.contains(TOKEN), "{error}");
    }
}
