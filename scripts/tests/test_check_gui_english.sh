#!/usr/bin/env bash
set -euo pipefail

check=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)/check-gui-english.sh
root=$(mktemp -d)
trap 'rm -r -- "$root"' EXIT
src=$root/crates/gui/src
mkdir -p "$src"/{model,pane/tests/nested,pane/shell_tests}

cat > "$src/pane/main.rs" <<'RUST'
//! Outside: 日本語 "quoted"
/* A nested /* comment: "こんにちは" */ with full-width punctuation: 「」 */
const NORMAL: &str = "‹ café… \"quote\" \\u{3042}"; // 日本語
const RAW: &str = r##"Icons: 🗨, and an inner closing sequence: \"#"##;
const QUOTE: char = '"';
fn identity<'a>(x: &'a str) -> &'a str { x }
#[cfg(test)]
mod inline {
    const IME: &str = r#"漢字"#;
}
#[cfg(test)] mod tests;
#[cfg(all(test, target_os = "linux"))]
#[allow(dead_code)]
pub(crate) fn fixture() -> &'static str { "かな" }
#[cfg(test)]
const FIXTURE: &str = { "テスト" };
#[cfg(test)]
fn const_generic() -> std::array::IntoIter<u8, { "テスト".len() }> { panic!("テスト") }
#[cfg(test)]
thread_local! { static IME: &str = "にほんご"; }
const NEXT: &str = "After the test items";
RUST
for path in tests.rs ime_tests.rs tests/nested/ime.rs shell_tests/ime.rs; do
  printf 'const IME: &str = "にほんご";\n' > "$src/pane/$path"
done
printf 'const RULE: &str = "翻訳表";\n' > "$src/model/failure_text.rs"
"$check" "$root"

expect_failure() {
  local diagnostic=$1
  local output
  if output=$("$check" "$root" 2>&1); then
    echo "expected failure: $diagnostic" >&2
    return 1
  fi
  if ! grep -Fq -- "$diagnostic" <<<"$output"; then
    printf 'expected diagnostic %s, got:\n%s\n' "$diagnostic" "$output" >&2
    return 1
  fi
}

bad_source() {
  local line=$1
  local file=${2:-pane/bad.rs}
  cat > "$src/$file"
  expect_failure "crates/gui/src/$file:$line: Japanese text in GUI string literal"
  rm -- "$src/$file"
}

bad_source 1 <<'RUST'
const TITLE: &str = "こんにちは";
RUST
bad_source 2 <<'RUST'
// The location is the start of the literal, not of the Japanese characters.
const TITLE: &str = r##"English and a false terminator: "#
    こんにちは"##;
RUST
bad_source 1 <<'RUST'
const TITLE: &str = "English
    こんにちは";
RUST
bad_source 1 <<'RUST'
fn show() { ui.set_label(format!("会話 {}", 1)); }
RUST
bad_source 3 <<'RUST'
#[cfg(test)]
mod inline { const FIXTURE: &str = "テスト"; }
const TITLE: &str = "本番";
RUST
bad_source 2 <<'RUST'
#[cfg(test)] mod tests;
const TITLE: &str = "本番";
RUST
bad_source 2 <<'RUST'
#[cfg(not(test))]
const TITLE: &str = "本番";
RUST
bad_source 2 <<'RUST'
#[cfg(any(test, target_os = "linux"))]
const TITLE: &str = "本番";
RUST
bad_source 1 <<'RUST'
fn show() { ui.set_label(format!("{}", '"'), "日本語"); }
RUST
bad_source 5 <<'RUST'
#[cfg(test)]
fn fixture() {
    assert_eq!("テスト", if true { "テスト" } else { "同じ" });
}
const TITLE: &str = "本番";
RUST
bad_source 3 <<'RUST'
#[cfg(all(test, target_os = "linux"))]
const FIXTURE: &str = { "テスト" };
const TITLE: &str = "本番";
RUST
bad_source 1 pane/failure_text.rs <<'RUST'
const TITLE: &str = "本番";
RUST
bad_source 1 model/display.rs <<'RUST'
const TITLE: &str = "本番";
RUST
bad_source 1 pane/testing.rs <<'RUST'
const TITLE: &str = "本番";
RUST
bad_source 1 <<'RUST'
const TITLE: &str = "\u{30ab}";
RUST
bad_source 1 <<'RUST'
const TITLE: &str = "｡";
RUST

# A quoted token cannot consume the rest of a malformed file and return success.
printf 'const TITLE: &str = r#"unterminated\n' > "$src/bad.rs"
expect_failure 'crates/gui/src/bad.rs:1: unterminated raw string'
printf 'fn bad() { /* open\n' > "$src/bad.rs"
expect_failure 'crates/gui/src/bad.rs:1: unterminated block comment'
printf 'const TITLE: &str = "\377";\n' > "$src/bad.rs"
expect_failure 'crates/gui/src/bad.rs: invalid UTF-8'
rm -- "$src/bad.rs"
ln -s "$root/not-a-file" "$src/bad.rs"
expect_failure 'crates/gui/src/bad.rs:'
mv -- "$src" "$root/missing-src"
expect_failure 'crates/gui/src: GUI source directory not found'

echo 'GUI English guard fixtures passed'
