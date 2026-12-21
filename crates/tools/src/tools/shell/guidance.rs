//! Stable shell execution policy delivered with the tool, across roles and models.

#[cfg(unix)]
pub(super) const TIMEOUT: &str = "Total command lifetime. Defaults to 1 hour; no cap.";
#[cfg(windows)]
pub(super) const TIMEOUT: &str = "Total command lifetime in milliseconds. Defaults to 1 hour. Reviewed HTTPS reads default to 60000 ms and are capped at that value.";

#[cfg(unix)]
pub(super) const COMMAND: &str = "POSIX shell command. Required for start.";
#[cfg(windows)]
pub(super) const COMMAND: &str = "Required for start. Use one line of cmd.exe builtins, a supported utility or an explicit .\\path\\tool.exe for isolated commands. Use Windows PowerShell syntax for explicit host commands.";

#[cfg(windows)]
pub(in crate::tools) const EDITS: &str = "With write permission one successful job can update up to eight existing project files together on Transactional NTFS. Each file must fit in 4 MiB. A single literal command such as echo hello>new.txt can also create one file directly in cwd. Supported extensions are .txt, .md, .csv, .tsv, .rs, .c, .h, .cpp, .hpp and .go. Protected files such as build.rs and external directories stay read-only. Use file tools for other project edits.";

#[cfg(windows)]
pub(in crate::tools) const SEARCH: &str = concat!(
    "Use git diff for unstaged changes, git diff --cached for staged changes and git diff HEAD for both. ",
    "Use git branch --show-current and git rev-parse HEAD for the branch and commit. ",
    "HEAD~N follows 1 to 100 first-parent links, stopping at shallow roots. Try git rev-parse --short HEAD~1 or git show HEAD~1:./main.rs. ",
    "Compare the parent with working files via git diff HEAD~1, the index via git diff --cached HEAD~1 or the latest commit via git diff HEAD~1 HEAD. ",
    "For a merge's second parent use git diff HEAD^2 HEAD or git diff HEAD~1^2 HEAD. The final ^2 counts as one of the 100 steps. ",
    "Use git log -5 --oneline or git log -1 --format=%B for 1 to 100 commits. Add --first-parent for the main line. ",
    "List paths with git ls-files, git ls-files --stage or git ls-files --unmerged. ",
    "Read committed files with git show HEAD:src/main.rs from the root or git show HEAD:./main.rs relative to cwd. Read the index with git show :./main.rs or a merge stage with git show :2:./main.rs. ",
    "Add --name-only or --name-status for diff lists. During conflicts use these lists without HEAD. ",
    "For resolved files use git diff --stat for graphs, git diff --numstat for per-file line counts or git diff --shortstat for totals. Add --minimal for files with multiple changes. ",
    "In sparse checkouts select a collapsed directory as a whole for cached or HEAD diffs. For blobless clones use git diff --cached --name-status. Cached name lists accept --ignore-submodules=all for paired pointers. Git reads never fetch missing objects. ",
    "Limit a diff to one literal relative path as in git diff -- src/main.rs. ",
    "Try git status -sb for branch and local origin tracking. If unsupported, use git status --short for changes and merge conflicts. Add -uall for individual untracked files. ",
    "For additions with deletions add --no-renames to status or diff before revisions and paths. Git takes no other options or terminal. Pipe Git output only to rg, findstr or sort filters, as in git ls-files | rg src - | sort. Never pipe Git to a registered tool. ",
    "Search with bundled rg -n PATTERN, rg --files -g *.rs or fd -e rs. Set cwd to limit the subtree, or stage exact paths with rg -n PATTERN src tests or fd -e rs . src. ",
    "rg honors local ignore files unless given --no-ignore. fd ignores them. Use separate flags and literal relative paths. Filter with a dash as in fd -e rs | rg tests -. ",
    r#"Pass literal arguments via argv ["./tool.exe","a&b"]. Use type rows.csv | argv ["./parse.exe"] | argv ["./report.exe"] for project filters. "#,
    "Project programs after a pipe require a read-only project copy for every stage. Never combine them with a leading search, Git or a registered tool. ",
    r#"With the desktop package aliases installed, try argv ["@lua","script.lua"] | findstr /i total | sort or "#,
    r#"argv ["@cat","rows.csv"] | argv ["@cut","-d,","-f1"]. "#,
    r#"Registered tools can follow filters or builtins as in type rows.csv | argv ["@wc","-l"]. They share a read-only project and writable scratch, cannot launch children and cannot mix with project programs. "#,
    "Other packaged aliases are @sort, @uniq, @head, @tail, @tr, @nl, @base64, @fold, @tac, @printf, @seq, @paste, @od, @sha256sum and @truncate. ",
    "A leading search limits available files. Up to four stages total.",
);

pub(super) fn description() -> &'static str {
    #[cfg(unix)]
    const INTRO: &str = "Run a POSIX shell command. Start defaults to sandbox_access=isolated. Execution environment: isolated uses the configured filesystem sandbox, private HOME, filtered environment variables, and isolated networking. network allows host networking for this command while keeping the same filesystem mounts, private HOME, and filtered environment; it does not restore host configuration, credentials, agent sockets, or environment variables. unsandboxed removes filesystem/network isolation and inherits the evorch process environment (which may differ from a login terminal), with explicit tool environment overrides. Select the narrowest mode that supplies the resources the command actually needs: network for connectivity alone, unsandboxed when host files, configuration, credentials, sockets, or environment are needed. You may request the appropriate mode directly when that need is already known. Put only the part that needs host access in the network or unsandboxed call; run work that can be done independently inside the sandbox as a separate isolated call. Both network and unsandboxed require a nonempty justification and review before execution; review may be automatic or require a user response, or escalation may be disabled. A request is not an approval. Failure diagnosis: an error describes this command in its selected execution environment, not the whole host. Distinguish connectivity, filesystem access, HOME/configuration, environment, authentication, and command failures. Before declaring a resource missing or asking the user to install, log in, supply secrets, or run the command manually, check whether isolation hides it and use the reviewed access path when justified by the user's task. Do not repeat a deterministic failure under unchanged conditions or reset unrelated configuration. If review denies the request, use the exact returned reason; do not assume a GUI prompt, user refusal, timeout, or missing capability, and do not bypass the denial. ";
    #[cfg(windows)]
    const INTRO: &str = "On Windows the default isolated mode uses cmd.exe builtins in a private snapshot of the selected workspace. Use dir, type, echo and set. Use findstr, sort or fc directly with literal arguments. Quote whole arguments containing spaces. Run a project executable with an explicit relative name like .\\bin\\check.exe and literal arguments. Use exact case. The executable sees the private copy and cannot launch children. Pipe project program, dir, type, echo or utility output through up to three sort, findstr or rg filters, for example type README.md | findstr /i install | sort. Every stage must succeed. Use relative paths in the snapshot. Set cwd to an absolute path in an allowed directory or a thread attachment directory to read just that subtree in place of the project. Redirect temporary output under %EVORCH_SCRATCH% for this job only. Use interactive=true for a single command in ConPTY. Pipelines require ordinary pipes. Other external programs and longer pipelines are unavailable. For sandbox_access=network, submit only curl https://example.org/path or curl --head https://example.org/path with a nonempty justification. This is one reviewed public HTTPS read, with a 5 MiB limit and no redirects, credentials, stdin, file access or terminal. For public parameters double-quote the whole URL, e.g. curl \"https://example.org/items?page=2&limit=10\". Use each key once (page, per_page, limit, offset, sort, order, q) with nonempty ASCII letters, digits or -._~. Never include secrets. Other network commands are unavailable. Explicit unsandboxed starts use Windows PowerShell without a profile and support ConPTY. They require a nonempty justification and have the user's filesystem, environment and network access. Never switch to host access just because isolation failed. The configured escalation policy applies to host starts and stdin. Review can be automatic or require a user decision. The off policy refuses and yolo skips review. Respect denials and do not work around them. ";
    static DESCRIPTION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DESCRIPTION.get_or_init(|| {
        #[cfg(windows)]
        return format!("{INTRO}{EDITS} {SEARCH} {POLICY}");
        #[cfg(not(windows))]
        return format!("{INTRO}{POLICY}");
    })
}

const POLICY: &str = "Omitting yield_ms waits for completion, but model tool calls automatically return a continuing run-owned job after 10000 ms; the command is not restarted. This releases the shell wait, not necessarily the next model request if other tools are still running. Such starts close stdin (also PTY EOF); set an explicit yield_ms to retain stdin for interactive use. One poll waits until the job finishes, not for new output, so one poll covers a long build. Pending user input or a message from your parent agent ends a start or poll wait early; the command continues in the background, and action:poll with the returned job_id waits again. A poll waits at most 30 minutes by default (max_wait_ms changes it); at that limit it returns status running with the elapsed time and the latest output, and the job keeps running. Repeated identical polls of a finished job can stop the run. To cancel use action:stop with yield_ms:1000, then poll to terminal completion if necessary. Stop does not roll back filesystem effects. Jobs retain their sandbox/cwd/environment, stop when the run ends, and cannot resume after restart. Live output contains complete lines; long output has a bounded temporary artifact on completion. Control actions retain the job's original access and cannot set sandbox_access; stdin for a reviewed job requires a fresh review.";

#[cfg(windows)]
pub(super) const ACCESS_DESCRIPTION: &str = "Start only. The isolated default uses a private workspace snapshot, cmd.exe builtins, bundled rg and fd, selected system utilities and project executables without network capabilities. Network permits one reviewed public HTTPS read with curl or curl --head and a nonempty justification. Unsandboxed PowerShell requires a nonempty justification and is subject to the host access policy.";
#[cfg(unix)]
pub(super) const ACCESS_DESCRIPTION: &str = "Start only. isolated: configured filesystem/network isolation, private HOME, filtered environment. network: reviewed host networking only; filesystem mounts, private HOME, and filtered environment stay isolated, so host configuration/credentials/sockets are not restored. unsandboxed: reviewed host filesystem/network access and inherited evorch process environment. Choose by required resources, not just the command's name. network and unsandboxed require a nonempty justification; denial is returned with its reason.";
