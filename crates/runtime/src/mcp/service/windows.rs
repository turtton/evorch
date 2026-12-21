//! Windows stdio servers are native executables. Never ask a shell or
//! PATHEXT to select the command, even after a user has approved its name.
use super::*;
use windows_security::installation::{Directory, local_name, pin_executable};

fn invalid() -> McpErrorKind {
    McpErrorKind::Configuration
}

fn local_path(base: &Path, value: &str) -> Result<PathBuf, McpErrorKind> {
    let path = Path::new(value);
    let result = if path.is_absolute() {
        path.to_owned()
    } else {
        if value.is_empty() || path.has_root() || value.contains(':') {
            return Err(invalid());
        }
        // The base commonly has a verbatim drive prefix. Append one
        // component at a time so either relative separator works.
        let mut joined = base.to_owned();
        for part in path.components() {
            match part {
                std::path::Component::CurDir => (),
                std::path::Component::Normal(name) => joined.push(name),
                _ => return Err(invalid()),
            }
        }
        joined
    };
    local_name(&result).map_err(|_| invalid())?;
    Ok(result)
}

fn resolve_candidate(path: &Path) -> Option<PathBuf> {
    // Validate the drive and each component before canonicalization.
    // Refuse reparse points, aliases and untrusted installation directories.
    let _image = pin_executable(path).ok()?;
    path.canonicalize().ok()
}

pub(super) fn resolve(
    root: &Path,
    directory: &str,
    command: &str,
) -> Result<(PathBuf, PathBuf), McpErrorKind> {
    if command.is_empty()
        || command.contains('\0')
        || command.ends_with(['\\', '/', ' ', '.'])
        || Path::new(command).file_name().is_none()
    {
        return Err(invalid());
    }
    let mut image = PathBuf::from(command);
    match image.extension() {
        Some(ext) if ext.eq_ignore_ascii_case("exe") => (),
        None => image.as_mut_os_string().push(".exe"),
        _ => return Err(invalid()),
    }
    let name = image.to_str().ok_or_else(invalid)?;
    let dir = local_path(root, directory)?;
    let cwd = Directory::pin(&dir).map_err(|_| McpErrorKind::Unavailable)?;
    let executable = if command.contains(['/', '\\']) {
        resolve_candidate(&local_path(cwd.path(), name)?)
    } else {
        if command.contains(':') {
            return Err(invalid());
        }
        // Empty and relative PATH entries must not select a program in
        // the project. Approve the canonical location, never just the name.
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|dir| dir.is_absolute())
            .find_map(|dir| resolve_candidate(&dir.join(&image)))
    }
    .ok_or(McpErrorKind::Unavailable)?;
    Ok((executable, cwd.path().to_owned()))
}
