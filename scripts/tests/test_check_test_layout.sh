#!/usr/bin/env bash
# Fixture tests of scripts/check-test-layout.py: each case starts from a small
# crate that passes and breaks one rule.
set -euo pipefail
cd "$(dirname "$0")/../.."
checker="$PWD/scripts/check-test-layout.py"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
root="$work/repo"
crate="$root/crates/demo"
failures=0

reset_fixture() {
  rm -rf "$root"
  mkdir -p "$root/scripts" "$crate/tests/a_suite/nested" "$crate/tests/common" "$root/crates/other/tests"
  cat > "$root/scripts/test-layout.txt" <<'EOF'
# fixture
demo suite a_suite
demo standalone alone global-tracing
EOF
  cat > "$crate/Cargo.toml" <<'EOF'
[package]
name = "demo"
autotests = false

[[test]]
name = "a_suite"
path = "tests/a_suite/main.rs"

[[test]]
name = "alone"
path = "tests/alone.rs"
EOF
  cat > "$crate/tests/a_suite/main.rs" <<'EOF'
//! mod not_a_module;
#[path = "../common/mod.rs"]
mod common;

mod first;
mod nested;
EOF
  touch "$crate/tests/a_suite/first.rs" "$crate/tests/a_suite/nested/mod.rs" \
    "$crate/tests/common/mod.rs" "$crate/tests/alone.rs" \
    "$root/crates/other/tests/unlisted.rs"
}

# check <ok|fail> <name> [expected message...]
check() {
  local want=$1 name=$2 status=0 message
  shift 2
  python3 "$checker" --root "$root" > "$work/out" 2>&1 || status=$?
  if [[ "$want" == ok && $status -ne 0 ]] || [[ "$want" == fail && $status -ne 1 ]]; then
    echo "FAIL: $name: expected $want, exit status $status" >&2
    sed 's/^/  /' "$work/out" >&2
    failures=$((failures + 1))
    return
  fi
  for message in "$@"; do
    if ! grep -qF -- "$message" "$work/out"; then
      echo "FAIL: $name: missing message: $message" >&2
      sed 's/^/  /' "$work/out" >&2
      failures=$((failures + 1))
    fi
  done
}

reset_fixture
check ok "baseline, with a #[path] helper, a directory module and an unlisted crate"

reset_fixture
sed -i '/^autotests/d' "$crate/Cargo.toml"
check fail "autotests removed" "L1:"

reset_fixture
touch "$crate/tests/extra.rs"
printf '\n[[test]]\nname = "extra"\npath = "tests/extra.rs"\n' >> "$crate/Cargo.toml"
check fail "a target that is not listed" "L2: [[test]] extra is not listed"

reset_fixture
echo "demo standalone ghost pinned" >> "$root/scripts/test-layout.txt"
check fail "a listed target that does not exist" "L2: ghost is listed"

reset_fixture
touch "$crate/tests/zz.rs"
check fail "a new file directly under tests" "L3: tests/zz.rs"

reset_fixture
mkdir "$crate/tests/zz"
touch "$crate/tests/zz/main.rs"
check fail "an unregistered tests/zz/main.rs" "L3: tests/zz/main.rs"

reset_fixture
touch "$crate/tests/a_suite/second.rs"
check fail "an unregistered file in a suite" "L4: tests/a_suite/second.rs"

reset_fixture
printf '#[path = "b.rs"]\nmod b;\n' > "$crate/tests/a_suite/a.rs"
touch "$crate/tests/a_suite/b.rs"
check fail "a file referenced only from an unregistered file" \
  "L4: tests/a_suite/a.rs" "L4: tests/a_suite/b.rs"

reset_fixture
echo "mod missing;" >> "$crate/tests/a_suite/main.rs"
check fail "a module without a file" 'L4: tests/a_suite/main.rs declares `mod missing;`'

reset_fixture
sed -i 's|^path = "tests/a_suite/main.rs"$|&\nharness = false|' "$crate/Cargo.toml"
check fail "a suite without the harness" "L2: suite a_suite must use the libtest harness"

reset_fixture
mkdir "$crate/tests/alone"
mv "$crate/tests/alone.rs" "$crate/tests/alone/main.rs"
sed -i 's|^path = "tests/alone.rs"$|path = "tests/alone/main.rs"|' "$crate/Cargo.toml"
check ok "a standalone target in its own directory"

reset_fixture
mkdir "$crate/src"
mv "$crate/tests/alone.rs" "$crate/src/alone.rs"
sed -i 's|^path = "tests/alone.rs"$|path = "src/alone.rs"|' "$crate/Cargo.toml"
check ok "a standalone target under src"
rm "$crate/src/alone.rs"
check fail "a standalone target under src without its file" "L2: src/alone.rs does not exist"

reset_fixture
sed -i 's|^path = "tests/alone.rs"$|path = "tests/common/mod.rs"|' "$crate/Cargo.toml"
check fail "a standalone target at another path" "L2: [[test]] alone must set path" "L3: tests/alone.rs"

reset_fixture
mkdir "$crate/src"
mv "$crate/tests/a_suite/main.rs" "$crate/src/a_suite.rs"
sed -i 's|^path = "tests/a_suite/main.rs"$|path = "src/a_suite.rs"|' "$crate/Cargo.toml"
check fail "a suite under src" "L2: [[test]] a_suite must set path"

if ((failures > 0)); then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "check-test-layout tests: ok"
