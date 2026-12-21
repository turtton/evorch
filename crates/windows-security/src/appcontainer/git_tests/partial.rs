use super::*;

#[test]
fn partial_clones_only_expose_available_verified_objects() {
    if !requested() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let f = Fixture::with_format(format);
        fs::write(f.workspace.join("local"), b"packed\n").unwrap();
        f.git(&["add", "local"]);
        f.git(&["commit", "-qm", "first"]);
        f.git(&["repack", "-ad"]);
        fs::write(f.workspace.join("absent"), b"loose\n").unwrap();
        f.git(&["add", "absent"]);
        f.git(&["commit", "-qm", "second"]);

        // Capture the oracle before marking a pack as promised or
        // removing an object. No Git process runs after this point.
        let id = String::from_utf8(f.git(&["rev-parse", "HEAD:absent"])).unwrap();
        f.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{},pending", id.trim()),
        ]);
        let commands = [
            "diff --cached --name-status",
            "diff --cached --name-status HEAD",
            "diff --staged --name-only -- pending",
            "ls-files",
            "ls-files --stage",
            "show :local",
            "show HEAD:local",
            "branch --show-current",
            "rev-parse HEAD",
        ];
        let expected = commands.map(|cmd| f.git(&cmd.split_ascii_whitespace().collect::<Vec<_>>()));
        let git = f.workspace.join(".git");
        let packs = git.join("objects/pack");
        let pack = fs::read_dir(&packs)
            .unwrap()
            .map(|r| r.unwrap().path())
            .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .unwrap();
        let marker = pack.with_extension("promisor");
        fs::write(&marker, b"").unwrap();
        let file = git.join("config");
        let config = fs::read_to_string(&file)
            .unwrap()
            .replace("repositoryformatversion = 0", "repositoryformatversion = 1");
        fs::write(&file,format!("{config}\n[remote \"origin\"]\nurl = ./unused\nfetch = +refs/heads/*:refs/remotes/origin/*\npromisor = true\npartialclonefilter = blob:none\n")).unwrap();
        let id = id.trim();
        let missing = git.join("objects").join(&id[..2]).join(&id[2..]);
        // Move the loose file outside the workspace, including on NTFS
        // where Git marks object files read-only.
        fs::rename(&missing, f.temp.path().join("held")).unwrap();
        let index = fs::read(git.join("index")).unwrap();
        let config = fs::read(&file).unwrap();
        let count = fs::read_dir(&packs).unwrap().count();
        let invoke =
            |cmd: &str, ok| f.execute("", Invocation::shell(format!("git {cmd}")).unwrap(), ok);
        for (command, bytes) in commands.into_iter().zip(expected) {
            assert_eq!(invoke(command, true), bytes, "{format} {command}");
        }
        for command in [
            "diff --cached",
            "diff --name-status",
            "show :absent",
            "show HEAD:absent",
            "show HEAD~1:local",
            "rev-parse --short HEAD",
            "rev-parse HEAD~1",
            "diff --name-only HEAD~1 HEAD",
            "diff --cached --name-only HEAD~1",
            "log -1 --oneline",
            "status --short",
            "diff",
        ] {
            invoke(command, false);
        }
        assert!(!missing.exists());
        assert!(!git.join("index.lock").exists());
        assert!(!git.join("FETCH_HEAD").exists());
        assert_eq!(fs::read(git.join("index")).unwrap(), index);
        assert_eq!(fs::read(&file).unwrap(), config);
        assert_eq!(fs::read(&marker).unwrap(), b"");
        assert_eq!(fs::read_dir(&packs).unwrap().count(), count);
        fs::remove_file(&marker).unwrap();
        invoke("ls-files", false);
    }
}
