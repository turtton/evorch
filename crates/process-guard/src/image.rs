//! Verified immutable helper inode, never a pathname-based spawn fallback.
use crate::{
    COMPAT_ID, TARGET,
    wire::{ABI, invalid},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileReceipt {
    pub file: String,
    pub size_bytes: u64,
    pub sha256: String,
}
fn valid_recipe(b: &Bundle) -> bool {
    use std::collections::BTreeSet;
    let mut args = b.helper.build_args.iter().map(String::as_str);
    if args.next() != Some("build") {
        return false;
    }
    let (mut locked, mut release) = (false, false);
    let (mut packages, mut bins) = (BTreeSet::new(), BTreeSet::new());
    // Only the GUI distribution recipe below carries a feature selection.
    let mut features = None;
    // Only the cloud environment recipe below selects a compilation target.
    let mut target = None;
    while let Some(flag) = args.next() {
        match flag {
            "--locked" if !locked => locked = true,
            "--release" if !release => release = true,
            "--features" if features.is_none() => {
                let Some(value) = args.next() else {
                    return false;
                };
                features = Some(value);
            }
            "--target" if target.is_none() => {
                let Some(value) = args.next() else {
                    return false;
                };
                target = Some(value);
            }
            "-p" | "--bin" => {
                let Some(value) = args.next() else {
                    return false;
                };
                if !(if flag == "-p" {
                    &mut packages
                } else {
                    &mut bins
                })
                .insert(value)
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    if !locked || release != (b.helper.profile == "release") {
        return false;
    }
    let set = |v: &[&'static str]| v.iter().copied().collect::<BTreeSet<_>>();
    if b.purpose != "distribution" {
        return features.is_none()
            && target.is_none()
            && packages == set(&["process-guard"])
            && bins == set(&["evorch-process-guard"]);
    }
    if !release {
        return false;
    }
    let roles = b
        .callers
        .iter()
        .map(|c| c.role.as_str())
        .collect::<BTreeSet<_>>();
    if roles.len() != b.callers.len() {
        return false;
    }
    // The in-environment executor of a cloud lane (ADR 0056): the one recipe that selects a
    // target, a static musl build with its own guard helper. The caller is `evorch-tool-executor`.
    // A reader built for another target refuses this bundle by its `target` (GuardImage::open).
    const ENV_TARGET: &str = "x86_64-unknown-linux-musl";
    if let Some(target) = target {
        return target == ENV_TARGET
            && b.target == ENV_TARGET
            && features.is_none()
            && packages == set(&["process-guard", "remote-exec"])
            && bins == set(&["evorch-process-guard", "evorch-tool-executor"])
            && roles == set(&["executor"]);
    }
    // The GUI/CEF product (`evorch-gui-cef`): the one recipe that selects a feature. The GUI binds
    // itself to the guard bundle installed beside it (libexec/evorch-gui-cef); the renderer and
    // the CEF helper are built by the same invocation but are not callers.
    if features == Some("browser-cef/cef") {
        return packages == set(&["browser-cef", "evorch-renderer", "gui", "process-guard"])
            && bins
                == set(&[
                    "evorch-cef-helper",
                    "evorch-gui",
                    "evorch-process-guard",
                    "evorch-renderer",
                ])
            && roles == set(&["gui"]);
    }
    if features.is_some() {
        return false;
    }
    (packages == set(&["evorch-core", "process-guard"])
        && bins == set(&["evorch-core", "evorch-process-guard"])
        && roles == set(&["core"]))
        // The shipped product: the thin CLI (`evorch`) and the JS worker are built and installed
        // beside the callers, but they are not callers (neither binds); the core and the offline
        // tool bind themselves, and only they are named in the bundle.
        || (packages
            == set(&[
                "evorch",
                "evorch-core",
                "evorch-js-worker",
                "evorch-offline",
                "process-guard",
            ])
            && bins
                == set(&[
                    "evorch",
                    "evorch-core",
                    "evorch-js-worker",
                    "evorch-offline",
                    "evorch-process-guard",
                ])
            && roles == set(&["core", "offline"]))
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HelperReceipt {
    pub package: String,
    pub bin: String,
    pub file: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub profile: String,
    pub features: Vec<String>,
    pub build_args: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CallerReceipt {
    pub role: String,
    pub file: String,
    pub size_bytes: u64,
    pub sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bundle {
    pub schema_version: u32,
    pub kind: String,
    pub purpose: String,
    pub target: String,
    pub source_sha: String,
    pub guard_abi: u16,
    pub guard_compat_id: String,
    pub helper: HelperReceipt,
    pub callers: Vec<CallerReceipt>,
}
#[derive(Debug)]
pub struct GuardImage {
    file: File,
    pub bundle: Bundle,
    pub manifest_path: PathBuf,
    dev: u64,
    ino: u64,
    verified_caller_sha256: Option<String>,
}
pub fn digest(file: &mut File) -> io::Result<(u64, String)> {
    let mut h = Sha256::new();
    let mut size = 0;
    let mut b = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut b)?;
        if n == 0 {
            break;
        }
        h.update(&b[..n]);
        size += n as u64;
    }
    Ok((size, format!("{:x}", h.finalize())))
}
fn sealed(f: &File, mode: u32) -> io::Result<()> {
    let m = f.metadata()?;
    if !m.is_file() || m.mode() & 0o777 != mode {
        return Err(invalid(
            "guard bundle requires regular 0444 manifest and 0555 helper (including no owner-write bit)",
        ));
    }
    Ok(())
}
fn open_at(dir: &File, name: &str, flags: i32) -> io::Result<File> {
    let c = std::ffi::CString::new(name).map_err(|_| invalid("NUL in guard path"))?;
    let n = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(n) })
}
fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}
impl GuardImage {
    pub fn open(manifest: &Path, installed_role: Option<&str>) -> io::Result<Self> {
        if !manifest.is_absolute() {
            return Err(invalid(
                "EVORCH_PROCESS_GUARD_BUNDLE must be an absolute manifest path; run scripts/guard-artifact.sh prepare",
            ));
        }
        let parent = manifest
            .parent()
            .ok_or_else(|| invalid("guard manifest parent"))?;
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_DIRECTORY)
            .open(parent)?;
        let name = manifest
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(|| invalid("guard manifest filename"))?;
        let mut mf = open_at(&dir, name, libc::O_RDONLY)?;
        sealed(&mf, 0o444)?;
        if mf.metadata()?.len() > 64 * 1024 {
            return Err(invalid("guard manifest too large"));
        }
        let b: Bundle = serde_json::from_reader(&mut mf)
            .map_err(|e| invalid(&format!("guard manifest JSON: {e}")))?;
        if b.schema_version != 1
            || b.kind != "evorch-guard-bundle"
            || b.target != TARGET
            || b.guard_abi != ABI
            || b.guard_compat_id != COMPAT_ID
            || !hex(&b.source_sha, 40)
        {
            return Err(invalid("guard schema/target/source/ABI/compat mismatch"));
        }
        if !["distribution", "development", "test-helper"].contains(&b.purpose.as_str())
            || (b.purpose != "test-helper" && b.callers.is_empty())
            || (installed_role.is_some() && b.purpose == "test-helper")
        {
            return Err(invalid("guard bundle purpose/caller binding mismatch"));
        }
        let h = &b.helper;
        if h.package != "process-guard"
            || h.bin != "evorch-process-guard"
            || !h.features.is_empty()
            || !hex(&h.sha256, 64)
            || !["release", "dev"].contains(&h.profile.as_str())
        {
            return Err(invalid("guard helper receipt mismatch"));
        }
        if !valid_recipe(&b) {
            return Err(invalid("guard build recipe mismatch"));
        }
        let expected_dev = format!(".evorch-guard/{}/evorch-process-guard", h.sha256);
        if h.file != "evorch-process-guard"
            && !(b.purpose == "development" && h.file == expected_dev)
        {
            return Err(invalid("noncanonical guard helper relative path"));
        }
        let mut d = dir;
        let components: Vec<_> = h.file.split('/').collect();
        for part in &components[..components.len() - 1] {
            d = open_at(&d, part, libc::O_RDONLY | libc::O_DIRECTORY)?;
        }
        let mut file = crate::non_stdio(open_at(
            &d,
            components[components.len() - 1],
            libc::O_RDONLY,
        )?)?;
        sealed(&file, 0o555)?;
        if digest(&mut file)? != (h.size_bytes, h.sha256.clone()) {
            return Err(invalid("guard helper hash/size mismatch"));
        }
        let m = file.metadata()?;
        let verified_caller_sha256 = if let Some(role) = installed_role {
            let mut exe = File::open("/proc/self/exe")?;
            let (size, sha) = digest(&mut exe)?;
            let actual = std::env::current_exe()?.canonicalize()?;
            let filename = actual
                .file_name()
                .and_then(|p| p.to_str())
                .ok_or_else(|| invalid("caller ELF filename"))?;
            if actual.parent() != Some(parent)
                || !b.callers.iter().any(|c| {
                    c.role == role && c.file == filename && c.size_bytes == size && c.sha256 == sha
                })
            {
                return Err(invalid("running caller ELF is not bound to guard bundle"));
            }
            Some(sha)
        } else {
            None
        };
        Ok(Self {
            file,
            bundle: b,
            manifest_path: manifest.into(),
            dev: m.dev(),
            ino: m.ino(),
            verified_caller_sha256,
        })
    }
    /// The measured digest of `/proc/self/exe` after successful installed
    /// caller binding. Library-only bundles do not verify any caller.
    pub fn verified_caller_sha256(&self) -> Option<&str> {
        self.verified_caller_sha256.as_deref()
    }
    pub fn inherited_exec_path(&self) -> PathBuf {
        format!("/proc/self/fd/{}", self.file.as_raw_fd()).into()
    }
    /// Approved PTY-only locator, independent of the helper stdio setup.
    /// Caller must retain this image and share its PID namespace until exec.
    /// Missing proc access fails closed; this never reopens the distribution path.
    pub fn pty_exec_path(&self) -> PathBuf {
        format!("/proc/{}/fd/{}", std::process::id(), self.file.as_raw_fd()).into()
    }
    pub fn identity_args(&self) -> [String; 2] {
        [self.dev.to_string(), self.ino.to_string()]
    }
    pub fn identity(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }
}
/// Must run before connecting or forking. Protects compatible guard images;
/// an arbitrary non-guard ELF cannot be forced to perform this check.
pub fn verify_running_identity(dev: u64, ino: u64) -> io::Result<()> {
    let m = std::fs::metadata("/proc/self/exe")?;
    if (m.dev(), m.ino()) != (dev, ino) {
        return Err(invalid("guard running inode identity mismatch"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENV_TARGET: &str = "x86_64-unknown-linux-musl";
    const ENV_ARGS: &str = "build --locked --release --target x86_64-unknown-linux-musl \
        -p process-guard -p remote-exec --bin evorch-process-guard --bin evorch-tool-executor";

    fn accepted(purpose: &str, target: &str, roles: &[&str], args: &str) -> bool {
        valid_recipe(&Bundle {
            schema_version: 1,
            kind: "evorch-guard-bundle".into(),
            purpose: purpose.into(),
            target: target.into(),
            source_sha: "0".repeat(40),
            guard_abi: ABI,
            guard_compat_id: COMPAT_ID.into(),
            helper: HelperReceipt {
                package: "process-guard".into(),
                bin: "evorch-process-guard".into(),
                file: "evorch-process-guard".into(),
                size_bytes: 1,
                sha256: "0".repeat(64),
                profile: "release".into(),
                features: Vec::new(),
                build_args: args.split_whitespace().map(String::from).collect(),
            },
            callers: roles
                .iter()
                .map(|role| CallerReceipt {
                    role: (*role).into(),
                    file: format!("{role}-elf"),
                    size_bytes: 1,
                    sha256: "0".repeat(64),
                })
                .collect(),
        })
    }

    /// The environment recipe is one exact combination; changing any single part refuses it.
    #[test]
    fn environment_recipe_accepts_only_the_exact_static_executor() {
        let env = |args: &str| accepted("distribution", ENV_TARGET, &["executor"], args);
        assert!(env(ENV_ARGS));
        for (from, to) in [
            (ENV_TARGET, "x86_64-unknown-linux-gnu"),
            (ENV_TARGET, "aarch64-unknown-linux-musl"),
            ("--target x86_64-unknown-linux-musl ", ""),
            ("--locked ", ""),
            ("--release ", ""),
            ("-p remote-exec ", ""),
            ("-p remote-exec", "-p remote-exec -p evorch-core"),
            ("-p remote-exec", "-p evorch-core"),
            ("--bin evorch-process-guard ", ""),
            (
                "--bin evorch-tool-executor",
                "--bin evorch-tool-executor --bin evorch-core",
            ),
            ("--bin evorch-tool-executor", "--bin evorch-core"),
            ("--release", "--release --features browser-cef/cef"),
            ("--release", "--release --target x86_64-unknown-linux-musl"),
        ] {
            let args = ENV_ARGS.replacen(from, to, 1);
            assert_ne!(args, ENV_ARGS, "{from}");
            assert!(!env(&args), "{from} -> {to}");
        }
        // `--target` without a value.
        assert!(!env(&format!(
            "{} --target",
            ENV_ARGS.replacen("--target x86_64-unknown-linux-musl ", "", 1)
        )));
        for roles in [
            &[][..],
            &["core"],
            &["executor", "core"],
            &["executor", "executor"],
        ] {
            assert!(
                !accepted("distribution", ENV_TARGET, roles, ENV_ARGS),
                "{roles:?}"
            );
        }
        assert!(!accepted(
            "distribution",
            "x86_64-unknown-linux-gnu",
            &["executor"],
            ENV_ARGS
        ));
        let guard_only = "build --locked --release -p process-guard --bin evorch-process-guard";
        for purpose in ["development", "test-helper"] {
            assert!(accepted(purpose, ENV_TARGET, &["executor"], guard_only));
            assert!(!accepted(
                purpose,
                ENV_TARGET,
                &["executor"],
                &format!("{guard_only} --target {ENV_TARGET}")
            ));
            assert!(!accepted(purpose, ENV_TARGET, &["executor"], ENV_ARGS));
        }
    }
}
