//! The installation-wide agent host id sent as `ext_agent_host_id`.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

use crate::ProviderError;

/// Filename within the application's user configuration directory.
pub const CODEX_AGENT_HOST_ID_FILE: &str = "codex-agent-host-id";

const PREFIX: &str = "urn:uuid:";

/// A stable `urn:uuid:<v4>` that is independent of any credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexAgentHostId(String);

impl CodexAgentHostId {
    /// The value to send.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Loads the id, or atomically publishes a new one without replacing a concurrent winner.
    /// An existing but invalid file is an error: replacing it would change the installation id.
    ///
    /// # Errors
    /// [`ProviderError::Request`] when the file cannot be read, written or parsed.
    pub fn load_or_create(path: &Path) -> Result<Self, ProviderError> {
        if let Some(id) = read_id(path)? {
            return Ok(id);
        }
        let directory = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(directory).map_err(|_| id_error())?;
        let id = Self(format!("{PREFIX}{}", uuid::Uuid::new_v4()));
        let mut temporary = tempfile::NamedTempFile::new_in(directory).map_err(|_| id_error())?;
        writeln!(temporary, "{}", id.0).map_err(|_| id_error())?;
        temporary.as_file().sync_all().map_err(|_| id_error())?;
        match temporary.persist_noclobber(path) {
            Ok(_) => Ok(id),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                read_id(path)?.ok_or_else(id_error)
            }
            Err(_) => Err(id_error()),
        }
    }
}

fn read_id(path: &Path) -> Result<Option<CodexAgentHostId>, ProviderError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(id_error()),
    };
    let mut text = String::new();
    file.take(129)
        .read_to_string(&mut text)
        .map_err(|_| id_error())?;
    let text = text.trim();
    let uuid = text.strip_prefix(PREFIX).ok_or_else(id_error)?;
    let value = uuid::Uuid::parse_str(uuid).map_err(|_| id_error())?;
    if text.len() > 64
        || value.get_version_num() != 4
        || value.get_variant() != uuid::Variant::RFC4122
    {
        return Err(id_error());
    }
    Ok(Some(CodexAgentHostId(text.to_owned())))
}

fn id_error() -> ProviderError {
    ProviderError::Request("Could not load or create the Codex agent host id".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: no file / When: load_or_create twice / Then: a urn:uuid v4 is published once and reused
    #[test]
    fn the_id_is_created_once_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(CODEX_AGENT_HOST_ID_FILE);
        let first = CodexAgentHostId::load_or_create(&path).unwrap();
        assert!(first.as_str().starts_with("urn:uuid:"));
        assert_eq!(first, CodexAgentHostId::load_or_create(&path).unwrap());
        assert_ne!(
            first,
            CodexAgentHostId::load_or_create(&dir.path().join("other")).unwrap()
        );
    }

    // Given: invalid existing contents / When: load_or_create / Then: error and the file is not replaced
    #[test]
    fn an_invalid_file_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CODEX_AGENT_HOST_ID_FILE);
        for bad in [
            "",
            "not-a-uuid",
            "urn:uuid:not-a-uuid",
            "550e8400-e29b-41d4-a716-446655440000",
        ] {
            fs::write(&path, bad).unwrap();
            assert!(CodexAgentHostId::load_or_create(&path).is_err(), "{bad}");
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
    }

    // Given: racing creators / When: all call load_or_create / Then: they agree on one id
    #[test]
    fn concurrent_creators_agree() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CODEX_AGENT_HOST_ID_FILE);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || CodexAgentHostId::load_or_create(&path).unwrap())
            })
            .collect();
        let ids: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(ids.windows(2).all(|pair| pair[0] == pair[1]));
    }
}
