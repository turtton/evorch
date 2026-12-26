//! `evorch cloud token set|delete|status`: the cloud provider token in the credential store
//! the core of the same config directory reads (ADR 0056 §8).
//!
//! `set` and `delete` run only while no core uses the directory. The token is read from
//! standard input only, and nothing printed here holds a lower error's text.

use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use cloud::ProviderKind;
use cloud::token::{self, Token};
use core_instance::{ConfigIdentity, InstanceError, MaintenanceGuard};
use sandbox::{CredentialError, CredentialStore};

const USAGE: &str = "usage: evorch cloud token set|delete|status [--config-dir <dir>]
`set` reads the token from standard input; pipe it in, never pass it as an argument.";

/// A token and a line ending; reading this much without one means the input is too long.
const MAX_INPUT: u64 = token::MAX_TOKEN as u64 + 1;

/// What the command touches outside itself.
pub trait TokenCliHost {
    /// Held while the store is changed.
    type Guard;

    fn default_config_dir(&self) -> Option<PathBuf>;
    /// Excludes a core from `config_dir`.
    fn guard(&self, config_dir: &Path) -> Result<Self::Guard, InstanceError>;
    /// The normalised directory `guard` protects, which may differ from the path it was given.
    fn guarded_dir<'a>(&self, guard: &'a Self::Guard) -> &'a Path;
    fn open_store(&self, store_dir: &Path) -> Result<Arc<dyn CredentialStore>, CredentialError>;
    /// Whether `key` is stored, without creating or changing anything.
    fn secret_exists(&self, store_dir: &Path, key: &str) -> Result<bool, CredentialError>;
    /// The identity of an existing config directory.
    fn identity(&self, config_dir: &Path) -> io::Result<String>;
    fn stdin_is_terminal(&self) -> bool;
    fn stdin(&self) -> Box<dyn Read>;
}

/// The host of the real command.
pub struct SystemHost;

impl TokenCliHost for SystemHost {
    type Guard = MaintenanceGuard;

    fn default_config_dir(&self) -> Option<PathBuf> {
        config::user_config_dir()
    }

    fn guard(&self, config_dir: &Path) -> Result<MaintenanceGuard, InstanceError> {
        MaintenanceGuard::acquire(config_dir)
    }

    fn guarded_dir<'a>(&self, guard: &'a MaintenanceGuard) -> &'a Path {
        guard.config_dir()
    }

    fn open_store(&self, store_dir: &Path) -> Result<Arc<dyn CredentialStore>, CredentialError> {
        sandbox::credential::open_default(store_dir)
    }

    fn secret_exists(&self, store_dir: &Path, key: &str) -> Result<bool, CredentialError> {
        sandbox::credential::secret_exists(store_dir, key)
    }

    fn identity(&self, config_dir: &Path) -> io::Result<String> {
        Ok(ConfigIdentity::new(config_dir)?.identity().to_owned())
    }

    fn stdin_is_terminal(&self) -> bool {
        io::stdin().is_terminal()
    }

    fn stdin(&self) -> Box<dyn Read> {
        Box::new(io::stdin())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Set,
    Delete,
    Status,
}

/// The arguments are never repeated in an error: one may be a token given by mistake.
fn parse(argv: &[String]) -> Result<(Action, Option<PathBuf>), String> {
    let usage = || USAGE.to_owned();
    let mut words = argv.iter().map(String::as_str);
    if words.next() != Some("cloud") || words.next() != Some("token") {
        return Err(usage());
    }
    let action = match words.next() {
        Some("set") => Action::Set,
        Some("delete") => Action::Delete,
        Some("status") => Action::Status,
        _ => return Err(usage()),
    };
    let config_dir = match (words.next(), words.next(), words.next()) {
        (None, ..) => None,
        (Some("--config-dir"), Some(dir), None) => Some(PathBuf::from(dir)),
        _ => return Err(usage()),
    };
    Ok((action, config_dir))
}

/// Runs the command and returns what it did: `stored`, `deleted`, `set` or `not-set`.
///
/// # Errors
/// A message for the user, made of fixed words and the config directory's path.
pub fn run<H: TokenCliHost>(argv: &[String], host: &H) -> Result<&'static str, String> {
    let (action, config_dir) = parse(argv)?;
    let config_dir = config_dir
        .or_else(|| host.default_config_dir())
        .ok_or("cannot resolve the config directory; pass --config-dir")?;
    // The directory the core opens its credential store on.
    let store_dir = |config_dir: &Path| config_dir.join("credentials");
    let key = |config_dir: &Path| {
        host.identity(config_dir)
            .map(|identity| token::key(ProviderKind::Fly, &identity))
            .map_err(|error| directory_error(config_dir, &error))
    };
    let store_error = |_| "the credential store failed".to_owned();
    match action {
        Action::Status => {
            // Looking must not create the directory, which naming its identity would.
            let exists = config_dir
                .try_exists()
                .map_err(|error| directory_error(&config_dir, &error))?;
            let set = exists
                && host
                    .secret_exists(&store_dir(&config_dir), &key(&config_dir)?)
                    .map_err(store_error)?;
            Ok(if set { "set" } else { "not-set" })
        }
        Action::Set => {
            if host.stdin_is_terminal() {
                return Err(format!(
                    "refusing to read the token from a terminal, where it would be echoed\n{USAGE}"
                ));
            }
            let guard = guard(host, &config_dir)?;
            // From here only the guarded directory: the given path may be a link that moves.
            let config_dir = host.guarded_dir(&guard);
            let token = read_token(host.stdin())?;
            let key = key(config_dir)?;
            let store = host
                .open_store(&store_dir(config_dir))
                .map_err(store_error)?;
            token::store(store.as_ref(), &key, &token)
                .map_err(|_| "the credential store failed".to_owned())?;
            Ok("stored")
        }
        Action::Delete => {
            let guard = guard(host, &config_dir)?;
            let config_dir = host.guarded_dir(&guard);
            let key = key(config_dir)?;
            let store = host
                .open_store(&store_dir(config_dir))
                .map_err(store_error)?;
            token::delete(store.as_ref(), &key)
                .map_err(|_| "the credential store failed".to_owned())?;
            Ok("deleted")
        }
    }
}

fn directory_error(config_dir: &Path, error: &io::Error) -> String {
    format!(
        "cannot use the config directory {}: {}",
        config_dir.display(),
        error.kind()
    )
}

fn guard<H: TokenCliHost>(host: &H, config_dir: &Path) -> Result<H::Guard, String> {
    host.guard(config_dir).map_err(|error| match error {
        InstanceError::AlreadyRunning => {
            "an evorch core is running or starting for this config directory; stop it completely \
             first"
                .to_owned()
        }
        InstanceError::Io(error) => directory_error(config_dir, &error),
    })
}

fn read_token(input: Box<dyn Read>) -> Result<Token, String> {
    let invalid = || "the token must be 8 to 8192 printable ASCII characters".to_owned();
    let mut bytes = Vec::new();
    input
        .take(MAX_INPUT)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read standard input: {}", error.kind()))?;
    if bytes.len() as u64 == MAX_INPUT && !bytes.ends_with(b"\n") {
        return Err(invalid());
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    Token::parse(text).map_err(|_| invalid())
}

pub fn main(argv: Vec<String>) -> ExitCode {
    let result =
        run(&argv, &SystemHost).map(|token| serde_json::json!({"provider": "fly", "token": token}));
    super::print_json(result)
}

#[cfg(test)]
mod tests;
