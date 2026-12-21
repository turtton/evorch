//! Convert the configured clean/process drivers to required, empty
//! drivers. An unused global LFS setup is harmless. A worktree read that
//! actually needs conversion must fail before it can return raw bytes.
use super::*;
use std::collections::BTreeSet;
use windows_security::installation::{Directory, MachineGit};

type Drivers = BTreeSet<String>;

fn names(data: &[u8]) -> Result<Drivers, GitReadError> {
    let data = data.strip_suffix(&[0]).ok_or(GitReadError::Failed)?;
    let mut result = Drivers::new();
    for key in data.split(|&b| b == 0) {
        let key = std::str::from_utf8(key).map_err(|_| GitReadError::Failed)?;
        let name = key
            .strip_prefix("filter.")
            .and_then(|key| {
                key.strip_suffix(".clean")
                    .or_else(|| key.strip_suffix(".process"))
            })
            .ok_or(GitReadError::Failed)?;
        // Never pass configuration syntax from an untrusted subsection to
        // -c. Subsections are case sensitive. Do not fold or normalize.
        if !(1..=64).contains(&name.len())
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(GitReadError::Failed);
        }
        result.insert(name.to_owned());
        if result.len() > 32 {
            return Err(GitReadError::TooLarge);
        }
    }
    Ok(result)
}

fn drivers(reader: &GitReader, command: OwnedCommand) -> Result<Drivers, GitReadError> {
    let result = reader.read(
        command,
        &[
            "config",
            "--includes",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^filter\..*\.(clean|process)$",
        ],
        STDERR_LIMIT,
    )?;
    if !result.stderr.is_empty() {
        return Err(GitReadError::Failed);
    }
    match result.status.code() {
        Some(1) if result.stdout.is_empty() => Ok(Drivers::new()),
        Some(0) => names(&result.stdout),
        _ => Err(GitReadError::Failed),
    }
}

pub(super) fn run(
    reader: &GitReader,
    dir: &Path,
    arguments: &[&str],
    limit: usize,
) -> Result<GitOutput, GitReadError> {
    // Keep both pins through the last reap. The checkout is selected by
    // the builtin only after the Windows loader has run.
    let installation = MachineGit::pin().map_err(|_| GitReadError::Failed)?;
    let directory = Directory::pin(dir).map_err(|_| GitReadError::Failed)?;
    let command = || native_command(&installation, &directory).map_err(|_| GitReadError::Failed);
    if !matches!(arguments.first().copied(), Some("diff" | "status")) {
        return reader.read(command()?, arguments, limit);
    }
    // --no-ext-diff and --no-textconv alone do not disable worktree
    // conversions. Every read has its own one-process Job, so even a
    // new configuration between checks cannot launch a helper.
    let filters = drivers(reader, command()?)?;
    let mut builtin = command()?;
    for name in &filters {
        for value in ["clean=", "process=", "required=true"] {
            builtin.arg("-c").arg(format!("filter.{name}.{value}"));
        }
    }
    let result = reader.read(builtin, arguments, limit)?;
    if !result.status.success()
        || !result.stderr.is_empty()
        || filters != drivers(reader, command()?)?
    {
        return Err(GitReadError::Failed);
    }
    Ok(result)
}

fn native_command(
    installation: &MachineGit,
    directory: &Directory,
) -> std::io::Result<OwnedCommand> {
    let image = installation.path();
    let system = windows_security::system_directory()?;
    let mut command = OwnedCommand::new(image);
    command
        .current_dir(image.parent().ok_or(std::io::ErrorKind::InvalidData)?)
        .env("PATH", &system)
        .env(
            "SystemRoot",
            system.parent().ok_or(std::io::ErrorKind::InvalidData)?,
        )
        .args(["--no-pager", "-C"])
        .arg(directory.dos_path()?);
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_is_bounded_and_preserves_the_exact_driver_name() {
        let keys = b"filter.Example.clean\0filter.Example.process\0filter.example.clean\0";
        assert_eq!(
            names(keys).unwrap(),
            Drivers::from(["Example".into(), "example".into()])
        );
        for key in [
            "",
            "\0",
            "filter.ab.clean",
            "filter..clean\0",
            "filter.ab.smudge\0",
            "filter.a=b.clean\0",
            "filter.a.b.process\0",
            "filter.a b.clean\0",
            "filter.test.clean\0\0",
        ] {
            assert!(names(key.as_bytes()).is_err(), "{key:?}");
        }
        let mut many = Vec::new();
        for i in 0..33 {
            many.extend_from_slice(format!("filter.driver{i}.process\0").as_bytes());
        }
        assert_eq!(names(&many), Err(GitReadError::TooLarge));
    }

    #[test]
    fn only_the_single_process_session_blocks_a_helper_start() {
        // An inbox console builtin starts one known child from System32.
        // A normal session must still run it. Neither the checkout nor PATH
        // from the test process participates in executable resolution.
        let system = windows_security::system_directory().unwrap();
        let ledger = SpawnLedger::new();
        for restricted in [true, false] {
            let mut command = OwnedCommand::new(system.join("cmd.exe"));
            command
                .current_dir(&system)
                .env_clear()
                .env("SystemRoot", system.parent().unwrap())
                .env("PATH", &system)
                .args(["/D", "/Q", "/C", "where.exe", "cmd.exe"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let spawn = if restricted {
                OwnedSession::spawn_single_owned
            } else {
                OwnedSession::spawn_owned
            };
            let result = spawn(Some(&ledger), ChildKind::Other, None, &mut command)
                .unwrap()
                .output(None)
                .unwrap();
            assert_eq!(result.status.success(), !restricted, "{result:?}");
            let output = String::from_utf8_lossy(&result.stdout).to_ascii_lowercase();
            assert_eq!(output.contains("cmd.exe"), !restricted, "{result:?}");
        }
        let stats = ledger.child_stats();
        assert_eq!(
            (stats.registered, stats.reaped, stats.unconfirmed),
            (2, 2, 0)
        );
    }
}
