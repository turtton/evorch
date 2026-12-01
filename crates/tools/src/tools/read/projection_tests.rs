use super::*;
use crate::tools::projection_test::with_known_value;
use serde_json::json;

async fn execute(args: serde_json::Value) -> ToolResult {
    Read.execute(args)
        .await
        .unwrap_or_else(|_| panic!("read did not succeed"))
}

fn range_body(shown: &ToolResult) -> &str {
    shown
        .content
        .split_once("\n\n[Output truncated")
        .expect("truncation notice")
        .0
}

struct CountedRead<R> {
    source: R,
    max_chunk: usize,
    calls: usize,
    eof_calls: usize,
    fetched: usize,
}

impl<R> CountedRead<R> {
    fn new(source: R, max_chunk: usize) -> Self {
        Self {
            source,
            max_chunk,
            calls: 0,
            eof_calls: 0,
            fetched: 0,
        }
    }
}

impl<R: IoRead> IoRead for CountedRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.calls += 1;
        let max_len = buf.len().min(self.max_chunk);
        let n = self.source.read(&mut buf[..max_len])?;
        self.eof_calls += usize::from(n == 0);
        self.fetched += n;
        Ok(n)
    }
}

fn window_io<'a>(
    input: &'a [u8],
    offset: usize,
    max_chunk: usize,
    read_window: impl FnOnce(BufReader<&mut CountedRead<&'a [u8]>>) -> Vec<u8>,
) -> (Vec<u8>, usize, usize) {
    let mut source = CountedRead::new(input, max_chunk);
    let mut buffered = BufReader::new(&mut source);
    if offset != 0 {
        skip_line_bytes(
            &mut buffered,
            offset as u64,
            &mut crate::output_context::Context::new(4),
        )
        .unwrap_or_else(|_| panic!("skip failed"));
    }
    let bytes = read_window(buffered);
    (bytes, source.calls, source.fetched)
}

fn base_window_bytes<R: IoRead>(reader: BufReader<&mut CountedRead<R>>) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(MAX_READ_BYTES + 4);
    reader
        .take((MAX_READ_BYTES + 4) as u64)
        .read_to_end(&mut bytes)
        .unwrap_or_else(|_| panic!("base window read failed"));
    bytes
}

#[test]
fn expanded_lookahead_does_not_add_underlying_reads() {
    let input = vec![b'x'; 64 * 1024];
    for offset in [0, 1, 8191] {
        let (base, base_calls, _) = window_io(&input, offset, usize::MAX, base_window_bytes);
        let (window, calls, _) = window_io(&input, offset, usize::MAX, |reader| {
            read_window_bytes(reader, 32).unwrap_or_else(|_| panic!("window read failed"))
        });
        assert!(calls <= base_calls, "lookahead added an underlying read");
        assert!(
            window.starts_with(&base) && window.len() == MAX_READ_BYTES + 4 + 32,
            "read did not preserve the base window with the requested lookahead"
        );
    }
}

#[test]
fn expanded_lookahead_caps_bytes_fetched_from_the_underlying_reader() {
    let input = vec![b'x'; 64 * 1024];
    let max_credential_len = 8193;
    let cap = MAX_READ_BYTES + 4 + max_credential_len;
    for offset in [0, 1, 8191] {
        let (base, base_calls, _) = window_io(&input, offset, usize::MAX, base_window_bytes);
        let (window, calls, fetched) = window_io(&input, offset, usize::MAX, |reader| {
            read_window_bytes(reader, max_credential_len)
                .unwrap_or_else(|_| panic!("window read failed"))
        });
        assert!(
            fetched <= offset + cap,
            "underlying reader exceeded the cap"
        );
        assert!(calls <= base_calls, "lookahead added an underlying read");
        assert!(
            window.starts_with(&base) && window.len() == cap,
            "expanded window did not cover the base and requested lookahead"
        );
    }
}

#[test]
fn expanded_lookahead_allows_only_one_extra_eof_probe_after_skipping_a_line() {
    fn after_first_line<R: IoRead>(source: R) -> BufReader<R> {
        let mut reader = BufReader::new(source);
        let mut left = crate::output_context::Context::new(4);
        assert!(
            skip_line(&mut reader, &mut left).unwrap_or_else(|_| panic!("skip failed")),
            "fixture had no line to skip"
        );
        reader
    }

    let dir = tempfile::tempdir().expect("fixture directory");
    let path = dir.path().join("input.txt");
    let base_limit = MAX_READ_BYTES + 4;
    let max_credential_len = 8193;
    let cap = base_limit + max_credential_len;
    let skipped = b"ordinary first line\n";
    let open = || {
        let file = std::fs::File::open(&path).unwrap_or_else(|_| panic!("open failed"));
        CountedRead::new(file, usize::MAX)
    };
    for remaining in [base_limit - 1, base_limit, cap - 1, cap, 64 * 1024] {
        let payload = vec![b'x'; remaining];
        std::fs::write(&path, [skipped.as_slice(), &payload].concat()).expect("write fixture");
        let mut base = open();
        let old = base_window_bytes(after_first_line(&mut base));
        let mut expanded = open();
        let new = read_window_bytes(after_first_line(&mut expanded), max_credential_len)
            .unwrap_or_else(|_| panic!("window read failed"));
        assert!(
            new.starts_with(&old) && new.as_slice() == &payload[..remaining.min(cap)],
            "skipping a line changed the selected window"
        );
        if (base_limit..cap).contains(&remaining) {
            assert!(expanded.calls <= base.calls + 1, "added more than one read");
            assert!(
                expanded.eof_calls <= 1
                    && expanded.calls - expanded.eof_calls <= base.calls - base.eof_calls,
                "added a data-bearing read instead of one EOF probe"
            );
        } else {
            assert!(
                expanded.calls <= base.calls,
                "lookahead added a read outside the EOF exception"
            );
        }
    }
}

#[test]
fn expanded_lookahead_reads_through_short_reads_to_cap_or_eof() {
    let base_limit = MAX_READ_BYTES + 4;
    let max_credential_len = 8193;
    let cap = base_limit + max_credential_len;
    let full_input = vec![b'x'; 64 * 1024];
    for (len, max_chunk) in [
        (0, 1024),
        (base_limit - 1, 1024),
        (base_limit, 1024),
        (base_limit + 1, 1024),
        (full_input.len(), 1024),
        (full_input.len(), base_limit),
    ] {
        let input = &full_input[..len];
        let (base, base_calls, _) = window_io(input, 0, max_chunk, base_window_bytes);
        let (window, calls, fetched) = window_io(input, 0, max_chunk, |reader| {
            read_window_bytes(reader, max_credential_len)
                .unwrap_or_else(|_| panic!("window read failed"))
        });
        assert!(
            window.starts_with(&base) && window.len() == len.min(cap),
            "short read lost bytes before the cap or EOF"
        );
        assert!(fetched <= cap, "short read exceeded the cap");
        if len < base_limit {
            assert!(
                calls <= base_calls,
                "read added an underlying call before the base window was filled"
            );
        }
    }
}

#[test]
fn read_keeps_protecting_the_byte_boundary_after_a_short_read() {
    let first = "orchard survey";
    let last = " reference station";
    let value = [first, last].concat();
    let padding = format!("{} ", "x".repeat(MAX_READ_BYTES - first.len() - 1));
    let input = [padding.as_str(), &value, " ordinary continuation"].concat();
    let source = CountedRead::new(input.as_bytes(), MAX_READ_BYTES + 4);
    let redactor = SecretRedactor::with_known_values([value]);
    let shown = read_range_from("input.txt", source, 1, 1, 0, &redactor)
        .unwrap_or_else(|_| panic!("read failed"));
    assert!(
        !range_body(&shown).contains(first) && shown.has_agent_redactions(),
        "short read left a fragment in the display"
    );
}

#[test]
fn read_projects_across_the_byte_limit_without_changing_the_cursor() {
    let first = "orchard survey";
    let last = " reference station";
    let value = [first, last].concat();
    if !crate::physical_window_tests::with_known_value(
        module_path!(),
        "read_projects_across_the_byte_limit_without_changing_the_cursor",
        &value,
    ) {
        return;
    }

    let dir = tempfile::tempdir().expect("fixture directory");
    let path = dir.path().join("input.txt");
    let name = path.to_str().expect("UTF-8 path");
    let padding = format!("{} ", "x".repeat(MAX_READ_BYTES - first.len() - 1));
    let benign = [padding.as_str(), first, " ordinary continuation"].concat();
    std::fs::write(&path, &benign).expect("write harmless sample");
    let control = read_range(name, 1, 1, 0).unwrap_or_else(|_| panic!("read failed"));
    assert!(
        range_body(&control) == &benign[..MAX_READ_BYTES] && !control.has_agent_redactions(),
        "ordinary body changed"
    );
    let detail = control.detail.as_ref().expect("read detail");
    assert!(
        detail["truncated"] == true
            && detail["next_offset"] == 1
            && detail["next_byte_offset"] == MAX_READ_BYTES,
        "ordinary truncation metadata changed"
    );

    std::fs::write(&path, [padding.as_str(), &value].concat()).expect("write protected sample");
    let protected = read_range(name, 1, 1, 0).unwrap_or_else(|_| panic!("read failed"));
    assert!(
        !range_body(&protected).contains(first) && protected.has_agent_redactions(),
        "byte-limited range did not protect the boundary"
    );
    assert!(
        protected.detail == control.detail,
        "projection changed the raw cursor"
    );
}

#[tokio::test]
async fn read_projects_at_the_line_limit() {
    let left = ["fixture", " fragment"].concat();
    let right = "continued value";
    let value = [left.as_str(), "\n", right].concat();
    let case = concat!(module_path!(), "::read_projects_at_the_line_limit");
    if !with_known_value(
        case,
        &value,
        "line limit exposed a fragment or changed its cursor",
    ) {
        return;
    }
    let dir = tempfile::tempdir().expect("fixture directory");
    let path = dir.path().join("input.txt");
    let first = format!("normal line\n{left}\n");
    std::fs::write(&path, format!("{first}{right}\nnormal continuation\n")).expect("write fixture");
    let shown = execute(json!({"path": path, "limit": 2})).await;
    assert!(
        range_body(&shown) == "normal line\n",
        "line limit exposed a fragment or included text beyond the window"
    );
    assert!(
        shown.has_agent_redactions(),
        "line projection lost its redaction fact"
    );
    let detail = shown.detail.expect("read detail");
    assert!(
        detail["bytes_returned"] == first.len(),
        "raw returned byte count changed"
    );
    assert!(
        detail["next_offset"] == 3 && detail["next_byte_offset"] == 0,
        "raw cursor changed"
    );
    let resumed = execute(json!({"path": path, "offset": detail["next_offset"], "byte_offset": detail["next_byte_offset"]})).await;
    assert!(
        !resumed.content.contains(right) && resumed.content.ends_with("normal continuation\n"),
        "raw cursor did not resume at the original position"
    );
}

#[tokio::test]
async fn read_projects_at_the_byte_limit_using_only_valid_lookahead() {
    let left = ["fixture", " fragment"].concat();
    let value = [left.as_str(), "end"].concat();
    let case = concat!(
        module_path!(),
        "::read_projects_at_the_byte_limit_using_only_valid_lookahead"
    );
    if !with_known_value(
        case,
        &value,
        "byte limit missed a match in the valid prefix of its four-byte lookahead",
    ) {
        return;
    }
    let dir = tempfile::tempdir().expect("fixture directory");
    let path = dir.path().join("input.txt");
    let pad = "x".repeat(MAX_READ_BYTES - left.len());
    let mut input = format!("{pad}{value}").into_bytes();
    input.push(0xff);
    std::fs::write(&path, input).expect("write fixture");
    let shown = execute(json!({"path": path})).await;
    assert!(
        range_body(&shown) == pad,
        "lookahead did not hide the fragment or extended the old window"
    );
    assert!(
        shown.has_agent_redactions(),
        "byte projection lost its redaction fact"
    );
    let detail = shown.detail.expect("read detail");
    assert!(
        detail["bytes_returned"] == MAX_READ_BYTES
            && detail["next_byte_offset"] == MAX_READ_BYTES
            && detail["next_offset"] == 1,
        "raw byte cursor changed"
    );

    let raw_window = format!("{pad}{left}");
    let mut separated = raw_window.as_bytes().to_vec();
    separated.extend(b"\xffend");
    std::fs::write(&path, separated).expect("write fixture with invalid boundary byte");
    let shown = execute(json!({"path": path})).await;
    assert!(
        range_body(&shown) == raw_window && !shown.has_agent_redactions(),
        "read joined bytes across invalid UTF-8"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn read_protects_only_the_display_copy_of_next_path() {
    let value = ["fixture", "\n", "\"", "quoted path.txt"].concat();
    let case = concat!(
        module_path!(),
        "::read_protects_only_the_display_copy_of_next_path"
    );
    if !with_known_value(
        case,
        &value,
        "continuation JSON contains the decoded fixture filename",
    ) {
        return;
    }
    let dir = tempfile::tempdir().expect("fixture directory");
    let path = dir.path().join(&value);
    std::fs::write(&path, "first\nsecond\n").expect("write fixture");
    let shown = execute(json!({"path": path, "limit": 1})).await;
    let (_, next) = shown
        .content
        .split_once("Continue with read(")
        .expect("continuation notice");
    let next = next
        .strip_suffix(").]")
        .expect("continuation notice suffix");
    let parsed: serde_json::Value = serde_json::from_str(next)
        .unwrap_or_else(|_| panic!("continuation arguments are not JSON"));
    assert!(
        range_body(&shown) == "first\n",
        "read did not use the actual path"
    );
    assert!(
        !parsed["path"]
            .as_str()
            .expect("display path")
            .contains(&value),
        "continuation JSON contains the decoded fixture filename"
    );
    assert!(
        parsed["offset"] == 2 && parsed["byte_offset"] == 0 && parsed["limit"] == 1,
        "display cursor changed"
    );
    assert!(
        shown.has_agent_redactions(),
        "JSON projection lost its redaction fact"
    );
    assert!(
        shown.detail.expect("read detail")["path"].as_str() == path.to_str(),
        "raw detail path changed"
    );
}

#[test]
fn read_keeps_the_old_range_and_utf8_errors() {
    let dir = tempfile::tempdir().expect("fixture directory");
    let path = dir.path().join("input.txt");
    let name = path.to_str().expect("UTF-8 path");
    for (input, limit, end) in [
        (b"one".to_vec(), 1, 3),
        (b"one\n".to_vec(), 1, 4),
        (b"one\n\xff".to_vec(), 1, 4),
        (vec![b'x'; MAX_READ_BYTES - 1], 300, MAX_READ_BYTES - 1),
        (vec![b'x'; MAX_READ_BYTES], 300, MAX_READ_BYTES),
        (vec![b'x'; MAX_READ_BYTES + 1], 300, MAX_READ_BYTES),
        (
            format!("{}界end", "x".repeat(MAX_READ_BYTES - 1)).into_bytes(),
            300,
            MAX_READ_BYTES - 1,
        ),
    ] {
        std::fs::write(&path, &input).expect("write fixture");
        let shown = read_range(name, 1, limit, 0)
            .unwrap_or_else(|_| panic!("valid selected bytes were rejected"));
        let detail = shown.detail.as_ref().expect("read detail");
        let truncated = end < input.len();
        assert!(
            detail["bytes_returned"] == end && detail["truncated"] == truncated,
            "old raw range changed"
        );
        let selected = std::str::from_utf8(&input[..end]).expect("selected UTF-8");
        let expected = if truncated {
            let next = json!({"path": path, "offset": detail["next_offset"], "byte_offset": detail["next_byte_offset"], "limit": limit});
            format!(
                "{selected}\n\n[Output truncated (range limit: {limit} lines / {MAX_READ_BYTES} bytes). Continue with read({next}).]"
            )
        } else {
            selected.to_owned()
        };
        assert!(
            shown.content == expected && !shown.has_agent_redactions(),
            "old non-secret display changed"
        );
    }
    for input in [vec![b'a', 0xff], vec![b'a', 0xe7]] {
        std::fs::write(&path, input).expect("write fixture");
        assert!(
            matches!(read_range(name, 1, 1, 0), Err(ToolError::Io { .. })),
            "old UTF-8 error was lost"
        );
    }
}
