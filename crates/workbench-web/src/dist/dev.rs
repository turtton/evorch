//! Development only (feature `dev-dist`, #2397): the dist is read from a directory on each
//! request, so a rebuilt dist (`scripts/build-web-ui.sh`) is visible after a browser reload
//! without restarting the core. No packaging path enables the feature.
//!
//! Only regular files that resolve to a place inside the directory are served, and nothing is
//! cached by the server or served as immutable.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::response::Response;
use http::{Method, StatusCode};

use super::{REVALIDATE, entry, file_response, negotiate, not_found, text};

/// Names the directory a `dev-dist` build serves instead of the embedded dist. Read when the web
/// server starts; unset or empty keeps the embedded dist.
pub const DEV_DIST_ENV: &str = "EVORCH_WEB_DEV_DIST_DIR";

const REBUILD: &str = "Build it with scripts/build-web-ui.sh, then reload.";

/// The directory [`DEV_DIST_ENV`] names, absolute so that it does not follow the working
/// directory. It need not exist yet.
pub(super) fn configured() -> Option<Arc<PathBuf>> {
    let value = std::env::var_os(DEV_DIST_ENV).filter(|value| !value.is_empty())?;
    let dir = std::path::absolute(&value).unwrap_or_else(|_| PathBuf::from(value));
    Some(Arc::new(dir))
}

/// [`serve`] on a blocking thread.
pub(super) async fn serve_blocking(
    dir: Arc<PathBuf>,
    method: Method,
    path: String,
    accept_encoding: Option<String>,
) -> Response {
    tokio::task::spawn_blocking(move || serve(&dir, &method, &path, accept_encoding.as_deref()))
        .await
        .unwrap_or_else(|_| {
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "reading the dev dist failed",
            )
        })
}

fn serve(dir: &Path, method: &Method, path: &str, accept_encoding: Option<&str>) -> Response {
    let wanted = match entry(method, path) {
        Ok(wanted) => wanted,
        Err(response) => return *response,
    };
    // The manifest is not part of an embedded dist either.
    if wanted == "dist-manifest.json" {
        return not_found();
    }
    // Resolved on every request: a rebuild removes and recreates the directory.
    let root = match dir.canonicalize() {
        Ok(root) => root,
        Err(error) => {
            return text(
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "cannot read the dev dist directory {}: {error}\n{REBUILD}",
                    dir.display()
                ),
            );
        }
    };
    let plain = match resolve(&root, wanted) {
        Ok(Some(plain)) => plain,
        Ok(None) if wanted == "index.html" => {
            return text(
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "no index.html in the dev dist directory {}\n{REBUILD}",
                    dir.display()
                ),
            );
        }
        Ok(None) => return not_found(),
        Err(error) => return unreadable(wanted, &error),
    };
    // A compressed form that cannot be resolved is not offered; the plain file still is.
    let (file, encoding) = negotiate(wanted, accept_encoding, plain, |name| {
        resolve(&root, name).ok().flatten()
    });
    match std::fs::read(&file) {
        Ok(body) => file_response(wanted, Body::from(body), encoding, REVALIDATE),
        Err(error) => unreadable(wanted, &error),
    }
}

fn unreadable(wanted: &str, error: &io::Error) -> Response {
    text(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("cannot read {wanted} in the dev dist directory: {error}"),
    )
}

/// The regular file `name` names inside `root`. `None` when there is none, which includes a
/// name that climbs out of `root` and a symlink that leads out of it.
fn resolve(root: &Path, name: &str) -> io::Result<Option<PathBuf>> {
    let climbs = name
        .split('/')
        .any(|part| matches!(part, "" | "." | "..") || part.contains('\\'));
    if climbs {
        return Ok(None);
    }
    let file = match root.join(name).canonicalize() {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound
                    | ErrorKind::NotADirectory
                    | ErrorKind::InvalidInput
                    | ErrorKind::InvalidFilename
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    // Not a directory, and not a FIFO or device that would block the read.
    Ok((file.starts_with(root) && file.metadata()?.is_file()).then_some(file))
}
