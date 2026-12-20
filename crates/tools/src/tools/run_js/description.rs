//! The `run_js` tool description: a fixed body plus the generated declarations.

use serde_json::Value;

use super::typings;

/// Description used before a run generates its own (and in direct tool tests).
pub const BASE_DESCRIPTION: &str = "Run JavaScript (ES2023, QuickJS) that calls your tools, and return only what you print or return.";

/// Added to `shell` when `run_js` is offered.
#[cfg(unix)]
pub const SHELL_HINT: &str = " Before writing a `python3 - <<EOF`, `cat > script.py <<EOF`, `node -e`, `perl -i -pe` or `awk` script, a `for ... done` loop or `xargs sed -i` to aggregate output, read many files or change many places, use run_js instead.";
#[cfg(windows)]
pub const SHELL_HINT: &str =
    " For loops, aggregation and multi-file edits, use run_js with the file tools.";

/// Added to `edit` when `run_js` is offered.
#[cfg(unix)]
pub const EDIT_HINT: &str = " To apply the same edit in many files, use run_js with tools.edit instead of looping `sed -i` in shell.";
#[cfg(windows)]
pub const EDIT_HINT: &str = " To edit several files, use run_js with tools.edit.";

/// The examples in the description. Each is the body of a program, and the tests run them.
pub const EXAMPLES: [&str; 3] = [
    "const paths = [\"a.rs\", \"b.rs\", \"c.rs\"];\n\
const texts = await Promise.all(paths.map((p) => readText(p)));\n\
const hits = [];\n\
paths.forEach((p, i) => texts[i].split(\"\\n\").forEach((line, n) => {\n\
  if (line.includes(\"unsafe\")) hits.push(`${p}:${n + 1}: ${line.trim()}`);\n\
}));\n\
return hits.slice(0, 50).join(\"\\n\");",
    "const out = [];\n\
for (const p of [\"a.rs\", \"b.rs\", \"c.rs\"]) {\n\
  const t = await readText(p);\n\
  if (!t.includes(\"OldName\")) continue;\n\
  const r = await tools.edit({ path: p, old_string: \"OldName\", new_string: \"NewName\", replace_all: true });\n\
  out.push(p + \": \" + r.ok);\n\
}\n\
return out.join(\"\\n\");",
    #[cfg(windows)]
    "const r = await tools.shell({ command: \"dir /b /a-d *.rs\" });\n\
if (!r.ok || r.truncated) throw new Error(\"directory listing incomplete\");\n\
const files = r.text.split(/\\r?\\n/).filter(Boolean);\n\
return JSON.stringify({ rustFiles: files.length });",
    #[cfg(unix)]
    "const r = await tools.shell({ command: \"git ls-files -z '*.rs' | xargs -0 wc -l\" });\n\
if (!r.ok || r.truncated) throw new Error(\"wc failed or was cut: \" + r.text.slice(0, 200));\n\
const byDir = {};\n\
for (const l of r.text.split(\"\\n\")) {\n\
  const m = l.match(/^\\s*(\\d+) (.+)$/); // \"<lines> <path>\"; a path may contain spaces\n\
  if (!m || m[2] === \"total\") continue;\n\
  const dir = m[2].split(\"/\")[1];\n\
  byDir[dir] = (byDir[dir] || 0) + Number(m[1]);\n\
}\n\
return JSON.stringify(byDir);",
];

/// Builds the description for a run from its callable tools and the limits.
pub fn render(tools: &[(String, Value)], limits: &config::RunJsConfig) -> String {
    #[cfg(unix)]
    let survey = "To cover many files (a count, a survey), do not read them one by one: run one shell command that counts or extracts (git ls-files -z | xargs -0 wc -l, grep -c, awk) and aggregate its output here.";
    #[cfg(windows)]
    let survey = format!(
        "Use isolated cmd.exe builtins such as dir or type. Use relative paths in the private project snapshot. With write permission, a successful command can update one existing ordinary .txt, .md, .csv or .tsv project file up to 4 MiB on Transactional NTFS. For other project edits use file tools. For an allowed directory or a thread attachment directory, set cwd to its absolute path. Only that subtree and temporary per-job files will be available. Use findstr, sort and fc with literal arguments. Run a project executable with an explicit relative path like ./bin/check.exe, exact case and literal arguments. Child processes are blocked. Pipe project program, dir, type, echo or utility output through up to three findstr, sort or rg filters, for example dir /b | findstr /i txt | sort. Other external programs and network access are unavailable inside tools.shell. {}",
        crate::tools::shell::SEARCH
    );
    let seconds = limits.default_timeout_ms.div_ceil(1000);
    format!(
        "{BASE_DESCRIPTION}\n\
Use it instead of a python/node heredoc, a `for` loop or `xargs sed -i` in shell when you need to aggregate or transform output, \
read or write several files, or apply the same edit in many places. \
Do not use it for a single tool call, and do not make it a thin wrapper around shell: \
if the program would only return one long shell command's output, call shell directly.\n\
- Tool results stay out of your context unless you print or return them: print only the lines or numbers you need, never whole files or long command output.\n\
- `tools.<name>(args)` returns Promise<{{ok, text, truncated, next, detail}}>; run independent calls with Promise.all. \
A failed call resolves with ok=false and the message in text: check `.ok`. `readText(path)` returns a whole file.\n\
- {survey} \
Shell output is returned whole up to 1 MiB per command, NUL bytes included; check `.ok` and `.truncated` before parsing it.\n\
- Edits go through tools.edit / tools.write so they show as diffs. The text of edit and write is a one-line summary (`edited <path> (+N −M)`): \
check `.ok` instead of printing it. The full diff is in `detail.diff`; git_diff's text is a per-file summary and its diff is in `detail.diff` too.\n\
- truncated=true means `text` is only part of the output. With a `next`, continue with `readText(next.path)`; with next=null (for example a cut-off grep), call again with a narrower range. Never count or conclude from partial output.\n\
- ES2023 plus queueMicrotask, performance, atob/btoa, WeakRef, Set methods and Iterator helpers. Not available: fs, require, import, \
fetch, timers, TextEncoder, URL, structuredClone, Intl (localeCompare orders by code point).\n\
- A returned string is shown as is, anything else as JSON.\n\
- Calls needing approval or non-isolated shell fail here; make them as normal tool calls.\n\
- Do not put cargo, builds or tests in run_js: they hit its time limit and are cut off. Run them as normal shell calls; to parse their output in JS, have the shell command write it to a file and read that file here.\n\
- Limits: {seconds} s (timeout_ms up to {max}), {memory} MiB JS heap, {calls} tool calls (following a `next` once is free).\n\
Available tools:\n\
{declarations}\n\
Example (read several files, return only the matching lines):\n\
{first}\n\
Example (the same edit in several files):\n\
{second}\n\
Example (aggregate over all files with one shell command):\n\
{third}",
        max = limits.max_timeout_ms,
        memory = limits.memory_limit_mib,
        calls = limits.max_tool_calls,
        declarations = typings::declarations(tools),
        first = EXAMPLES[0],
        second = EXAMPLES[1],
        third = EXAMPLES[2],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tool;

    fn tools() -> Vec<(String, Value)> {
        vec![
            ("read".to_owned(), crate::tools::Read.schema()),
            ("grep".to_owned(), crate::tools::Grep::default().schema()),
        ]
    }

    #[test]
    fn description_states_the_limits_and_the_declarations() {
        let text = render(&tools(), &config::RunJsConfig::default());
        assert!(text.starts_with(BASE_DESCRIPTION));
        assert!(text.contains("Limits: 30 s (timeout_ms up to 300000), 64 MiB JS heap, 1000 tool calls (following a `next` once is free)."));
        assert!(text.contains("grep(args: { path: string; pattern: string })"));
        assert!(text.contains("Do not put cargo, builds or tests in run_js"));
        assert!(text.contains("write it to a file and read that file here"));
        assert!(text.contains("readText(next.path)"));
        assert!(text.contains("next=null"));
        assert!(text.contains("structuredClone"));
    }

    #[test]
    fn description_steers_shell_scripts_here_and_shows_both_examples() {
        let text = render(&tools(), &config::RunJsConfig::default());
        assert!(text.contains("instead of a python/node heredoc"));
        assert!(text.contains("thin wrapper around shell"));
        assert!(text.contains("check `.ok` instead of printing it"));
        assert!(text.contains(EXAMPLES[0]));
        assert!(text.contains(EXAMPLES[1]));
        assert!(text.contains(EXAMPLES[2]));
        #[cfg(unix)]
        assert!(SHELL_HINT.contains("perl -i -pe") && SHELL_HINT.contains("`awk`"));
        #[cfg(windows)]
        assert!(
            SHELL_HINT.contains("run_js")
                && text.contains("dir /b")
                && text.contains("fd -e rs | rg tests -")
                && !text.contains("git ls-files")
        );
        #[cfg(unix)]
        assert!(SHELL_HINT.contains("cat > script.py <<EOF"));
        assert!(text.contains("whole up to 1 MiB per command"));
        assert!(text.contains("JS heap"));
        assert!(EXAMPLES[2].contains("!r.ok || r.truncated"));
        assert!(text.contains("never whole files"));
    }

    #[test]
    fn description_is_deterministic_and_follows_the_settings() {
        let settings = config::RunJsConfig {
            default_timeout_ms: 45_000,
            max_tool_calls: 10,
            ..config::RunJsConfig::default()
        };
        assert_eq!(render(&tools(), &settings), render(&tools(), &settings));
        assert!(render(&tools(), &settings).contains("45 s"));
        assert!(render(&tools(), &settings).contains("10 tool calls"));
    }
}
