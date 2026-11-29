use std::path::{Path, PathBuf};

fn production_rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_str().unwrap();
        if entry.file_type().unwrap().is_dir() {
            if !matches!(name, "tests" | "test_support") {
                production_rust_files(&path, files);
            }
        } else if name.ends_with(".rs")
            && !matches!(name, "tests.rs" | "test_support.rs")
            && !name.ends_with("_tests.rs")
        {
            files.push(path);
        }
    }
}

fn delegation_lines(source: &str) -> impl Iterator<Item = usize> + '_ {
    let mut lines = source.lines().enumerate().peekable();
    std::iter::from_fn(move || {
        while let Some((number, line)) = lines.next() {
            // Rustfmt aligns the module's closing brace with its declaration.
            if let Some(indent) = line.strip_suffix("#[cfg(test)]")
                && lines.peek().is_some_and(|(_, next)| {
                    next.strip_prefix(indent)
                        .is_some_and(|next| next.starts_with("mod ") && next.ends_with('{'))
                })
            {
                lines.find(|(_, line)| line.strip_prefix(indent) == Some("}"));
                continue;
            }
            if !line.trim_start().starts_with("//")
                && line
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|name| matches!(name, "delegate_chat" | "delegate_chat_seeded"))
            {
                return Some(number + 1);
            }
        }
        None
    })
}

#[test]
fn host_chat_delegation_has_one_root_entry() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let crates = manifest.parent().unwrap();
    let guard = manifest.join("src/commands/root.rs");
    let mut files = Vec::new();
    for name in ["workbench-host", "evorch-core", "evorch"] {
        production_rust_files(&crates.join(name).join("src"), &mut files);
    }
    let mut sites = Vec::new();
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        for number in delegation_lines(&source) {
            if file == guard {
                let enclosing = source
                    .lines()
                    .take(number)
                    .filter_map(|line| line.split_once("fn "))
                    .last()
                    .map(|(_, function)| function);
                assert!(
                    enclosing.is_some_and(|name| name.starts_with("start_chat_root(")),
                    "{}:{number}: bypasses start_chat_root",
                    file.display()
                );
            }
            sites.push((file.clone(), number));
        }
    }
    assert_eq!(
        sites.iter().map(|(file, _)| file).collect::<Vec<_>>(),
        [&guard],
        "direct runtime delegation bypasses the fork guard: {sites:?}"
    );
}
