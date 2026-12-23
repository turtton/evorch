//! The rules every launched profile has besides its boundary regions (ADR 0052, "The profile").
//!
//! Each rule names its reason. The set is the minimum that starts a process,
//! runs `/bin/sh` and the base system commands, measured on macOS 26 with
//! `(deny default)`; the workloads of later steps (Cargo, git, compilers, the
//! Mach services) add to it with their own reasons. None of these
//! rules names a boundary path, so they hold no `(param ...)`.
//!
//! One exception goes beyond the boundary: dyld needs to read `/`, so a sandboxed
//! process can list the names of the top-level directories (not their contents).
//! The macOS user documentation (`docs/config/evorch-core.md`) lists it with the
//! other gaps.

/// The system identification every sandboxed process may read: CPU, memory
/// and OS, without the host name (ADR 0052, step 10: the run_js worker cannot
/// read it). A macro, as `concat!` takes only literals.
macro_rules! sysctl_names {
    () => {
        concat!(
            "  (sysctl-name \"hw.activecpu\") (sysctl-name \"hw.byteorder\")\n",
            "  (sysctl-name \"hw.cachelinesize\") (sysctl-name \"hw.cachelinesize_compat\")\n",
            "  (sysctl-name \"hw.cpufamily\") (sysctl-name \"hw.cpusubtype\") (sysctl-name \"hw.cputype\")\n",
            "  (sysctl-name \"hw.l1dcachesize\") (sysctl-name \"hw.l1icachesize\")\n",
            "  (sysctl-name \"hw.l2cachesize\") (sysctl-name \"hw.l3cachesize\")\n",
            "  (sysctl-name \"hw.logicalcpu\") (sysctl-name \"hw.logicalcpu_max\")\n",
            "  (sysctl-name \"hw.machine\") (sysctl-name \"hw.memsize\") (sysctl-name \"hw.model\")\n",
            "  (sysctl-name \"hw.ncpu\") (sysctl-name \"hw.nperflevels\")\n",
            "  (sysctl-name \"hw.pagesize\") (sysctl-name \"hw.pagesize_compat\")\n",
            "  (sysctl-name \"hw.physicalcpu\") (sysctl-name \"hw.physicalcpu_max\")\n",
            "  (sysctl-name \"hw.tbfrequency_compat\") (sysctl-name \"hw.vectorunit\")\n",
            "  (sysctl-name-prefix \"hw.optional.\") (sysctl-name-prefix \"hw.perflevel\")\n",
            "  (sysctl-name \"kern.argmax\")\n",
            "  (sysctl-name \"kern.maxfilesperproc\") (sysctl-name \"kern.osproductversion\")\n",
            "  (sysctl-name \"kern.osrelease\") (sysctl-name \"kern.ostype\")\n",
            "  (sysctl-name \"kern.osvariant_status\") (sysctl-name \"kern.osversion\")\n",
            "  (sysctl-name \"kern.secure_kernel\") (sysctl-name \"kern.usrstack64\")\n",
            "  (sysctl-name \"kern.version\")\n",
            "  (sysctl-name \"sysctl.proc_cputype\") (sysctl-name \"sysctl.proc_translated\")\n",
        )
    };
}

/// Placed before the regions, so that a region's rules win where they overlap.
pub(super) const BEFORE_REGIONS: &str = concat!(
    // Starting the target and its children.
    "(allow process-fork)\n",
    "(allow process-exec)\n",
    // dyld maps libraries and executables. Mapping needs a descriptor, which
    // only a readable file gives, so this grants no read of its own.
    "(allow file-map-executable)\n",
    // dyld opens `/` while starting every process and aborts when it cannot.
    // With the ancestor metadata of the regions this lets a process list the
    // names of the top-level directories, and read nothing below them.
    "(allow file-read-data (literal \"/\"))\n",
    // `/etc`, `/tmp` and `/var` are links into `/private`; following one reads
    // the link itself. Its target is covered (or not) by the regions.
    "(allow file-read-metadata (literal \"/etc\") (literal \"/tmp\") (literal \"/var\"))\n",
    // `/bin/sh` reads this link to choose the shell it runs.
    "(allow file-read* (literal \"/private/var/select/sh\"))\n",
    // `xcode-select` and `xcrun` (behind `/usr/bin/cc`, `git` and the other
    // shims) read this link when a developer directory was selected with
    // `xcode-select -s`. Its target is a system region (ADR 0052, "The profile", item 3).
    "(allow file-read* (literal \"/private/var/select/developer_dir\"))\n",
    // An Xcode bundle's tools refuse to run until they read the accepted
    // license version from this system preference (Xcode's machine-wide
    // settings; no user data).
    "(allow file-read* (literal \"/Library/Preferences/com.apple.dt.Xcode.plist\"))\n",
    // CPU, memory and OS identification that libc (`sysconf`, `uname`) and
    // language runtimes read, and the host name. Not `kern.proc.*`, the
    // process table.
    "(allow sysctl-read\n",
    sysctl_names!(),
    "  (sysctl-name \"kern.hostname\"))\n",
    // Mach services (ADR 0052, profile item 6): only these exact names, each
    // measured with ordinary command-line tools. User and group names
    // (`getpwuid`, `getgrgid`, `ls -l`, `id`, `whoami`, Python's `pwd`) come
    // from opendirectoryd, and group membership (`id -G`, `initgroups`) from
    // its membership service. Both answer user and group lookups (of a bound
    // network directory too); neither reads files or keychain items for the caller.
    "(allow mach-lookup\n",
    "  (global-name \"com.apple.system.opendirectoryd.libinfo\")\n",
    "  (global-name \"com.apple.system.opendirectoryd.membership\"))\n",
    // Processes see and signal only processes of the same sandbox.
    "(allow process-info* (target same-sandbox))\n",
    "(allow signal (target same-sandbox))\n",
);

/// Placed after the regions, so that no region (a read-only `/`, say) takes the
/// null device away; on Linux the device mount likewise comes after the binds.
pub(super) const AFTER_REGIONS: &str = concat!(
    "(allow file-read* file-write-data (literal \"/dev/null\") (literal \"/dev/zero\"))\n",
    "(allow file-read* (literal \"/dev/random\") (literal \"/dev/urandom\"))\n",
    // Terminal (ADR 0052, profile item 8). A PTY job opens its controlling
    // terminal through `/dev/tty`; a job without one gets `ENXIO` from the
    // kernel, not from this rule.
    "(allow file-read* file-write-data file-ioctl (literal \"/dev/tty\"))\n",
    // The job-control ioctls (`TIOCSPGRP` and friends) on the terminal the job
    // inherited. This grants no open: another terminal stays unreadable and
    // unwritable, and an ioctl needs a descriptor that only an open gives.
    "(allow file-ioctl (regex #\"^/dev/ttys[0-9]+$\"))\n",
);

/// The network variant's additions (ADR 0052, "The network variant"), measured
/// on macOS 26. Without them every socket operation of the isolated sandbox is
/// denied, loopback included, so host services stay unreachable (owner decision).
pub(super) const NETWORK: &str = concat!(
    // TCP and UDP to and from any address, loopback included, as on Linux.
    "(allow network-outbound (remote ip))\n",
    "(allow network-inbound (local ip))\n",
    "(allow network-bind (local ip))\n",
    // Name resolution goes through this one Unix socket. Every other Unix
    // socket stays denied, inside the boundary or not, so the core's control
    // socket, the Nix daemon and other host services stay unreachable.
    "(allow network-outbound (literal \"/private/var/run/mDNSResponder\"))\n",
    // Certificate evaluation (a TLS handshake) asks the user's trust agent.
    "(allow mach-lookup (global-name \"com.apple.trustd.agent\"))\n",
);

/// The whole profile of the run_js worker (ADR 0052, step 10, owner decision)
/// besides its own paths: no fork, exec only of the worker (granted with its
/// path), no Mach service, no network, no host name, signals and process
/// information only within its sandbox, and the null and random devices.
pub(super) const MINIMAL: &str = concat!(
    // dyld maps the worker and its libraries, and opens `/` while starting.
    "(allow file-map-executable)\n",
    "(allow file-read-data (literal \"/\"))\n",
    // The dyld shared cache, which holds the system libraries.
    "(allow file-read* (subpath \"/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld\"))\n",
    "(allow sysctl-read\n",
    sysctl_names!(),
    ")\n",
    "(allow process-info* (target same-sandbox))\n",
    "(allow signal (target same-sandbox))\n",
    "(allow file-read* file-write-data (literal \"/dev/null\"))\n",
    "(allow file-read* (literal \"/dev/random\") (literal \"/dev/urandom\"))\n",
);

/// The fixed part of the Claude Agent SDK child's profile (ADR 0053 D3, D4) besides its own
/// paths, its executables and its one loopback port: no Mach service, no Unix socket, signals and process information only within its sandbox, the null and random
/// devices, and the system reads that Node and its children need to start.
pub(super) const AGENT_SDK: &str = concat!(
    // Node forks the CLI, and the CLI its tool-free helpers; what each may execute is the exec
    // allowlist the compiler adds with the executables' paths.
    "(allow process-fork)\n",
    // dyld opens `/` while starting every process and aborts when it cannot.
    "(allow file-read-data (literal \"/\"))\n",
    // The dyld shared cache, which holds the system libraries.
    "(allow file-read* file-map-executable\n",
    "  (subpath \"/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld\"))\n",
    // `/etc`, `/tmp` and `/var` are links into `/private`; following one reads the link itself.
    "(allow file-read-metadata (literal \"/etc\") (literal \"/tmp\") (literal \"/var\"))\n",
    // Time zone data, which Node's `Intl` and `Date` read.
    "(allow file-read* (literal \"/private/etc/localtime\") (subpath \"/private/var/db/timezone\"))\n",
    // The system ICU data. The CLI uses the system's ICU, and without its data it stops before it
    // answers (measured on the pinned CLI; ADR 0053 step 5).
    "(allow file-read* (subpath \"/usr/share/icu\"))\n",
    // The reviewed names, and the host name: Node's `os` module, which the bridge and the SDK
    // import, aborts when `uname` fails, and `uname` fails as a whole when `kern.hostname` is
    // denied (measured on the bundle's Node; ADR 0053 step 5).
    "(allow sysctl-read\n",
    sysctl_names!(),
    "  (sysctl-name \"kern.hostname\"))\n",
    "(allow process-info* (target same-sandbox))\n",
    "(allow signal (target same-sandbox))\n",
    "(allow file-read* file-write-data file-ioctl (literal \"/dev/null\"))\n",
    "(allow file-read* (literal \"/dev/random\") (literal \"/dev/urandom\"))\n",
);
