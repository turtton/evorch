//! Only trust guidance read through a local, single-link config file.
//! Hold the parent chain and exclude writers and renames during the read.
//! The loaded configuration keeps a stamp, never a lock that prevents saves.
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};
use windows_security::{
    FileTimes, file_times, identity,
    installation::{Directory, local_name, same_name},
    relative,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadId {
    object: (u64, u64),
    bytes: u64,
    times: FileTimes,
}

fn stamp(file: &File) -> Option<ReadId> {
    Some(ReadId {
        object: identity(file).ok()?,
        bytes: file.metadata().ok()?.len(),
        times: file_times(file).ok()?,
    })
}

struct Source {
    _parent: Directory,
    file: File,
    real: PathBuf,
    // Struct fields drop in declaration order. Close the file before letting
    // this process replace it, including when a read or stamp check fails.
    _read: std::sync::RwLockReadGuard<'static, ()>,
}

fn source(path: &Path) -> Option<Source> {
    local_name(path).ok()?;
    let parent = Directory::pin(path.parent()?).ok()?;
    let read = super::MAIN_FILE_IO
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let file = relative::open_source(parent.handle(), Path::new(path.file_name()?)).ok()?;
    let real = path.canonicalize().ok()?;
    same_name(path, &real).ok()?;
    if identity(&File::open(&real).ok()?).ok()? != identity(&file).ok()? {
        return None;
    }
    Some(Source {
        _parent: parent,
        file,
        real,
        _read: read,
    })
}

pub(crate) fn read(path: &Path, read_id: &mut Option<ReadId>) -> io::Result<String> {
    *read_id = None;
    let Some(mut input) = source(path) else {
        // Ordinary configuration still loads. The host refuses guidance
        // when the exact source could not be established.
        return std::fs::read_to_string(path);
    };
    let before = stamp(&input.file);
    let mut text = String::new();
    input.file.read_to_string(&mut text)?;
    *read_id = before.filter(|id| id.bytes == text.len() as u64 && Some(*id) == stamp(&input.file));
    Ok(text)
}

pub(super) fn resolve(path: &Path) -> Option<(PathBuf, ReadId)> {
    let input = source(path)?;
    Some((input.real, stamp(&input.file)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Config, ConfigError, LoadOptions, main_file_identity::MAIN_FILE_IO,
        save::checked_text_for_save_text, save_context::SaveScope,
    };

    const OLD: &str = "version = 3\n[sandbox]\nauto_review_prompt = 'old'\n";
    const NEW: &str = "version = 3\n[sandbox]\nauto_review_prompt = 'new'\n";

    // Given a live trusted source, the OS excludes direct edits. A settings writer
    // observes contention on the same gate, then publishes after the reader leaves.
    #[test]
    fn windows_trusted_read_excludes_publication_until_the_file_closes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let path = root.join("config.toml");
        std::fs::write(&path, OLD).unwrap();
        let load = || {
            Config::load_strict(&LoadOptions {
                user_config_dir: Some(root.clone()),
                read_env: false,
                ..Default::default()
            })
            .unwrap()
        };
        let old = load().auto_review_prompt_source.unwrap();
        let save =
            checked_text_for_save_text(&path, NEW.to_owned(), SaveScope::Standalone).unwrap();
        let reader = source(&path).unwrap();
        std::thread::scope(|scope| {
            let (attempt, waiting) = std::sync::mpsc::sync_channel(0);
            let writer = scope.spawn(move || {
                assert!(matches!(
                    MAIN_FILE_IO.try_write(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                attempt.send(()).unwrap();
                save.write()
            });
            waiting.recv().unwrap();
            let blocked = File::options().write(true).open(&path).unwrap_err();
            assert_eq!(blocked.raw_os_error(), Some(32)); // ERROR_SHARING_VIOLATION
            assert_eq!(std::fs::read_to_string(&path).unwrap(), OLD);
            drop(reader);
            writer.join().unwrap().unwrap();
        });
        assert!(!old.still_holds());
        let next = load();
        assert_eq!(next.sandbox.auto_review_prompt.as_deref(), Some("new"));
        assert!(next.auto_review_prompt_source.unwrap().still_holds());
    }

    // A separate editor has no in-process guard. Its incompatible OS handle
    // must still prevent replacement and leave only the original file.
    #[test]
    fn windows_external_reader_still_blocks_replacement_and_staging_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let path = root.join("config.toml");
        std::fs::write(&path, OLD).unwrap();
        let parent = Directory::pin(&root).unwrap();
        let external = relative::open_source(parent.handle(), Path::new("config.toml")).unwrap();
        let save =
            checked_text_for_save_text(&path, NEW.to_owned(), SaveScope::Standalone).unwrap();
        assert!(matches!(save.write(), Err(ConfigError::Io(_))));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), OLD);
        assert!(!root.join("config.toml.tmp").try_exists().unwrap());
        drop(external);
        let save =
            checked_text_for_save_text(&path, NEW.to_owned(), SaveScope::Standalone).unwrap();
        save.write().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), NEW);
    }
}
