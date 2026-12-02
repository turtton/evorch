use std::path::Path;

use serde_json::{Value, json};

use secret_guard::SecretRedactor;

use super::{CodeSymbols, Limits};
use crate::error::ToolError;
use crate::file_scope::FileScope;
use crate::result::ToolResult;
use crate::tool::Tool;

fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, content) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    dir
}

async fn raw(tool: &CodeSymbols, path: &Path, name: Option<&str>) -> Result<String, ToolError> {
    let mut args = json!({ "path": path });
    if let Some(name) = name {
        args["name"] = name.into();
    }
    let result = tool.execute(args).await?;
    assert!(!result.is_error);
    Ok(result.content)
}

async fn run(path: &Path, name: Option<&str>) -> Value {
    let content = raw(&CodeSymbols::default(), path, name).await.unwrap();
    serde_json::from_str(&content).unwrap()
}

async fn run_with(limits: Limits, path: &Path, name: &str) -> Value {
    let content = raw(&CodeSymbols::with_limits(limits), path, Some(name))
        .await
        .unwrap();
    serde_json::from_str(&content).unwrap()
}

type Row = (String, String, Option<String>, u64, u64, Option<u64>);

fn rows(result: &Value) -> Vec<Row> {
    result["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["path"].as_str().unwrap().to_owned(),
                item["kind"].as_str().unwrap().to_owned(),
                item["name"].as_str().map(str::to_owned),
                item["start"].as_u64().unwrap(),
                item["end"].as_u64().unwrap(),
                item["parent_line"].as_u64(),
            )
        })
        .collect()
}

fn hits(result: &Value) -> Vec<&str> {
    result["limits_hit"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit.as_str().unwrap())
        .collect()
}

fn row(
    path: &str,
    kind: &str,
    name: Option<&str>,
    start: u64,
    end: u64,
    parent: Option<u64>,
) -> Row {
    (
        path.to_owned(),
        kind.to_owned(),
        name.map(str::to_owned),
        start,
        end,
        parent,
    )
}

const OUTLINE: &str = "\
//! crate docs
use std::fmt;

/// Documented.
#[derive(Debug)]
pub struct Point {
    x: i32,
}

pub enum Shape { Dot, Line }

mod inner {
    pub fn helper() {
        fn nested() {}
    }
    const LIMIT: usize = 3;
}

pub trait Draw {
    type Output;
    fn draw(&self);
    fn size(&self) -> usize {
        0
    }
}

impl Draw for Point {
    type Output = ();
    fn draw(&self) {}
}

pub fn free(a: i32,
    b: i32) -> i32 { a + b }
static GLOBAL: u8 = 0;
type Alias = Vec<u8>;
union Bits { a: u8 }
";

// Given: a file holding every declaration kind
// When: outlining it
// Then: each declaration has its kind, 1-based inclusive range and enclosing parent line
#[tokio::test]
async fn outline_lists_declarations_with_ranges_and_parents() {
    let dir = tree(&[("lib.rs", OUTLINE)]);

    let result = run(&dir.path().join("lib.rs"), None).await;

    assert_eq!(
        rows(&result),
        vec![
            row("lib.rs", "struct", Some("Point"), 6, 8, None),
            row("lib.rs", "enum", Some("Shape"), 10, 10, None),
            row("lib.rs", "mod", Some("inner"), 12, 17, None),
            row("lib.rs", "fn", Some("helper"), 13, 15, Some(12)),
            row("lib.rs", "const", Some("LIMIT"), 16, 16, Some(12)),
            row("lib.rs", "trait", Some("Draw"), 19, 25, None),
            row("lib.rs", "type", Some("Output"), 20, 20, Some(19)),
            row("lib.rs", "method", Some("draw"), 21, 21, Some(19)),
            row("lib.rs", "method", Some("size"), 22, 24, Some(19)),
            row("lib.rs", "impl", None, 27, 30, None),
            row("lib.rs", "type", Some("Output"), 28, 28, Some(27)),
            row("lib.rs", "method", Some("draw"), 29, 29, Some(27)),
            row("lib.rs", "fn", Some("free"), 32, 33, None),
            row("lib.rs", "static", Some("GLOBAL"), 34, 34, None),
            row("lib.rs", "type", Some("Alias"), 35, 35, None),
            row("lib.rs", "union", Some("Bits"), 36, 36, None),
        ]
    );
    assert_eq!(result["complete"], true);
    assert_eq!(result["scanned_files"], 1);
}

// Given: two same-named methods in different impls, a raw identifier and Unicode names
// When: searching by name
// Then: every exact, case-sensitive match is listed and no impl matches a name
#[tokio::test]
async fn name_search_is_exact_case_sensitive_and_ignores_raw_prefix() {
    let source = "\
struct A; struct B;
impl A { fn run(&self) {} }
impl B { fn run(&self) {} }
fn Run() {}
fn r#type() {}
struct 名前;
";
    let dir = tree(&[("a.rs", source)]);
    let file = dir.path().join("a.rs");

    let run_matches = rows(&run(&file, Some("run")).await);
    let raw_matches = rows(&run(&file, Some("type")).await);
    let raw_query = rows(&run(&file, Some("r#type")).await);
    let unicode = rows(&run(&file, Some("名前")).await);
    let none = run(&file, Some("rea")).await;

    assert_eq!(
        run_matches,
        vec![
            row("a.rs", "method", Some("run"), 2, 2, Some(2)),
            row("a.rs", "method", Some("run"), 3, 3, Some(3)),
        ]
    );
    assert_eq!(
        raw_matches,
        vec![row("a.rs", "fn", Some("r#type"), 5, 5, None)]
    );
    assert_eq!(raw_query, raw_matches);
    assert_eq!(
        unicode,
        vec![row("a.rs", "struct", Some("名前"), 6, 6, None)]
    );
    assert!(rows(&none).is_empty());
    assert_eq!(none["complete"], true);
}

// Given: definitions that only look like declarations (comments, strings, macros, bodies)
// When: searching for them
// Then: nothing is found
#[tokio::test]
async fn lookalike_text_is_not_a_declaration() {
    let source = "\
// fn commented() {}
/* struct Block; */
const TEXT: &str = \"fn quoted() {}\";
macro_rules! make { () => { fn from_macro() {} }; }
make!();
fn outer() { fn inner() {} struct Local; }
";
    let dir = tree(&[("a.rs", source)]);
    let file = dir.path().join("a.rs");

    for name in [
        "commented",
        "Block",
        "quoted",
        "from_macro",
        "inner",
        "Local",
    ] {
        assert!(rows(&run(&file, Some(name)).await).is_empty(), "{name}");
    }
    assert_eq!(rows(&run(&file, Some("outer")).await).len(), 1);
}

// Given: CRLF line endings and several declarations on one line
// When: outlining
// Then: lines are counted per line break and each declaration keeps its own range
#[tokio::test]
async fn crlf_and_same_line_declarations_keep_their_lines() {
    let source = "fn a() {} fn b() {}\r\nstruct C {\r\n    x: u8,\r\n}\r\nfn d() {}\r\n";
    let dir = tree(&[("a.rs", source)]);

    let result = run(&dir.path().join("a.rs"), None).await;

    assert_eq!(
        rows(&result),
        vec![
            row("a.rs", "fn", Some("a"), 1, 1, None),
            row("a.rs", "fn", Some("b"), 1, 1, None),
            row("a.rs", "struct", Some("C"), 2, 4, None),
            row("a.rs", "fn", Some("d"), 5, 5, None),
        ]
    );
}

// Given: a broken declaration between healthy ones
// When: outlining
// Then: the healthy siblings are listed with their lines, the broken one is not,
//       and the recovered file is counted without making the result incomplete
#[tokio::test]
async fn a_syntax_error_drops_only_the_broken_declaration() {
    let source = "fn good() {}\nfn broken( {\nfn also_good() {}\n";
    let dir = tree(&[("a.rs", source)]);

    let result = run(&dir.path().join("a.rs"), None).await;

    let names: Vec<_> = rows(&result).into_iter().map(|row| row.2).collect();
    assert!(names.contains(&Some("good".to_owned())), "{names:?}");
    assert!(!names.contains(&Some("broken".to_owned())), "{names:?}");
    assert_eq!(result["syntax_error_files"], 1);
    assert_eq!(result["skipped_files"], 0);
    assert_eq!(result["complete"], true);
}

// Given: a pattern field with an attribute, which the grammar cannot parse
// When: outlining the file
// Then: the rest of the file is listed and the file is counted as a syntax error
#[tokio::test]
async fn an_attribute_on_a_pattern_field_leaves_other_declarations_available() {
    let source = "\
struct Frame { a: u8 }
fn takes(frame: Frame) {
    let Frame {
        #[cfg(test)]
        a,
        ..
    } = frame;
}
fn after() {}
";
    let dir = tree(&[("a.rs", source)]);

    let result = run(&dir.path().join("a.rs"), None).await;

    let names: Vec<_> = rows(&result).into_iter().filter_map(|row| row.2).collect();
    assert!(names.contains(&"Frame".to_owned()) && names.contains(&"after".to_owned()));
    assert_eq!(result["syntax_error_files"], 1);
    assert_eq!(result["complete"], true);
}

// Given: a tree with nested, dot, target, symlinked and non-Rust entries
// When: searching a directory
// Then: only plain .rs files are visited, listed by root-relative path in byte order
#[cfg(unix)]
#[tokio::test]
async fn directory_search_visits_plain_rust_files_in_path_order() {
    let outside = tree(&[("elsewhere.rs", "fn target_fn() {}\n")]);
    let dir = tree(&[
        ("b/mod.rs", "fn target_fn() {}\n"),
        ("a.rs", "fn target_fn() {}\n"),
        ("a/z.rs", "fn target_fn() {}\n"),
        (".hidden/x.rs", "fn target_fn() {}\n"),
        ("target/y.rs", "fn target_fn() {}\n"),
        ("docs/notes.txt", "fn target_fn() {}\n"),
        ("rs", "fn target_fn() {}\n"),
    ]);
    std::os::unix::fs::symlink(
        outside.path().join("elsewhere.rs"),
        dir.path().join("linked.rs"),
    )
    .unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("linked_dir")).unwrap();

    let result = run(dir.path(), Some("target_fn")).await;

    let paths: Vec<_> = rows(&result).into_iter().map(|row| row.0).collect();
    assert_eq!(paths, ["a.rs", "a/z.rs", "b/mod.rs"]);
    assert_eq!(result["scanned_files"], 3);
    assert_eq!(result["complete"], true);
}

// Given: the same files created in opposite orders
// When: searching both trees
// Then: the results are byte-identical
#[tokio::test]
async fn result_bytes_do_not_depend_on_creation_order() {
    let files = [
        ("one.rs", "fn same() {}\n"),
        ("sub/two.rs", "fn same() {}\nfn other() {}\n"),
        ("sub/deep/three.rs", "struct same;\n"),
        ("zed.rs", "fn same() {}\n"),
    ];
    let forward = tree(&files);
    let mut reversed = files;
    reversed.reverse();
    let backward = tree(&reversed);
    let tool = CodeSymbols::default();

    let first = raw(&tool, forward.path(), Some("same")).await.unwrap();
    let again = raw(&tool, forward.path(), Some("same")).await.unwrap();
    let second = raw(&tool, backward.path(), Some("same")).await.unwrap();

    assert_eq!(first, again);
    assert_eq!(first, second);
}

// Given: same-named files and declarations in different directories
// When: following each result with `read` as the path property describes
// Then: the lines read hold that declaration
#[tokio::test]
async fn each_result_can_be_read_as_the_path_description_says() {
    let dir = tree(&[
        ("x/lib.rs", "// x\nfn pick() {\n    let x = 1;\n}\n"),
        ("y/lib.rs", "fn pick() {}\n// y\n"),
    ]);
    let result = run(dir.path(), Some("pick")).await;
    let items = result["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);

    let mut bodies = Vec::new();
    for item in items {
        let joined = dir.path().join(item["path"].as_str().unwrap());
        let start = item["start"].as_u64().unwrap();
        let end = item["end"].as_u64().unwrap();
        let read = crate::tools::Read
            .execute(json!({ "path": joined, "offset": start, "limit": end - start + 1 }))
            .await
            .unwrap();
        bodies.push(read.content);
    }

    assert!(
        bodies[0].starts_with("fn pick() {\n    let x = 1;\n}"),
        "{bodies:?}"
    );
    assert!(bodies[1].starts_with("fn pick() {}\n"), "{bodies:?}");
    assert!(!bodies[1].contains("// y"), "{bodies:?}");

    let single = dir.path().join("x/lib.rs");
    let outline = run(&single, None).await;
    assert_eq!(
        rows(&outline),
        vec![row("lib.rs", "fn", Some("pick"), 2, 4, None)]
    );
}

// Given: matches exactly at, then beyond, the item limit
// When: searching
// Then: only the second result reports `items`
#[tokio::test]
async fn item_limit_is_reported_only_when_an_item_is_left_out() {
    let dir = tree(&[("a.rs", "fn m() {}\nfn m() {}\nfn m() {}\n")]);
    let limits = Limits {
        items: 3,
        ..Limits::default()
    };

    let exact = run_with(limits, dir.path(), "m").await;
    let over = run_with(Limits { items: 2, ..limits }, dir.path(), "m").await;

    assert_eq!(exact["items"].as_array().unwrap().len(), 3);
    assert_eq!(exact["complete"], true);
    assert!(hits(&exact).is_empty());
    assert_eq!(over["items"].as_array().unwrap().len(), 2);
    assert_eq!(hits(&over), ["items"]);
    assert_eq!(over["complete"], false);
}

// Given: a result that fits the byte limit exactly
// When: lowering the limit by one byte, or below the first item
// Then: whole items are dropped, `bytes` is reported and the limit holds
#[tokio::test]
async fn byte_limit_drops_whole_items_and_holds() {
    let dir = tree(&[("a.rs", "fn m() {}\nfn m() {}\nfn m() {}\n")]);
    let full = raw(&CodeSymbols::default(), dir.path(), Some("m"))
        .await
        .unwrap();

    let exact = run_with(
        Limits {
            bytes: full.len(),
            ..Limits::default()
        },
        dir.path(),
        "m",
    )
    .await;
    let one_less_content = raw(
        &CodeSymbols::with_limits(Limits {
            bytes: full.len() - 1,
            ..Limits::default()
        }),
        dir.path(),
        Some("m"),
    )
    .await
    .unwrap();
    let one_less: Value = serde_json::from_str(&one_less_content).unwrap();
    let nothing = run_with(
        Limits {
            bytes: 150,
            ..Limits::default()
        },
        dir.path(),
        "m",
    )
    .await;

    assert_eq!(exact["items"].as_array().unwrap().len(), 3);
    assert!(hits(&exact).is_empty());
    assert_eq!(one_less["items"].as_array().unwrap().len(), 2);
    assert_eq!(hits(&one_less), ["bytes"]);
    assert!(one_less_content.len() < full.len());
    assert!(nothing["items"].as_array().unwrap().is_empty());
    assert_eq!(hits(&nothing), ["bytes"]);
    assert_eq!(nothing["complete"], false);
}

// Given: a file above the per-file limit between two small ones
// When: searching the directory
// Then: it is skipped and counted, the others are searched, and the result is incomplete
#[tokio::test]
async fn oversized_file_is_skipped_and_reported() {
    let big = format!("fn m() {{}}\n// {}\n", "x".repeat(200));
    let dir = tree(&[
        ("a.rs", "fn m() {}\n"),
        ("b.rs", &big),
        ("c.rs", "fn m() {}\n"),
    ]);
    let limits = Limits {
        file_bytes: 100,
        ..Limits::default()
    };

    let result = run_with(limits, dir.path(), "m").await;
    let at_limit = run_with(
        Limits {
            file_bytes: big.len() as u64,
            ..Limits::default()
        },
        dir.path(),
        "m",
    )
    .await;

    let paths: Vec<_> = rows(&result).into_iter().map(|row| row.0).collect();
    assert_eq!(paths, ["a.rs", "c.rs"]);
    assert_eq!(hits(&result), ["file_bytes"]);
    assert_eq!(result["skipped_files"], 1);
    assert_eq!(result["scanned_files"], 2);
    assert_eq!(result["complete"], false);
    assert_eq!(at_limit["skipped_files"], 0);
    assert_eq!(at_limit["complete"], true);
}

// Given: a scan budget that holds the first file only
// When: searching the directory
// Then: the sorted prefix is searched, the rest is not, and `scan_bytes` is reported
#[tokio::test]
async fn scan_budget_stops_at_the_first_file_that_does_not_fit() {
    let dir = tree(&[
        ("a.rs", "fn m() {}\n"),
        ("b.rs", "fn m() {}\n"),
        ("c.rs", "fn m() {}\n"),
    ]);
    let size = "fn m() {}\n".len() as u64;

    let tight = run_with(
        Limits {
            scan_bytes: size,
            ..Limits::default()
        },
        dir.path(),
        "m",
    )
    .await;
    let enough = run_with(
        Limits {
            scan_bytes: size * 3,
            ..Limits::default()
        },
        dir.path(),
        "m",
    )
    .await;

    assert_eq!(rows(&tight).len(), 1);
    assert_eq!(hits(&tight), ["scan_bytes"]);
    assert_eq!(tight["scanned_files"], 1);
    assert_eq!(tight["skipped_files"], 0);
    assert_eq!(tight["complete"], false);
    assert_eq!(rows(&enough).len(), 3);
    assert!(hits(&enough).is_empty());
}

// Given: a tree of exactly, then one more than, the entry limit
// When: searching
// Then: the larger tree yields an empty incomplete result without scanning anything
#[tokio::test]
async fn entry_limit_stops_before_any_file_is_parsed() {
    let dir = tree(&[("a.rs", "fn m() {}\n"), ("sub/b.rs", "fn m() {}\n")]);
    // a.rs, sub, sub/b.rs
    let exact = run_with(
        Limits {
            entries: 3,
            ..Limits::default()
        },
        dir.path(),
        "m",
    )
    .await;
    let over = run_with(
        Limits {
            entries: 2,
            ..Limits::default()
        },
        dir.path(),
        "m",
    )
    .await;

    assert_eq!(rows(&exact).len(), 2);
    assert!(hits(&exact).is_empty());
    assert!(rows(&over).is_empty());
    assert_eq!(hits(&over), ["entries"]);
    assert_eq!(over["scanned_files"], 0);
    assert_eq!(over["skipped_files"], 0);
    assert_eq!(over["syntax_error_files"], 0);
    assert_eq!(over["complete"], false);
}

// Given: an oversized file and a byte limit that holds one item only
// When: searching
// Then: both reasons are reported once, in the fixed order
#[tokio::test]
async fn several_limits_are_reported_in_a_fixed_order() {
    let dir = tree(&[
        ("b.rs", "fn m() {}\nfn m() {}\n"),
        ("a.rs", &"// pad\n".repeat(40)),
    ]);
    let probe = run_with(Limits::default(), dir.path(), "m").await;
    let one_item = serde_json::to_string(&json!({
        "complete": false,
        "items": [probe["items"][0].clone()],
        "limits_hit": ["bytes", "file_bytes"],
        "scanned_files": 1,
        "skipped_files": 1,
        "syntax_error_files": 0,
    }))
    .unwrap()
    .len();

    let result = run_with(
        Limits {
            bytes: one_item,
            file_bytes: 100,
            ..Limits::default()
        },
        dir.path(),
        "m",
    )
    .await;

    assert_eq!(rows(&result).len(), 1);
    assert_eq!(hits(&result), ["bytes", "file_bytes"]);
}

// Given: a listed file that is not UTF-8
// When: searching the directory, and when naming that file
// Then: the directory search skips and counts it, while the named file is an error
#[tokio::test]
async fn invalid_utf8_is_skipped_in_a_directory_and_an_error_when_named() {
    let dir = tree(&[("a.rs", "fn m() {}\n")]);
    std::fs::write(dir.path().join("bad.rs"), [0xff, 0xfe, b'f']).unwrap();

    let result = run(dir.path(), Some("m")).await;
    let named = raw(&CodeSymbols::default(), &dir.path().join("bad.rs"), None).await;

    assert_eq!(result["skipped_files"], 1);
    assert_eq!(result["scanned_files"], 1);
    assert_eq!(result["complete"], false);
    assert!(hits(&result).is_empty());
    assert!(matches!(named, Err(ToolError::Io { .. })), "{named:?}");
}

// Given: invalid requests
// When: executing
// Then: each is an error that says what to fix, never an empty success
#[tokio::test]
async fn invalid_requests_are_errors() {
    let dir = tree(&[("a.rs", "fn m() {}\n"), ("notes.txt", "x")]);
    let tool = CodeSymbols::default();

    let directory_outline = raw(&tool, dir.path(), None).await;
    let not_rust = raw(&tool, &dir.path().join("notes.txt"), None).await;
    let missing = raw(&tool, &dir.path().join("none.rs"), None).await;
    let empty_path = tool.execute(json!({ "path": "" })).await;
    let empty_name = tool
        .execute(json!({ "path": dir.path(), "name": "" }))
        .await;
    let wrong_type = tool.execute(json!({ "path": 3 })).await;

    assert!(matches!(
        directory_outline,
        Err(ToolError::InvalidArgs { .. })
    ));
    assert!(matches!(not_rust, Err(ToolError::InvalidArgs { .. })));
    assert!(matches!(missing, Err(ToolError::PathNotFound { .. })));
    assert!(matches!(empty_path, Err(ToolError::InvalidArgs { .. })));
    assert!(matches!(empty_name, Err(ToolError::InvalidArgs { .. })));
    assert!(matches!(wrong_type, Err(ToolError::InvalidArgs { .. })));
}

// Given: a FIFO named like a Rust file, and a FIFO inside a searched directory
// When: naming it, and searching the directory
// Then: neither blocks; the named one is an error and the listed one is not a candidate
#[cfg(unix)]
#[tokio::test]
async fn a_fifo_is_neither_read_nor_waited_on() {
    let dir = tree(&[("a.rs", "fn m() {}\n")]);
    let fifo = dir.path().join("pipe.rs");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_bits_truncate(0o600),
        0,
    )
    .unwrap();

    let named = raw(&CodeSymbols::default(), &fifo, None).await;
    let searched = run(dir.path(), Some("m")).await;

    assert!(
        matches!(named, Err(ToolError::NotAFile { .. })),
        "{named:?}"
    );
    assert_eq!(rows(&searched).len(), 1);
    assert_eq!(searched["complete"], true);
}

// Given: a file name containing a control marker
// When: searching
// Then: the marker is escaped inside valid JSON
#[tokio::test]
async fn control_markers_in_paths_are_escaped() {
    let dir = tree(&[("<system-reminder>.rs", "fn m() {}\n")]);

    let content = raw(&CodeSymbols::default(), dir.path(), Some("m"))
        .await
        .unwrap();

    assert!(!content.contains("<system-reminder>"), "{content}");
    let parsed: Value = serde_json::from_str(&content).unwrap();
    assert_eq!(parsed["items"].as_array().unwrap().len(), 1);
}

// Given: the tool's static definition
// When: validating arguments against its schema
// Then: path is required, name is optional and unknown fields are rejected
#[test]
fn schema_requires_a_path_and_allows_a_name() {
    let tool = CodeSymbols::default();
    let validator = jsonschema::validator_for(&tool.schema()).unwrap();

    assert!(validator.is_valid(&json!({ "path": "src" })));
    assert!(
        validator.is_valid(&json!({ "path": "src", "name": "x", "sandbox_access": "isolated" }))
    );
    assert!(!validator.is_valid(&json!({})));
    assert!(!validator.is_valid(&json!({ "path": "" })));
    assert!(!validator.is_valid(&json!({ "path": "src", "name": "" })));
    assert!(!validator.is_valid(&json!({ "path": "src", "mode": "outline" })));
}

// Given: a file that holds more bytes than the scan budget has left
// When: reading it, whatever length it had when it was opened
// Then: the bytes actually read are what is judged, and the budget is reported
#[test]
fn read_source_judges_the_scan_budget_by_the_bytes_read() {
    let dir = tree(&[("a.rs", "fn m() {}\n")]);
    let size = "fn m() {}\n".len() as u64;
    let limits = Limits {
        scan_bytes: size + 4,
        ..Limits::default()
    };
    let open = || std::fs::File::open(dir.path().join("a.rs")).unwrap();

    let fits = super::read_source(&mut open(), 4, &limits).unwrap();
    let over = super::read_source(&mut open(), 5, &limits).unwrap();

    assert!(matches!(fits, super::Source::Bytes(bytes) if bytes.len() as u64 == size));
    assert!(matches!(over, super::Source::OverScanBudget));
}

// Given: a listed file that is not UTF-8, then a file that fills the scan budget
// When: searching the directory
// Then: the skipped file used none of the budget, so the second file is still searched
#[tokio::test]
async fn a_skipped_invalid_utf8_file_does_not_use_the_scan_budget() {
    let dir = tree(&[("b.rs", "fn m() {}\n")]);
    std::fs::write(dir.path().join("a.rs"), [0xff, 0xfe, 0xfd, 0xfc]).unwrap();

    let result = run_with(
        Limits {
            scan_bytes: "fn m() {}\n".len() as u64,
            ..Limits::default()
        },
        dir.path(),
        "m",
    )
    .await;

    assert_eq!(rows(&result).len(), 1);
    assert_eq!(result["skipped_files"], 1);
    assert_eq!(result["scanned_files"], 1);
    assert!(hits(&result).is_empty());
}

// Given: a result that exactly fits the byte limit until a secret in it is redacted
// When: searching with a redactor whose marker is longer than the secret
// Then: whole items are dropped so the redacted result fits, and `bytes` is reported
#[test]
fn byte_limit_holds_after_redaction_makes_the_result_longer() {
    let dir = tree(&[(
        "a.rs",
        "fn s3cr3tzz() {}\nfn s3cr3tzz() {}\nfn s3cr3tzz() {}\nfn s3cr3tzz() {}\n",
    )]);
    let request = super::Request {
        path: dir.path().join("a.rs"),
        name: None,
    };
    let plain = SecretRedactor::with_known_values([]);
    let secret = SecretRedactor::with_known_values(["s3cr3tzz".to_owned()]);
    let full = search_unrestricted(&request, &Limits::default(), &plain).unwrap();
    let limits = Limits {
        bytes: full.render().len(),
        ..Limits::default()
    };

    let unredacted = search_unrestricted(&request, &limits, &plain).unwrap();
    let report = search_unrestricted(&request, &limits, &secret).unwrap();
    let delivered = ToolResult::success(report.render())
        .with_structured_content(true)
        .redacted_for_agent_with(&secret)
        .content;

    assert_eq!(unredacted.items.len(), 4);
    assert!(unredacted.hits.is_empty());
    assert!(delivered.contains("[REDACTED:"), "{delivered}");
    assert!(delivered.len() <= limits.bytes, "{}", delivered.len());
    assert!(!report.items.is_empty() && report.items.len() < 4);
    assert!(report.hits.contains(&super::LimitHit::Bytes));
}

fn search_unrestricted(
    request: &super::Request,
    limits: &Limits,
    redactor: &SecretRedactor,
) -> Result<super::Report, ToolError> {
    let root = super::open_root(&FileScope::Unrestricted, &request.path)?;
    super::search(request, root, limits, redactor)
}
