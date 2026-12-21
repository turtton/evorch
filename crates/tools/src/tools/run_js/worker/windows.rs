//! The native host is a trusted WebAssembly interpreter, never a native JS
//! engine. Authenticate the exact packaged build before supplying any input.
use super::{CommandSpec, Prepared, Sandbox, WORKER_ENV, WORKER_FILE};
use sandbox::{SandboxError, WrappedCommand};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read},
    os::windows::fs::OpenOptionsExt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

struct Interpreter(String);
impl Sandbox for Interpreter {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        if spec.program != self.0
            || !spec.args.is_empty()
            || spec.cwd.is_some()
            || !spec.extra_env.is_empty()
        {
            return Err(SandboxError::InvalidSpec {
                detail: "unexpected JS interpreter launch options".into(),
            });
        }
        Ok(WrappedCommand {
            fds: Default::default(),
            cwd: std::path::Path::new(&self.0)
                .parent()
                .map(ToOwned::to_owned),
            program: self.0.clone(),
            args: vec![],
            inherit_env: false,
            env: vec![],
        })
    }
}

pub(super) fn prepare(cancel: &AtomicBool) -> Result<Prepared, String> {
    if std::env::var_os(WORKER_ENV).is_some() {
        return Err(format!(
            "{WORKER_ENV} cannot override the Windows JS interpreter"
        ));
    }
    let expected = option_env!("EVORCH_WINDOWS_JS_SHA256")
        .ok_or("this build has no packaged Windows JS interpreter")?;
    let path = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name(format!("{WORKER_FILE}.exe"));
    let verify = || -> io::Result<_> {
        let pins = windows_security::relative::pin_parents(&path)?;
        let mut file = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        windows_security::identity(&file)?;
        windows_security::validate_executable(&path)?;
        let mut hash = Sha256::new();
        let mut buf = vec![0; 65536];
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        if !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(expected) {
            return Err(io::Error::other(
                "Windows JS interpreter does not match this build",
            ));
        }
        Ok((pins, file))
    };
    let pins = verify().map_err(|e| format!("cannot authenticate Windows JS interpreter: {e}"))?;
    let program = path
        .to_str()
        .ok_or("non-UTF-8 JS interpreter path")?
        .to_owned();
    Ok(Prepared {
        sandbox: Arc::new(Interpreter(program.clone())),
        spec: CommandSpec {
            program,
            args: vec![],
            cwd: None,
            extra_env: vec![],
        },
        keep_alive: vec![Box::new(pins)],
    })
}
