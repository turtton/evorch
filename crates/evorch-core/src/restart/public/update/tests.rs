use super::*;
use core_launcher::{
    handoff::{HandoffDescription, SchemaRange},
    handoff_description::running_platform,
};
use std::os::unix::fs::PermissionsExt;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::unix::pipe::{Receiver, Sender},
};
use workbench_authority::test_support::{Lease, local, web};
use workbench_protocol::{
    envelope::Provenance,
    ids::{ClientId, RunId},
};

const EPOCH: InstanceEpoch = InstanceEpoch(7);
const RUNNING_SCHEMA: u32 = 10;

/// Opened for reading and writing, so that neither end waits for the other to open.
fn fifo(path: &Path) -> fs::File {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

/// A small final image of this platform, never executed, and its identity.
#[cfg(target_os = "linux")]
fn described_image(path: &Path) -> String {
    executable(path, b"\x7fELF fixture");
    core_instance::handoff::elf_identity(path).unwrap()
}
/// A thin arm64 Mach-O header and a body: the target check reads only the header and hashes the
/// file.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn described_image(path: &Path) -> String {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const CPU_TYPE_ARM64: u32 = 0x0100_000c;
    let mut image = Vec::new();
    image.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
    image.extend_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
    image.extend_from_slice(b"described fixture image");
    executable(path, &image);
    core_instance::platform::darwin::image::target_identity(path).unwrap()
}

fn executable(path: &Path, text: &[u8]) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn desktop() -> (IngressContext, Lease) {
    context(Surface::Desktop, Some(LocalSurface::Desktop))
}
fn context(surface: Surface, declared: Option<LocalSurface>) -> (IngressContext, Lease) {
    let (authority, lease) = local();
    let provenance = Provenance::human(surface, ClientId::new("client").unwrap());
    (
        IngressContext::new(provenance, authority).with_declared_local_surface(declared),
        lease,
    )
}

/// One config directory with the update target `nix`, a resolver script, and build outputs
/// the resolver reports.
struct Rig {
    dir: tempfile::TempDir,
    service: Arc<UpdateService>,
    ledger: SpawnLedger,
    marker: PathBuf,
}

impl Rig {
    fn root(&self) -> PathBuf {
        fs::canonicalize(self.dir.path()).unwrap()
    }
    fn links(&self) -> PathBuf {
        self.root().join(LINKS)
    }
    fn link_names(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.links()) else {
            return Vec::new();
        };
        let mut names: Vec<_> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
    /// A build output whose core describes itself as given.
    fn output(&self, name: &str, schema: (u32, u32), protocol: u32, platform: &str) -> PathBuf {
        let root = self.root();
        let out = root.join(name);
        fs::create_dir_all(out.join("bin")).unwrap();
        fs::create_dir_all(out.join("libexec")).unwrap();
        let elf = root.join(format!("{name}.elf"));
        let identity = described_image(&elf);
        let mut description = HandoffDescription::for_running_with_verified_identity(
            identity,
            1,
            1,
            1,
            SchemaRange {
                minimum: schema.0,
                maximum: schema.1,
            },
            protocol,
            "catalog".into(),
        )
        .unwrap();
        description.elf_path = elf;
        description.platform = platform.into();
        let json = root.join(format!("{name}.json"));
        fs::write(&json, serde_json::to_vec(&description).unwrap()).unwrap();
        executable(&out.join("bin/gui"), b"#!/bin/sh\n");
        executable(
            &out.join("libexec/core"),
            format!("#!/bin/sh\ncat '{}'\n", json.display()).as_bytes(),
        );
        out
    }
    fn good_output(&self) -> PathBuf {
        self.output(
            "good",
            (RUNNING_SCHEMA - 5, RUNNING_SCHEMA),
            34,
            &running_platform(),
        )
    }
    /// A resolver that records its start, then runs `body` with the link as `$1`.
    fn resolver(&self, body: &str) {
        let script = self.root().join("resolve.sh");
        executable(
            &script,
            format!(
                "#!/bin/sh\nset -u\nPATH='{}'\nprintf x >> '{}'\n{body}\n",
                std::env::var("PATH").unwrap_or_default(),
                self.marker.display()
            )
            .as_bytes(),
        );
        self.write_config(&format!(
            "[core.restart.targets.nix]\nargv = ['{}', '{{out_link}}']\ngui_suffix = 'bin/gui'\ncore_suffix = 'libexec/core'\nresolve_timeout_secs = 60\n",
            script.display()
        ));
    }
    fn write_config(&self, text: &str) {
        fs::write(self.root().join("config.toml"), text).unwrap();
    }
    fn starts(&self) -> usize {
        fs::read_to_string(&self.marker).map_or(0, |text| text.len())
    }
    /// A resolver that announces itself on a FIFO and waits on another before it reports `out`.
    fn blocking_resolver(&self, out: &Path) -> (BufReader<Receiver>, Sender) {
        let started = self.root().join("started");
        let release = self.root().join("release");
        for fifo in [&started, &release] {
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(fifo)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        self.resolver(&format!(
            "printf '%s\\n' started > '{}'\nIFS= read -r go < '{}'\nln -s '{}' \"$1\"\nprintf '%s\\n' '{}'",
            started.display(),
            release.display(),
            out.display(),
            out.display()
        ));
        let receiver = Receiver::from_file(fifo(&started)).unwrap();
        let sender = Sender::from_file(fifo(&release)).unwrap();
        (BufReader::new(receiver), sender)
    }
    async fn idle(&self) {
        loop {
            let changed = self.service.shared.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if matches!(&*self.service.shared.slot.lock().unwrap(), Slot::Idle) {
                return;
            }
            changed.await;
        }
    }
    async fn prepare(&self, context: &IngressContext) -> Result<UpdatePrepared, WorkbenchError> {
        self.service.prepare(context, request("nix")).await
    }
    fn link_resolver(&self, out: &Path) {
        self.resolver(&format!(
            "ln -s '{}' \"$1\"\nprintf '%s\\n' '{}'",
            out.display(),
            out.display()
        ));
    }
}

fn request(target: &str) -> PrepareUpdate {
    PrepareUpdate {
        target_id: AdminId::new(target).unwrap(),
        expected_core_epoch: EPOCH,
        operation_id: AdminId::new("op").unwrap(),
    }
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let targets = Arc::new(UpdateCatalog::new(
        Arc::new(crate::restart::public::RestartSettings::new(root.clone())),
        RUNNING_SCHEMA,
        running_platform(),
        Default::default(),
    ));
    let ledger = SpawnLedger::default();
    let seen = ledger.clone();
    Rig {
        marker: root.join("started-count"),
        service: Arc::new(UpdateService::new(
            EPOCH,
            targets,
            Arc::new(move || Some(seen.clone())),
        )),
        ledger,
        dir,
    }
}

#[tokio::test]
async fn only_a_verified_local_connection_that_declared_the_desktop_may_ask() {
    let rig = rig();
    rig.link_resolver(&rig.good_output());
    let (agent_authority, _agent_lease) = local();
    let (web_principal, _web_lease) = web(
        "tab",
        tokio::time::Instant::now() + std::time::Duration::from_secs(3600),
    );
    let (cli_claim, _l1) = context(Surface::Cli, Some(LocalSurface::Cli));
    let (cli_as_desktop, _l2) = context(Surface::Desktop, Some(LocalSurface::Cli));
    let (unspecified, _l3) = context(Surface::Desktop, None);
    let (desktop_on_cli, _l4) = context(Surface::Cli, Some(LocalSurface::Desktop));
    let refused = [
        (
            "web",
            IngressContext::new(
                Provenance::human(Surface::Web, ClientId::new("tab").unwrap()),
                workbench_authority::TransportAuthority::from_web_context(Some(&web_principal)),
            ),
        ),
        (
            "unverified",
            IngressContext::unverified(Provenance::human(
                Surface::Desktop,
                ClientId::new("c").unwrap(),
            ))
            .with_declared_local_surface(Some(LocalSurface::Desktop)),
        ),
        (
            "agent",
            IngressContext::new(
                Provenance::agent(RunId::new("run").unwrap()),
                agent_authority,
            ),
        ),
        ("cli", cli_claim),
        ("cli declared on a desktop surface", cli_as_desktop),
        ("no declaration", unspecified),
        ("desktop declared on a cli surface", desktop_on_cli),
    ];
    for (name, context) in refused {
        let error = rig.prepare(&context).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied, "{name}");
        let error = rig.service.targets(&context).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied, "{name} targets");
    }
    assert_eq!(rig.starts(), 0, "no resolver ran for a refused caller");
    assert!(rig.link_names().is_empty());

    let (explicit, _lease) = desktop();
    rig.prepare(&explicit).await.unwrap();
    assert_eq!(rig.starts(), 1);
}

#[tokio::test]
async fn a_stale_epoch_or_an_unknown_target_runs_nothing() {
    let rig = rig();
    rig.link_resolver(&rig.good_output());
    let (context, _lease) = desktop();
    let mut stale = request("nix");
    stale.expected_core_epoch = InstanceEpoch(8);
    let error = rig.service.prepare(&context, stale).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleEpoch);
    assert_eq!(
        error.details,
        Some(ErrorDetails::Epoch {
            expected: InstanceEpoch(8),
            actual: EPOCH
        })
    );
    let error = rig
        .service
        .prepare(&context, request("missing"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(rig.starts(), 0);
}

#[tokio::test]
async fn a_prepare_reports_what_it_found_and_keeps_its_link() {
    let rig = rig();
    let out = rig.good_output();
    rig.link_resolver(&out);
    let (context, _lease) = desktop();
    let prepared = rig.prepare(&context).await.unwrap();
    prepared.validate().unwrap();
    assert_eq!(Path::new(&prepared.root), fs::canonicalize(&out).unwrap());
    assert!(prepared.gui.path.ends_with("bin/gui"));
    assert!(prepared.core.path.ends_with("libexec/core"));
    assert_eq!(prepared.schema_upgrade, None);
    assert_eq!(prepared.core_epoch, EPOCH);
    let link = PathBuf::from(prepared.link.clone().unwrap());
    assert_eq!(link.parent().unwrap(), rig.links());
    assert!(
        link.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("nix-")
    );
    assert_eq!(fs::read_link(&link).unwrap(), out);
    assert_eq!(
        fs::metadata(rig.links()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    // The same connection may prepare again: a new name, and the first link is the client's.
    let again = rig.prepare(&context).await.unwrap();
    assert_ne!(again.link, prepared.link);
    assert!(fs::symlink_metadata(&link).is_ok());
    assert_eq!(rig.link_names().len(), 2);
}

#[tokio::test]
async fn a_resolver_that_fails_or_reports_nonsense_prepares_nothing_and_frees_the_slot() {
    let rig = rig();
    let good = rig.good_output();
    let empty = rig.root().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let (context, _lease) = desktop();
    let cases = [
        ("exit 1".to_owned(), "failing resolver"),
        ("printf '%s\\n' relative/path".to_owned(), "relative output"),
        (
            format!("printf '%s\\n' '{}/missing'", rig.root().display()),
            "output that does not exist",
        ),
        (
            format!("printf '%s\\n' '{}'", empty.display()),
            "output without executables",
        ),
        (
            format!(
                "ln -s '{}' \"$1\"\nprintf '%s\\n%s\\n' '{}' '{}'",
                good.display(),
                good.display(),
                good.display()
            ),
            "two lines of output",
        ),
    ];
    for (body, name) in cases {
        rig.resolver(&body);
        let error = rig.prepare(&context).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict, "{name}");
        assert!(
            !error.message.contains(&rig.root().display().to_string()),
            "{name}: {}",
            error.message
        );
        rig.idle().await;
        assert!(
            rig.link_names().is_empty(),
            "{name}: its own link is removed"
        );
    }
    // The core's own state was never touched: the next build simply works.
    rig.link_resolver(&good);
    rig.prepare(&context).await.unwrap();
}

#[tokio::test]
async fn the_schema_of_the_new_build_decides_and_only_a_newer_maximum_is_an_upgrade() {
    let rig = rig();
    let (context, _lease) = desktop();
    let own = running_platform();
    let platform: &str = &own;
    // (name, schema range, protocol version, platform, expected upgrade or refusal)
    let cases = [
        ("same range", (5, 10), 34, platform, Some(None)),
        ("newer maximum", (5, 12), 34, platform, Some(Some((10, 12)))),
        (
            "lower bound is the running schema",
            (10, 12),
            34,
            platform,
            Some(Some((10, 12))),
        ),
        ("maximum below", (3, 9), 34, platform, None),
        ("minimum above", (11, 14), 34, platform, None),
        ("other platform", (5, 10), 34, "linux-other", None),
        ("other protocol version", (5, 10), 99, platform, Some(None)),
    ];
    for (name, schema, protocol, platform, expected) in cases {
        let out = rig.output(&name.replace(' ', "-"), schema, protocol, platform);
        rig.link_resolver(&out);
        let result = rig.prepare(&context).await;
        match expected {
            Some(upgrade) => assert_eq!(
                result.unwrap().schema_upgrade.map(|u| (u.from, u.to)),
                upgrade,
                "{name}"
            ),
            None => assert_eq!(result.unwrap_err().code, ErrorCode::Conflict, "{name}"),
        }
    }
}

#[tokio::test]
async fn one_build_at_a_time_and_a_prepared_output_belongs_to_its_connection() {
    let rig = rig();
    let out = rig.good_output();
    let (mut started, release) = rig.blocking_resolver(&out);
    let (first, first_lease) = desktop();
    let (second, _second_lease) = desktop();
    let service = rig.service.clone();
    let building = tokio::spawn({
        let first = first.clone();
        async move { service.prepare(&first, request("nix")).await }
    });
    let mut line = String::new();
    started.read_line(&mut line).await.unwrap();

    // While it builds, nobody else (and not even its own owner) may start another.
    for context in [&second, &first] {
        let error = rig.prepare(context).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Busy);
    }
    release.try_write(b"go\n").unwrap();
    building.await.unwrap().unwrap();
    assert_eq!(rig.starts(), 1, "the refused attempts never ran a resolver");

    // Prepared: the other connection is refused until the owner is gone.
    assert_eq!(
        rig.prepare(&second).await.unwrap_err().code,
        ErrorCode::Busy
    );
    first_lease.revoke();
    rig.link_resolver(&out);
    rig.prepare(&second).await.unwrap();
}

#[tokio::test]
async fn a_dropped_request_cancels_its_build_and_the_slot_stays_busy_until_the_child_is_reaped() {
    let rig = rig();
    let out = rig.good_output();
    let (mut started, release) = rig.blocking_resolver(&out);
    let hold = Arc::new(Notify::new());
    *rig.service.shared.reap_hold.lock().unwrap() = Some(hold.clone());
    let (first, _first_lease) = desktop();
    let (second, _second_lease) = desktop();
    let service = rig.service.clone();
    let building = tokio::spawn(async move { service.prepare(&first, request("nix")).await });
    let mut line = String::new();
    started.read_line(&mut line).await.unwrap();
    building.abort();
    assert!(building.await.unwrap_err().is_cancelled());

    assert_eq!(
        rig.prepare(&second).await.unwrap_err().code,
        ErrorCode::Busy
    );
    hold.notify_one();
    rig.idle().await;
    assert!(
        rig.link_names().is_empty(),
        "the cancelled build's link is removed"
    );
    // The slot is free again, and the killed resolver never reported.
    release.try_write(b"go\n").unwrap();
    rig.prepare(&second).await.unwrap();
    assert_eq!(rig.starts(), 2);
}

#[tokio::test]
async fn shutdown_cancels_a_build_and_waits_for_its_child() {
    let rig = rig();
    let (mut started, _release) = rig.blocking_resolver(&rig.good_output());
    let (context, _lease) = desktop();
    let service = rig.service.clone();
    let building = tokio::spawn(async move { service.prepare(&context, request("nix")).await });
    let mut line = String::new();
    started.read_line(&mut line).await.unwrap();

    rig.service.shutdown().await;
    assert!(matches!(
        &*rig.service.shared.slot.lock().unwrap(),
        Slot::Idle
    ));
    let stats = rig.ledger.child_stats();
    assert_eq!(stats.unconfirmed, 0);
    assert_eq!(stats.registered, stats.reaped);
    assert_eq!(
        building.await.unwrap().unwrap_err().code,
        ErrorCode::Conflict
    );
    assert!(
        rig.link_names().is_empty(),
        "the cancelled build's link is removed"
    );
    let (second, _second_lease) = desktop();
    assert_eq!(
        rig.prepare(&second).await.unwrap_err().code,
        ErrorCode::Draining,
        "a closed core takes no new build"
    );
}

#[tokio::test]
async fn a_failed_build_removes_only_its_own_link() {
    let rig = rig();
    let out = rig.good_output();
    rig.link_resolver(&out);
    let (context, _lease) = desktop();
    let kept = rig.prepare(&context).await.unwrap().link.unwrap();
    rig.resolver("ln -s /nonexistent \"$1\"\nexit 1");
    rig.prepare(&context).await.unwrap_err();
    rig.idle().await;
    assert_eq!(rig.link_names().len(), 1);
    assert!(fs::symlink_metadata(&kept).is_ok());
}

#[tokio::test]
async fn a_target_saved_after_start_is_listed_and_prepared_without_a_restart() {
    let rig = rig();
    let (context, _lease) = desktop();
    let UpdateReply::Targets(listed) = rig.service.targets(&context).await.unwrap();
    assert!(listed.targets.is_empty());
    assert_eq!(listed.core_epoch, EPOCH);
    assert_eq!(
        rig.prepare(&context).await.unwrap_err().code,
        ErrorCode::NotFound
    );

    rig.link_resolver(&rig.good_output());
    let UpdateReply::Targets(listed) = rig.service.targets(&context).await.unwrap();
    assert_eq!(
        listed
            .targets
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        ["nix"]
    );
    rig.prepare(&context).await.unwrap();

    rig.write_config("");
    assert_eq!(
        rig.prepare(&context).await.unwrap_err().code,
        ErrorCode::NotFound
    );
    let UpdateReply::Targets(listed) = rig.service.targets(&context).await.unwrap();
    assert!(listed.targets.is_empty());
}

#[tokio::test]
async fn the_resolver_argv_reaches_the_build_literally_never_through_a_shell() {
    const UPDATE_AND_PINNED: &str = "[core.restart.targets.nix]\nargv = ['/nonexistent-resolver', '{out_link}']\ngui_suffix = 'bin/gui'\ncore_suffix = 'libexec/core'\nresolve_timeout_secs = 60\n[core.restart.targets.pinned]\npath = '/usr/bin/true'\n";
    const LITERAL: &str = "literal ; $(exit 99) *";
    let rig = rig();
    let (context, _lease) = desktop();
    // The Update list reads a file that also holds pinned targets, across a save and a restore.
    rig.write_config(&format!(
        "{UPDATE_AND_PINNED}[core.restart.targets.saved]\npath = '/usr/bin/false'\n"
    ));
    assert!(
        rig.service.targets(&context).await.is_ok(),
        "Update and pinned targets with `saved` added"
    );
    rig.write_config(UPDATE_AND_PINNED);
    assert!(
        rig.service.targets(&context).await.is_ok(),
        "the restored Update and pinned targets"
    );

    let out = rig.good_output();
    rig.resolver(&format!(
        "[ \"$#\" = 2 ] && [ \"$2\" = '{LITERAL}' ] || exit 1\nln -s '{o}' \"$1\"\nprintf '%s\\n' '{o}'",
        o = out.display()
    ));
    rig.write_config(&format!(
        "[core.restart.targets.nix]\nargv = ['{}', '{{out_link}}', '{LITERAL}']\ngui_suffix = 'bin/gui'\ncore_suffix = 'libexec/core'\nresolve_timeout_secs = 60\n",
        rig.root().join("resolve.sh").display()
    ));
    rig.prepare(&context).await.unwrap();
    assert_eq!(rig.starts(), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_cancelled_build_kills_and_reaps_its_resolver_and_grandchild() {
    use rustix::process::{Pid, PidfdFlags, pidfd_open};
    use tokio::io::unix::AsyncFd;

    let rig = rig();
    let pids = rig.root().join("pids");
    let block = rig.root().join("block");
    for path in [&pids, &block] {
        assert!(
            std::process::Command::new("mkfifo")
                .arg(path)
                .status()
                .unwrap()
                .success()
        );
    }
    let mut started = BufReader::new(Receiver::from_file(fifo(&pids)).unwrap());
    let mut children = rig.ledger.watch_children();
    let before = rig.ledger.child_stats();
    // The grandchild stays in the resolver's group and never returns by itself.
    rig.resolver(&format!(
        "( IFS= read -r never < '{}' ) &\nprintf '%s %s\\n' \"$$\" \"$!\" > '{}'\nwait \"$!\"",
        block.display(),
        pids.display()
    ));
    let (context, _lease) = desktop();
    let service = rig.service.clone();
    let building = tokio::spawn(async move { service.prepare(&context, request("nix")).await });
    let mut line = String::new();
    started.read_line(&mut line).await.unwrap();
    let deaths: Vec<_> = line
        .split_whitespace()
        .map(|pid| {
            let pid = Pid::from_raw(pid.parse().unwrap()).unwrap();
            AsyncFd::new(pidfd_open(pid, PidfdFlags::empty()).unwrap()).unwrap()
        })
        .collect();
    assert_eq!(deaths.len(), 2);
    loop {
        children.borrow_and_update();
        if rig
            .ledger
            .children()
            .iter()
            .any(|child| child.kind == sandbox::ChildKind::RestartResolver)
        {
            break;
        }
        children.changed().await.unwrap();
    }

    rig.service.shutdown().await;
    let after = rig.ledger.child_stats();
    assert_eq!(after.registered - before.registered, 1);
    assert_eq!(after.reaped - before.reaped, 1);
    assert_eq!(after.unconfirmed, before.unconfirmed);
    assert!(rig.ledger.children().is_empty());
    for death in deaths {
        assert!(death.readable().await.unwrap().ready().is_readable());
    }
    assert_eq!(
        building.await.unwrap().unwrap_err().code,
        ErrorCode::Conflict
    );
}
