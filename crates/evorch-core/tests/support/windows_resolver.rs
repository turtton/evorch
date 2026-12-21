//! Native CI driver and literal resolver. Never installed with the product.
#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
#[path = "../../src/restart/public/resolver.rs"]
mod resolver;

#[cfg(windows)]
mod federation_stdio;
#[cfg(windows)]
mod windows_federation;
#[cfg(windows)]
mod windows_update;

#[cfg(windows)]
fn main() {
    use std::{
        env, fs,
        io::{Read, Write},
        path::PathBuf,
        time::Duration,
    };
    let args = env::args().skip(1).collect::<Vec<_>>();
    if let [mode, directory, names @ ..] = args.as_slice()
        && mode == "check-images"
    {
        use windows_security::relative::{open_file, open_root};
        assert_eq!(names.len(), 6);
        let root = open_root(directory.as_ref()).unwrap();
        let mut images = std::collections::HashSet::new();
        for name in names {
            // Use the same single-link identity check as a handoff. The
            // CI checkout need not itself be a trusted installation.
            let image = open_file(&root, &PathBuf::from(format!("{name}.exe"))).unwrap();
            assert!(image.metadata().unwrap().is_file());
            assert!(images.insert(windows_security::identity(&image).unwrap()));
        }
        return;
    }
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    if args.first().is_some_and(|mode| mode == "prepare") {
        runtime().block_on(async {
            tokio::time::timeout(
                Duration::from_secs(60),
                windows_update::check(args[1].as_ref(), args[2].as_ref(), args[3].parse().unwrap()),
            )
            .await
            .unwrap();
        });
        return;
    }
    if let [mode, root] = args.as_slice()
        && mode == "federation"
    {
        runtime().block_on(windows_federation::check(root.as_ref()));
        return;
    }
    if args == ["check"] {
        runtime().block_on(check());
        return;
    }
    if args == ["sleeper"] {
        std::thread::sleep(Duration::from_secs(60));
        return;
    }
    let image = env::current_exe().unwrap();
    assert_eq!(
        env::current_dir().unwrap().canonicalize().unwrap(),
        image.parent().unwrap().canonicalize().unwrap()
    );
    for key in [
        "EVORCH_RESOLVER_SENTINEL",
        "RUST_BACKTRACE",
        "USERPROFILE",
        "LOCALAPPDATA",
    ] {
        assert!(env::var_os(key).is_none(), "unexpected ambient environment");
    }
    let system = PathBuf::from(env::var_os("SystemRoot").unwrap()).join("System32");
    assert_eq!(
        PathBuf::from(env::var_os("PATH").unwrap())
            .canonicalize()
            .unwrap(),
        system.canonicalize().unwrap()
    );
    assert_eq!(std::io::stdin().read(&mut [0; 1]).unwrap(), 0);
    match args[0].as_str() {
        "bundle" => {
            let mut marker = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(image.with_extension("builds"))
                .unwrap();
            writeln!(marker, "built").unwrap();
            assert_eq!(args.len(), 2);
            println!("{}", args[1]);
        }
        "choose" => {
            assert_eq!(args.len(), 4);
            assert_eq!(args[1], r#"日本語 & %PATH% ! "quoted" \"#);
            assert!(args[2].is_empty());
            let marker = image.with_extension("calls");
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(marker)
                .unwrap();
            writeln!(file, "called").unwrap();
            std::io::stdout()
                .write_all(format!("{}\r\n", args[3]).as_bytes())
                .unwrap();
        }
        "wait" => std::thread::sleep(Duration::from_secs(60)),
        "tree" => {
            let mut child = std::process::Command::new(&image)
                .arg("sleeper")
                .spawn()
                .unwrap();
            fs::write(image.with_extension("pid"), child.id().to_string()).unwrap();
            println!(r"C:\resolved");
            // The test deliberately leaves the child alive, holding stdout.
            if child.try_wait().unwrap().is_some() {
                std::process::exit(3);
            }
        }
        "oversized" => print!("{}", "x".repeat(5000)),
        "diagnostics" => eprint!("{}", "e".repeat(256 * 1024 + 1)),
        "error" => std::process::exit(7),
        "text" => std::io::stdout().write_all(args[1].as_bytes()).unwrap(),
        _ => panic!("unexpected fixture mode"),
    }
}

#[cfg(windows)]
async fn check() {
    use resolver::{ResolveError, resolve};
    use std::{env, fs, path::PathBuf, time::Duration};
    use tokio::sync::watch;
    let ledger = sandbox::SpawnLedger::new();
    let image = env::current_exe().unwrap();
    let exe = image.to_str().unwrap();
    let budget = Duration::from_secs(10);
    let (stop, cancel) = watch::channel(false);
    let run = |args: &[&str], budget| {
        let argv: Vec<_> = std::iter::once(exe)
            .chain(args.iter().copied())
            .map(String::from)
            .collect();
        let owner = ledger.clone();
        let cancel = cancel.clone();
        async move { resolve(&argv, budget, owner, cancel).await }
    };
    stop.send_replace(true);
    assert_eq!(run(&["wait"], budget).await, Err(ResolveError::Cancelled));
    stop.send_replace(false);
    assert_eq!(
        run(&["wait"], Duration::ZERO).await,
        Err(ResolveError::TimedOut)
    );
    assert_eq!(ledger.child_stats().registered, 0);
    for (mode, expected) in [
        ("oversized", ResolveError::OutputLimit),
        ("diagnostics", ResolveError::OutputLimit),
        ("error", ResolveError::Exit),
    ] {
        assert_eq!(
            run(&[mode], budget).await.unwrap_err().reason(),
            expected.reason()
        );
    }
    let longest = format!(r"C:\{}{}", "a\\".repeat(2046), "x");
    assert_eq!(longest.len(), 4096);
    for suffix in ["", "\n", "\r\n"] {
        let value = format!("{longest}{suffix}");
        assert_eq!(
            run(&["text", &value], budget).await.unwrap(),
            PathBuf::from(&longest)
        );
    }
    for bad in [
        r"\\host\share",
        r"\\?\UNC\host\share",
        r"C:\path\..\target",
        r"C:\path:stream",
        r"C:\nul",
        "C:\\one\r\nC:\\two\r\n",
        "C:\\ok\r",
        &format!("{longest}a"),
    ] {
        assert_eq!(
            run(&["text", bad], budget).await,
            Err(ResolveError::InvalidOutput)
        );
    }
    assert_eq!(
        run(&["wait"], Duration::from_millis(350)).await,
        Err(ResolveError::TimedOut)
    );
    let mut active = ledger.watch_children();
    let cancelling = run(&["wait"], budget);
    tokio::pin!(cancelling);
    tokio::select! {
        result = &mut cancelling => panic!("resolver completed before cancellation {result:?}"),
        _ = active.changed() => stop.send_replace(true),
    };
    assert_eq!(cancelling.await, Err(ResolveError::Cancelled));
    stop.send_replace(false);
    assert_eq!(
        run(&["tree"], budget).await.unwrap(),
        PathBuf::from(r"C:\resolved")
    );
    let pid = fs::read_to_string(image.with_extension("pid"))
        .unwrap()
        .parse::<u32>()
        .unwrap();
    assert!(pid != 0);
    assert!(ledger.children().is_empty());
    let stats = ledger.child_stats();
    assert_eq!(stats.registered, stats.reaped);
    assert_eq!(stats.unconfirmed, 0);
    ledger.close_fence();
    ledger.join_workers().await.unwrap();
    println!("Resolver controls passed including descendant termination and pipe EOF.");
}
