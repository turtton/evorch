# Windows x64

The Windows build uses the workspace's egui workbench, CLI, resident Core,
offline helper, Git worker and JavaScript worker on one Windows PC. WSL is unnecessary.
Windows support is in development. See the limitations below before using it
for a project that requires automated command execution.

## Run

Extract the Windows workflow artifact into a fresh directory.
In PowerShell, change into its
`target\debug` directory (or `target\release` for a manual build).
Keep the six executables and the complete `search` folder together in a
directory writable only by trusted users. Keep `shell-tools` beside them to
use the bundled Lua interpreter and coreutils in the isolated shell.
You can remove either subdirectory if you don't need that program.

```powershell
.\evorch-gui.exe
```

Let evorch create its private configuration under
`%LOCALAPPDATA%\evorch\config` on local NTFS. Avoid shared folders and
junctions. GUI and CLI start or reuse the Core for that configuration.
Exiting the client leaves the Core running.

To stop the running Core, use the **Stop** tab in the workbench or run
`evorch.exe core stop` and confirm. Wait for seal confirmation. A lost
connection before confirmation leaves the outcome unknown. The next
launch checks ownership, the running executable and the saved state before
resuming eligible work. For a planned shutdown, use Stop before signing
out or turning off the PC. Windows may end a console session before the
Core can finish saving.

To restart the running Core without closing the workbench, use the
**Restart** tab or run `evorch.exe core restart request --target current`
and confirm. The CLI waits for the successor and the workbench reconnects.
Use `evorch.exe core restart status` to check progress after disconnecting.
Planned restarts require single-link executables on a fixed local NTFS drive.

To switch to a compatible installation, keep the matching binaries and
`search` folder together in each directory. Add a fixed target to the user
`config.toml` and run `evorch.exe core restart request --target alternate`.

```toml
[core.restart.targets.alternate]
path = 'C:\Apps\evorch-next\evorch-core.exe'
```

The running Core reloads this list on request. Configure only trusted local
installations. Selecting a target authorizes running its executable as your
Windows user with `--describe-handoff` before the transfer. The application
checks both installations and the build identities. It rejects hard links,
junctions, incompatible handoff versions, protocols and storage schemas.
Keep both installations in place until the transfer completes. A restart
changes the resident Core. The current workbench window stays open.

To select a build dynamically, configure a trusted local executable in the
same user file. The Restart tab and CLI use the same catalog.

```toml
[core.restart.targets.stable]
argv = ['C:\Apps\selectors\choose.exe', 'stable']
result_suffix = 'bin/evorch-core.exe'
resolve_timeout_secs = 20
```

Listing targets does not run the selector. Confirming the request runs it
once as your Windows user in its installation directory. Its arguments are
literal. It receives only the system directory on PATH, SystemRoot and
windir. It must print one absolute local directory in UTF-8, up to 4096
bytes plus an optional LF or CRLF. Core appends the suffix and verifies
the executable under that directory before running it. Use a trusted,
single-link .exe in a directory protected against writes by other users.

To move both the GUI and Core to a new build, add a target with **both**
executable paths relative to the directory printed by a trusted selector.
The selected GUI must have its own `evorch-core.exe` in the same directory.
For example, if your own selector prints `C:\Apps\evorch-2` and that
directory contains the complete desktop bundle, use the following entry.

```toml
[core.restart.targets.desktop]
argv = ['C:\Apps\selectors\choose.exe', 'desktop']
gui_suffix = 'evorch-gui.exe'
core_suffix = 'evorch-core.exe'
resolve_timeout_secs = 20
```

In the workbench **Update** tab select `desktop` and choose **Build**.
The command runs with your account's permissions. Review the new build,
any database migration and the running work before confirming. The window
waits for a confirmed clean stop, starts the selected Core, and closes only
after its replacement draws a frame and connects to that Core. A failed
window can be retried without restarting the new Core. The switch leaves
your shortcuts unchanged. Point them at the new installation to keep using
it. On Windows use local executable selectors and omit Nix `{out_link}`.

Use `evorch.exe core graphs list` and `evorch.exe core quarantine list`
against a running Core. These commands never launch a Core. Use `show ID`
to inspect an entry before confirming a graph release, resume or quarantine
discard. Recovery uses the same confirmation and operation journal as Linux.

A configured MCP stdio server runs as your Windows user after approval.
Use a local .exe in a trusted directory, a path such as
`./bin/server` relative to the server working directory, or a bare name
such as `node`. A missing .exe suffix is added automatically. Bare
names use absolute directories on PATH. Shell scripts, command files,
drive-relative paths, alternate streams and network shares are refused.
Preview and launch resolve the same canonical paths. A different executable
path needs fresh approval. Replacing a binary at the same path does not
change the fingerprint, so protect the installation against other writers.
Only the existing MCP environment allowlist and explicit settings are passed.
Keep the approval ledger under the private local NTFS config directory.
A case or drive-prefix change does not split live revocations. The Core
refuses to transfer pending approvals to a replacement directory or to
overwrite a ledger with an unsafe ACL, link or unsupported size.

The optional post-edit comment checker uses the same settings, JSON input,
warning handling and separate permission check as Linux. Install a standalone
`comment-checker.exe` on PATH or select an absolute executable in the trusted
user settings. Windows copies the verified executable (up to 64 MiB) into
a fresh read-only directory. It receives the edit on stdin, with private
scratch storage and no project mount or network access. Project-controlled
binaries and hard links are refused. Dependencies outside Windows system
libraries are unavailable to the checker.

For constructor-registered LSP diagnostics, use an absolute path to a
standalone local `.exe` outside the project. Omit the working directory and
environment overrides. The server starts in a read-only directory with
private scratch space and no network access. It receives the approved
document by `textDocument/didOpen` and its original file URI. The workspace
and dependency directories are unavailable. The server must support
single-document diagnostics without launching additional processes.
Server registration is explicit on both platforms.

For video reads, install a matching pair of static x64 FFmpeg executables
(6.1 or later with the `fd` protocol) in `%ProgramFiles%\ffmpeg\bin`.
Both `ffmpeg.exe` and `ffprobe.exe` must be present. The Windows build
verifies the pair and copies each tool into a fresh read-only directory
when needed (256 MiB per executable). The only media input is a read-only
copy of the already opened file handle. The tool can seek within that file.
It receives neither the host project directory nor network access.

Live evaluation inspection works on local drive paths when the database
and its existing SQLite `-wal` and `-shm` files are present. The reader pins
the files and their parent directories against replacement until it closes.
It refuses a missing side file instead of creating it.

In **Model Settings → Providers**, configure an API-key provider, enable
models, save and select **Reload models**. Assign a model to the worker
in **Agent Roles**. From the same directory, try the CLI with an existing project.

```powershell
.\evorch.exe run --project C:\work\example --role worker --prompt 'Summarize this project'
```

## Shell CPU limits

Use the same `[sandbox]` setting as Linux to limit the combined CPU time
of isolated commands, including pipelines, ConPTY jobs and `tools.shell`.

```toml
[sandbox]
cpu_limit = 6
```

A project can set a smaller value in `.agents/evorch/config.toml`. The
project budget follows the run's original project even when a command
selects another directory or an evaluation uses a temporary clone.
Restart Core to apply changes. The default leaves one logical processor
available when possible. These are bandwidth limits, with no CPU reservation.

Windows enforces aggregate caps with nested Job Objects. It rounds rates
down to hundredths of a percent. A limit inherited from an outer Job can
further reduce available CPU time. If the OS cannot configure rate control,
Core logs the cause and keeps the remaining sandbox protections. Approved
host commands, the GUI terminal and other tools are outside these caps.

## Issue reports

Install the official GitHub CLI 2.57 or later for all users at
`%ProgramFiles%\GitHub CLI\gh.exe` and sign in to github.com using
`gh auth login`. The workbench checks this installation and the active
account. The project directory and PATH cannot select a different executable.
The reviewed report body is passed on standard input. If the result is
unknown, check the destination before submitting again.

## Build from the repository

Install PowerShell 7, x64 MSVC Rust (see the workspace rust-version), Visual Studio 2022
Build Tools with Desktop development with C++ and a Windows SDK, and Git.

```powershell
rustup target add wasm32-wasip1
# Set WASI_SDK to an extracted WASI SDK 24 directory.
cargo build --locked --release --target-dir target --target wasm32-wasip1 -p evorch-js-worker
.\windows\build.ps1 -TestWorker -TestRecovery
.\windows\smoke.ps1 target/debug
```

Run the commands from the repository root. Use the native x64 MSVC
toolchain with no cross-compilation target configured for the desktop.
The script writes to `target\debug` (or `target\release` with `-Release`).
Close the workbench and stop its Core before rebuilding in place.
The script makes independent copies of all six executables so that
Restart and Update work even when Cargo uses hard links into `deps`.
Run the script again after a direct Cargo build. Keep each alternate
installation in a separate trusted directory.

The build downloads the x64 ripgrep and fd archives from their upstream
GitHub releases using curl.exe. The version and SHA-256 digests of the
archives and executables come from crates/windows-security/search-tools.txt.
Keep the bundled executables unchanged and retain their license files.

The optional `-TestWorker` check downloads Lua 5.4.8 sources from lua.org,
checks the archive digest and builds a standalone interpreter with MSVC.
It also verifies the x64 MSVC release archive from GitHub and the
individual programs from uutils coreutils 0.13.0. The desktop workflow
packages only the tested programs and their manifests.
To create the same layout from source, add `-PackageDirectory C:\Builds\evorch-new`
to the `build.ps1 -TestWorker` command. Choose a directory that does not
exist. This leaves locally registered tools in your build directory alone.

The optional `-TestRecovery` check runs the packaged CLI and Core against
a local mock provider and isolated databases. It checks that an agent can
read a project file through the isolated shell and that its next request
reuses the previous input. It also compares two replays of one captured
thread, checks the verification results and provider request sequence,
and tests missing workers and verifiers. It verifies that a discard requires confirmation,
that blocked operations stay blocked and that a second cold start preserves
one discard and its audit record.

When both scripts use `-TestHandoff`, the smoke test also runs the same
federation checks as Linux through the installed `evorch-core connect-stdio`
relay. It verifies registration, journal reads, permission refusals, relay
shutdown and offline instance rotation. This local check needs no cluster.

The packaged JavaScript worker embeds QuickJS compiled to WebAssembly. A separate
Windows interpreter runs the guest with only standard streams, clocks and
randomness. The guest receives no filesystem mounts, host environment or
network sockets. Core mediates tool calls and enforces the outer deadline.
The interpreter limits linear memory to 512 MiB in addition to the configured
QuickJS budget. As on Linux, `run_js` must be enabled in the tool settings.

The build script binds Core and the other clients to the SHA-256 of each
packaged worker. If signing executables, sign `evorch-js-worker.exe` and
`evorch-git-worker.exe` before computing their digests and building clients.
Keep matching versions together. Windows rejects runtime worker overrides.
A plain Cargo build without those digests leaves `run_js`, `git_diff` and replay measurement
unavailable.

## Browser access to the workbench

The Windows workflow embeds the same WebAssembly workbench as the Linux
distribution in `evorch-core.exe`. Web access is off by default. From
the desktop settings menu, choose **Features → Web access**, enable it
and save. Use the local address shown there (by default
`http://127.0.0.1:7878/`). The browser uses the running Core and its
existing web permissions. No separate web server or CEF installation is
required.

A local Cargo build can omit the web files. To include them without WSL,
extract the trusted `windows-web-ui-dist` artifact from the Windows workflow
for the same revision to a new directory. Use that directory before the
build above and keep it set through testing.

```powershell
$env:EVORCH_WEB_DIST = (Resolve-Path '.\web-ui-dist').Path
.\windows\build.ps1 -TestWorker -TestRecovery
.\windows\smoke.ps1 target/debug -TestWeb
.\target\debug\evorch-core.exe --print-web-ui-digest
```

The digest should match `dist-manifest.json`. A result of `none` means
the Core has no embedded web files. The smoke check uses its own temporary
loopback listener and configuration, then stops the test Core.
The installed workbench needs only the packaged binaries and search
folder. The extracted web files are build inputs.

## Offline HTML preview

Use the optional `evorch-windows-x64-renderer` archive from the **Windows
renderer** workflow for the same commit and build profile. Extract it into
the directory containing `evorch-gui.exe`. Keep the complete `renderer`
subdirectory together. Its `evorch-build.json` identifies the commit and CEF
distribution. Both the workbench preview and the Core browser tools use
`renderer\evorch-renderer.exe`. Keep the renderer's graphics libraries in
that subdirectory. Use `.\evorch-core.exe --print-renderer-helper` to check
the configured path without starting the Core or opening a page.

For Core browser tools, an absolute `EVORCH_RENDERER_EXEC` selects a trusted
alternative bootstrap with a matching DLL of the same basename and a full
CEF bundle in its directory. A restart preserves explicit alternatives.
The workbench preview always uses the bundle beside the running GUI.

To build the add-on locally, use an x64 Visual Studio developer shell with
CMake, Ninja and PowerShell 7. Run the following from the repository root.

```powershell
.\windows\renderer.ps1 -Release
```

The script verifies the Windows CEF archive, builds the renderer DLL and
pairs it with the matching sandboxed console bootstrap. The smoke test
opens an offline artifact twice in separate renderer processes and checks
page contents, blocked navigation, screenshots and profile cleanup. Copy
the verified `target\renderer-add-on\renderer` directory to `target\release`.
Omit `-Release` for debug builds. Choose a fresh `-Destination` for each run.
The desktop can run without this add-on.

## Replay a recorded conversation

Install Git for Windows for all users in Program Files before starting
a conversation in a local repository. The Core records the start commit,
working changes and eligible untracked files. Keep that checkout and its
history available. A directory inside a repository is a valid project root.

Use the workbench evaluation view or run the following command in PowerShell.
Replace `THREAD_ID` with the recorded thread and supply a candidate TOML file
that changes an agent setting. This runs the original configuration and the
candidate once each. Each run can send the recorded task and project content
to your configured providers and incur charges.

```powershell
.\evorch.exe eval run --thread THREAD_ID --candidate .\change.toml --repeat 1 --output comparison --no-report --verify 'type example.rs'
```

Choose a verification command appropriate to the project. Use the same syntax
as the isolated Windows shell. Verification sees a read-only copy of the
final project. Both the agent shell and verification receive
`CARGO_NET_OFFLINE=true`. The verifier gets no input or network access.

The Core builds each replay in a fresh private repository with a local
origin. Before contacting a provider it checks that the installed Git worker
can reproduce the recorded tree and that the verifier can be staged. Results
under `eval\comparison` in the configuration directory include the manifest,
preflight checks, per-run outcomes and patches. The live checkout is unchanged.
Use a new output name for another comparison. Use `--keep-workspace` to
retain the clones. After an interruption, review `evorch.exe eval clean --dry-run`
before removing retained workspaces.

Use a regular checkout with its own `.git` directory. The recorded commit
must be available locally. Replays support SHA-1 and SHA-256. The isolated
worker enforces the file and attribute limits described below for
`git_diff`. Private snapshots are bounded, including Git objects. An
unsupported checkout fails preflight. An unused global Git LFS setting is
allowed. Each capture command runs in a single-process Job. If Git needs to
run a clean or process filter to read the working tree, the capture fails
and the conversation can continue without a replayable snapshot.

Debug and release builds use the same replay path. The packaged test
records a conversation, changes the live checkout, then verifies both
runs against a local mock provider. It also checks that missing measurement
or verification tools stop the comparison before any provider request.

## Prepare a run-js evaluation configuration

From the repository root, use the shared Rust example to create a new
private configuration with a pinned worker model. Choose the model from
an existing personal profile. For example, in PowerShell run

```powershell
cargo run --locked -p config --example eval_overlay -- `
  --source "$env:LOCALAPPDATA\evorch\config" --profile codex-personal `
  --model "gpt-6-luna+fast" --effort high `
  --out "$env:LOCALAPPDATA\evorch-eval\trial-01" --forbid "$PWD"
```

Use absolute long names on local NTFS. The source and excluded directories
must exist. The output must be new and outside all of them. The example
copies the included settings in loader order, adds the evaluation layer
and reloads the result strictly. It leaves an unfinished directory in
place on failure. The Bash evaluation scripts still need a Unix shell.

## Frozen benchmark runs

Install Git for Windows for all users under Program Files. Run
`evorch.exe benchmark record --spec task.json --output record`
with a fresh output directory on local NTFS, outside the fixture and
the configuration and model directories. Use the same
provider settings as the workbench. The provider can receive fixture contents during the run.

In the task JSON, use a standalone Windows executable as the verifier.
For example, a verifier that checks `answer.txt` can use this definition.

```json
{
  "program": ".\\verify.exe",
  "args": ["--check", "answer.txt"],
  "protected_paths": ["verify.exe"],
  "allowed_changed_paths": ["answer.txt"]
}
```

The program must be in the fixture and listed in `protected_paths`.
Use literal arguments. Bundle dependencies into the program. It runs
from a separate directory with the fresh verification tree as its
working directory. It can read the projected files and cannot create
children, write there or reach the network. Only declared changes
are copied into that tree. The agent shell is noninteractive.

Use `evorch.exe benchmark replay --record record --trial trial1 --profile local --model MODEL`
with an existing profile and model, then `evorch.exe benchmark report --record record`.
An interrupted run can leave `active.lock` in place to prevent reuse
of a workspace while process cleanup is uncertain. Keep that record
for diagnosis and use a new output directory.

## Current limitations

* `git_diff` compares the index with the working tree in a private,
  read-only snapshot of a local Git repository. The bundled Rust worker
  runs in a separate AppContainer. It never starts Git, hooks or external
  diff programs. Set `cwd` inside the selected project. The optional
  `path` is a literal file or subtree relative to that directory. A
  checkout needs a regular v2, v3 or v4 SHA-1 or SHA-256 index.
  For a linked worktree, select the folder containing both checkouts and
  set `cwd` inside the linked worktree. You can also open just the linked
  worktree as your project and grant read access to the primary repository's
  `.git` directory. A path in a worktree record never grants access by
  itself. Removing the grant stops pending launches.
  Git for Windows must have written
  matching absolute local paths in both worktree records. Core stages the
  linked checkout with its own HEAD and index and the shared object database
  and refs. It excludes the primary working files and other worktree records.
  Linked worktrees require a full checkout without per-worktree settings.
  For primary sparse checkouts, partial clones and submodule pointers,
  see the command-specific limits below.
  Patches require a resolved index. Working comparisons, status and
  patches require local objects, regular files and supported attributes.
  Unchanged, tracked `.gitattributes` files in the root and subdirectories
  can set `text`, `-text`, `text=auto`, `eol=lf`, `eol=crlf`, `!text` and `!eol`.
  Rules apply relative to each directory. For example, `*.txt -diff -text`
  preserves bytes and shows a binary summary for changed text files in that
  subtree. The reports also accept `-whitespace`. They do no whitespace checks.
  A filtered comparison uses the selected subtree and its ancestors.
  Together the rule files must fit in 64 KiB, 64 files and 256 rules.
  Quoted or escaped patterns, macros, skipped rule files and other
  attributes are refused. Replay still requires root-only rules. The worker assumes
  Git for Windows line endings unless the repository sets `core.autocrlf`.
  Each object or working file and the entire patch must fit in 16 MiB.
  In a built Rust checkout, hard links or the entry or byte limit inside
  the root `target` directory can prevent a complete snapshot. For
  `git_diff`, unfiltered Git diffs and status, Core can rebuild the
  snapshot once before launch, retaining the empty directory. This works
  in the root repository with `cwd` outside `target`. The worker checks
  the index and, for commands that use HEAD, the committed tree. It
  refuses to omit any tracked path. Status also requires the directory
  itself to be ignored, for example by `/target/` in `.gitignore`,
  unless you explicitly hide all untracked paths with `-uno`.
* Use `git branch --show-current` to get the local branch name, even
  before the first commit. It prints nothing for a detached HEAD.
  Use `git rev-parse HEAD` or `git rev-parse --verify HEAD` for the full
  commit ID. Use `git rev-parse --short HEAD` for a unique abbreviation.
  In these commands and `git show HEAD:path` you can replace `HEAD` with
  `HEAD~1` for the previous commit, or follow up to 100 first-parent
  links. For example, `git show HEAD~2:./main.rs` reads the earlier
  version relative to the current directory. These queries verify the
  selected local commit. They stop at shallow roots. Partial clones
  require a full ID and do not support ancestor lookups.
* Use `git log -5 --oneline` for recent commits, or
  `git log -1 --format=%B` for the latest commit message. Supply a count
  from 1 to 100 and one format. Other supported formats are `--format=%H`
  (full ID), `--format=%s` (subject) and `--format=oneline` (both).
  Add `--first-parent` to follow only the first parent of each merge.
  A walk can follow up to 4,096 parent links. In a shallow clone the walk
  stops at each local history boundary and continues on other merge branches.
  All entries in `.git/shallow` must name distinct local commits, up to
  4,096 in total. Replacement refs, grafts, custom log settings and non-UTF-8
  messages are refused.
* Read a regular file from the current commit with `git show HEAD:src/main.rs`.
  Use `git show HEAD:./main.rs` for a path relative to `cwd`, or quote an
  operand with spaces, for example `git show "HEAD:sub folder/file.txt"`.
  Use exact case and forward slashes. The worker verifies the tree and blob
  before emitting the stored bytes, even for a deleted or edited file.
  The shell displays a bounded text preview. It cannot export binary data.
* Run `git diff` for unstaged changes in the nearest project repository.
  Use `git diff --cached` (or `--staged`) to compare HEAD with the index.
  Until the first commit this shows staged additions. After the first commit,
  use `git diff HEAD` for the combined changes to tracked files. Files
  removed from the index stay deleted even if an untracked copy remains.
  Use `git diff HEAD~1` to compare tracked working files with the previous
  commit. Use `git diff --cached HEAD~1` for just the index against that
  commit. An explicit base, even `git diff --cached HEAD`, requires a commit.
  Use `git diff HEAD~1 HEAD` to compare the most recent commit with
  its first parent. The first revision can go back up to 100 first-parent
  links. The two-commit form excludes working and staged changes.
  In the isolated shell, compare a merge with its second parent using
  `git diff HEAD^2 HEAD`. If the merge is three first-parent steps back,
  try `git diff --name-status --no-renames HEAD~3^2 HEAD`. The final
  `^2` counts as one of the 100 steps. It follows the recorded second
  parent even in a merge with more than two parents. This command does
  not calculate a merge base or contact a remote.
  Its name reports do not parse the copied index. Both trees
  must fit the shared traversal limits. File-to-directory changes between
  the commits, submodules and partial clones are unsupported.
  A comparison of two commits can report an old file such as
  `nix/pod/aux.sh` that Windows cannot check out. The worker reads
  that file by Git object ID. Device names are still refused in
  directories, explicit path arguments and working or staged files.
  To see only changed paths, add `--name-only`. For a list prefixed
  with `A`, `D`, `M` or `U`, use `--name-status`. For example, run
  `git diff --cached --name-status`. During a regular-file merge in a
  full checkout, cached lists report
  each unmerged file once. Unstaged lists repeat its name if the working
  file differs from stage 2 or has been deleted since that stage.
  A deletion and a different conflict with working content can look
  like a rename to Git. Use `git diff --name-status --no-renames`
  or `git diff --name-only --no-renames` to list them separately.
  Resolve conflicts before requesting a patch, counting lines or comparing with `HEAD`.
  For line counts by file, run `git diff --numstat`. A pair of dashes
  indicates a binary change. For totals, try `git diff --shortstat HEAD`
  or `git diff --cached --shortstat`. Use `git diff --stat` for a graph
  with the default non-terminal width. Long paths may be shortened.
  Use `--numstat` for full names or if `core.quotePath=false` leaves
  non-ASCII names unquoted. These reports need the same files and
  attributes as a patch. When a file has multiple changed spans,
  request a minimal edit script, for example `git diff --minimal --numstat`.
  Git can use a longer edit script by default on repetitive files.
  The worker refuses ambiguous counts, custom algorithms and expired
  computations before returning any results.
  The names are repository-relative
  even in a subdirectory. Limit any diff to a literal path as in
  `git diff -- src/main.rs` or `git diff --cached -- "sub folder"`. Use the
  exact name. Globs, parent traversal and pathspec magic are refused.
  Paths in the patch remain repository-relative. When the selection contains
  both additions and deletions, use `git diff --cached --no-renames` or
  `git diff --no-renames HEAD` to see separate patches. Place the flag
  before HEAD and any path filter.
  Use `git ls-files` to list tracked names relative to the current directory,
  including paths deleted from the working tree. An unresolved path appears once
  per index entry. Add `--stage` (`-s`) for modes, object IDs and stage numbers
  or `--unmerged` (`-u`) for just the conflicting entries.
  Read a staged file with `git show :src/main.rs` or `git show :0:./main.rs`.
  During a merge, use `git show :1:src/main.rs` for the common ancestor,
  `:2:` for our side and `:3:` for their side. Missing stages return an error.
* Run Git without a terminal. In `shell` and `tools.shell` you can pipe
  Git output to up to three stdin filters, for example
  `git ls-files | rg src - | sort` or `git log -20 --oneline | findstr /i setup`.
  Only `rg` with an explicit `-` input, `findstr` with a pattern and `sort`
  without arguments are allowed after Git. All stages share the same
  read-only snapshot and 512 MiB Job limit. Registered tools and project
  executables cannot join this pipeline. Replay still requires a standalone
  Git query. The pinned worker never writes the index or fetches
  objects. For `ls-files`, `log`, `show`, `branch --show-current`,
  `rev-parse HEAD` and cached name lists, Core copies the path to the
  working directory and repository metadata along that path. Unrelated
  working files and `.git/modules` stay on the host. These queries can
  read through conventional local Git LFS settings without running filters.
  Reading a stored LFS pointer returns the pointer itself.
* **Sparse checkout.** Metadata queries work in primary sparse checkouts.
  In cone mode, `git_diff`, `git diff`, staged and HEAD comparisons and
  `git status` also support resolved regular files with full or compressed
  indexes. Git's skip-worktree flag distinguishes omitted files from
  deletions. Status can use a skipped `.gitignore` from the index when
  untracked files appear in that directory. A working comparison or patch
  stops if an expected skipped file is present in the selected scope.
  With `--sparse-index`, the worker expands omitted directories in memory
  using verified local trees. All directories share a limit of 32,768
  entries and 32 MiB of path data. For staged or HEAD diffs, select a
  collapsed directory as a whole, for example `git diff --cached -- hidden`.
  A filter inside it can produce a misleading empty result in Git for
  Windows and is refused. To read a single stored file, use
  `git show :hidden/main.rs` or `git show HEAD:hidden/main.rs`.
* **Partial clone.** For a single `origin` with `promisor=true`,
  `partialclonefilter=blob:none` and matching local pack files, use
  `ls-files`, `branch --show-current`, `rev-parse HEAD`, `show` or
  `git diff --cached --name-status` (also `--name-only`). Missing required
  objects stop the query. Cached names need index entries and trees, so
  they can work even when a changed file's contents are absent. History,
  status, patches and working comparisons are unavailable in partial clones.
* **Submodules.** `ls-files --stage` can report a submodule pointer
  (mode `160000`). `show` reads regular files alongside pointers and
  refuses the pointer itself. Use
  `git diff --cached --name-status --ignore-submodules=all` or the same
  command with `--name-only` to omit pointers present at matching paths in
  both HEAD and the index, even when their IDs differ. Added, removed,
  unresolved or type-changing pointers stop the query before path filtering.
  To inspect an unrelated file or directory in a full checkout,
  use `git_diff` with a literal path or run, for example, `git diff -- src`,
  `git diff --cached -- src` or `git diff HEAD -- src`. The selected path
  must be outside every submodule and contain none. Comparisons against
  HEAD require matching pointer paths in HEAD and the index. The worker
  never opens the submodule to compare an ordinary file.
  Other comparisons require a checkout without submodules.
* Run `git status --short` (or `-s`) for names relative to the current
  directory. Use `--porcelain` (or `--porcelain=v1`) for root-relative paths.
  Add `--branch` (`-b`) to include the branch or detached HEAD, as in
  `git status -sb`. Conventional settings for other local branches are fine.
  For a single `origin` with the default fetch mapping, status can also
  show a local tracking ref, the counts ahead of and behind it,
  or `[gone]` for an absent ref. The worker never contacts a remote.
  Counts include every merge parent up to each shallow root. Simple
  histories stop at the first shared commit. A comparison can inspect
  up to 4,096 parent links. If the comparison exceeds that bound, the
  short name is ambiguous or the configuration is unsupported, request
  `git branch --show-current` and `git status -s` separately.
  Changing only line endings can make status report a modified file
  when its size changes, even if the normalized diff is empty.
  Untracked directories appear once by default. Add `-uall` for individual
  files or `-uno` to hide untracked files. Append `--no-renames`
  for separate additions and deletions when both are staged. The worker
  reports each regular-file conflict once, with the same two-letter codes
  as Git (`DD`, `AU`, `UD`, `UA`, `DU`, `AA` and `UU`).
  Resolve file/directory conflicts and conflicts in `.gitignore` or
  `.gitattributes` before requesting status. The worker checks the local
  branch or detached HEAD and honors project ignore files.
  It refuses settings that can change the report, including external exclude
  files.
* The default isolated shell accepts one line of Windows `cmd.exe`
  builtins, including `type` and `set`. The commands `dir` and `dir /b`
  list files and directories by name without querying the volume root.
  This also applies to
  `tools.shell` in JavaScript. For example, run `type README.md` from the
  project root. To process lines, use a single percent sign in an inline
  loop, for example `for /f "usebackq" %L in ("input rows.txt") do @echo row-%L`.
  On the Windows runner, `call .\probe.cmd` failed before the first line
  even though the file was readable. For a multi-line script, see the
  Lua example below. A command can redirect temporary output to
  `"%EVORCH_SCRATCH%\result.txt"`. This directory is private to one job.
* In a writable project, a successful isolated command can update up to
  eight existing files in one transaction. Each file must fit in 4 MiB.
  Supported extensions include `.txt`, `.md`, `.csv`, `.tsv`, `.rs`, `.c`, `.h`,
  `.cpp`, `.hpp` and `.go`.
  For example, `echo done>>notes.txt` appends a line. A standalone
  `echo hello>"new notes.txt"` can create one new file in the current
  project directory. Use a literal message and a single filename. A digit
  immediately before `>` can select a file descriptor and is refused for
  creation. Expansions, pipes, compound commands and other programs cannot
  create project files. A concurrent creation stops publication without
  overwriting the other file. The job edits a private copy. Core checks the original identity and contents, confirms
  process and profile cleanup, then commits once using Transactional NTFS.
  If a stop or timeout wins before commit, all originals stay unchanged.
  A late stop cannot undo an admitted commit. More than eight changes,
  concurrent host edits and changed access declarations prevent publication.
  At most 4,096 files and 64 MiB qualify per snapshot. Hidden paths, agent
  instructions, build manifests, `build.rs`, external directories, thread attachments
  and scratch-only roles stay protected. Use the file tools for other edits.
* Use the bundled ripgrep and fd to search the selected project.
  Try `rg -n TODO`, `rg --files -g *.rs` or `fd -e rs | rg tests -`.
  If the first command is a search, setting `cwd` to a project
  subdirectory limits the snapshot to that subtree. In large projects,
  name the files or directories to search. For example, `rg TODO src tests`
  and `fd -e rs . src` leave unrelated build output out of the snapshot.
  Use separate flags and exact relative names. Each named path must exist.
  An explicit `.` path includes the entire working directory. Ripgrep
  reads ignore rules inside each selected directory even without a Git
  repository. Use `--no-ignore` to include
  ignored files. fd skips ignore rules by default. For both programs
  `--hidden` includes hidden entries. External helpers, pattern files,
  link following and execution options are unavailable. The launcher checks
  the packaged binaries against the build manifest before they run.
* For searching, sorting and comparing files, use the system copies of
  `findstr`, `sort` and `fc`. Pass literal arguments and put double quotes
  around a whole argument containing spaces. Expansion, redirection and
  shell metacharacters in utility arguments are refused.
* Run a program in the selected project with an explicit relative name
  such as `.\bin\check.exe "two words"` or `".\bin\my app.exe"`. Match the
  spelling and case of each component. Arguments follow the literal rules
  above. Only the verified private copy runs. Its adjacent libraries are
  inside the same isolation boundary. Programs that need child processes,
  unrestricted project writes, or the host's search path will fail. External allowed
  directories and attachments cannot supply executables.
* To pass arbitrary literal arguments to a project executable, use a single
  isolated command such as `argv ["./bin/check.exe","a&b","","word \"two\"","tail\\"]`.
  The first string names the executable. Up to 256 arguments follow.
  JSON escaping only applies inside this array. The launcher uses Windows CRT
  quoting and sends arguments directly, including pipes and percent signs,
  without variable expansion. The tool itself determines how to interpret
  them. The command must fit on one line of 8,191 UTF-16 units. You may
  pipe this command's output to the filters below. Replay and benchmark
  verification do not accept this form.
* Use `argv` after a pipe to send input to another project executable.
  For example, `type rows.csv | argv ["./parse.exe"] | argv ["./report.exe"]`
  connects three processes. Core checks every executable in one private
  copy before starting the first process. You can use the same executable
  more than once. The limit is four stages including filters.
  When a project program follows a pipe, the full project stays read-only
  for all stages. Write temporary files under `EVORCH_SCRATCH`.
  These pipelines require ordinary pipes and cannot start with a search
  or include Git queries or registered tools.
* To run a local, self-contained Windows tool, choose its EXE and the
  DLLs it needs. Verify their origin first. From the archive root, use
  PowerShell 7 to register a fresh alias in the directory containing Core.

  ```powershell
  .\windows\install-shell-tool.ps1 -Installation .\target\debug -Name mylua -Program C:\Tools\lua.exe
  ```

  Then run `argv ["@mylua","script.lua","an argument"]` with the desired
  project `cwd`. For an interpreter that needs a matching DLL, also
  pass `-Library C:\Tools\lua54.dll` during registration. The installer
  copies the specified local files without running them. It records their
  SHA-256 hashes in `shell-tools\mylua\tool.json`. To replace a registered
  tool, use a new alias or move the old directory out first. Keep this
  directory outside your projects, thread attachments and scratch.
  The installer accepts one EXE and up to 31 DLLs totaling at most 256 MiB.
  Use simple ASCII filenames with no spaces. A hash checks the installed
  files against the local manifest. It cannot verify their publisher.
  Core copies just these files into a private loader directory, runs the
  program with ordinary pipes and passes a read-only project snapshot.
  Write temporary files under `EVORCH_SCRATCH`. The same child process
  and network restrictions apply. Neither the host PATH nor the tool's
  original folder is available inside the job. A tool that expects a full
  desktop installation, a terminal or auxiliary data files may fail.
* Call bundled Rust coreutils by their individual aliases. For example,
  count lines with `type rows.csv | argv ["@wc","-l"]`. For simple
  comma-delimited data without quoted fields, this pipeline lists the
  unique values in the first column.

  ```
  argv ["@cat","rows.csv"] | argv ["@cut","-d,","-f1"] | argv ["@sort"] | argv ["@uniq"]
  ```

  The other included commands are `@head`, `@tail`, `@tr`, `@nl`,
  `@printf`, `@base64`, `@fold`, `@tac`, `@seq`, `@paste`, `@od`,
  `@sha256sum` and `@truncate`. Each program runs under the same
  isolation policy. Use scratch for temporary data. Project writes and
  child processes are blocked. The upstream multi-call executable failed
  during initialization under LPAC. Only standalone programs are included.
* The desktop artifact includes Lua 5.4.8 under `@lua`.
  No separate installation is needed. Save this example as `report.lua` next to `rows.csv`.

  ```lua
  local rows = (arg[1] == "file") and io.lines("rows.csv") or io.lines()
  local count = 0
  for _ in rows do count = count + 1 end
  print(count)
  ```

  Run `argv ["@lua","report.lua","file"]` or
  `type rows.csv | argv ["@lua","report.lua","pipe"]` to count lines.
* The official x64 embeddable CPython 3.14.11 package failed in native
  Windows isolation tests. Windows denied access when loading
  `python314.dll` even though the file was readable. There is no bundled
  Python alias. Use `@lua` or `run_js` for isolated scripts.

* To connect registered programs, use one JSON array per stage.
  For example, with both tools installed,
  `argv ["@lua","generate.lua"] | argv ["@jq",".name"] | sort`
  sends the first program's stdout to the second program's stdin.
  Pipes inside JSON strings are literal arguments. Up to four stages
  can share one Job, read-only project and scratch directory. Stages
  can see each other's files there. Each registered program has its own
  loader directory. All copies together must fit in 256 MiB, including
  repeated aliases. Core verifies every copy before starting the first
  program. Registered tools can also read from builtins and filters.
  For example, run `type data.json | argv ["@jq",".name"]` or
  `rg --files src | sort | argv ["@lua","-e","for name in io.lines() do print(name) end"]`.
  The first search still limits the entire snapshot. A script outside
  `src` would be unavailable in the second example. Registered tools and
  project executables cannot share a pipeline.
* Pipe output from a Git query, project program, registered tool, `type`,
  `dir`, `echo` or a supported utility through up to three
  filters. Each filter can be `sort` (no options), `rg PATTERN -` or `findstr` (one pattern
  and optional `/i`, `/n`, `/l`, `/v`, `/r`, `/x` switches).
  Try `type README.md | findstr /i build | sort` or `dir /b | sort`.
  For example, `argv ["@lua","script.lua","a|b"] | findstr /i total | sort`
  passes `a|b` intact.
  All stages share a snapshot and a time limit. A pipeline reports
  the first nonzero exit code in command order.
* Isolation requires a local fixed NTFS volume and a registered, zero-capability
  Less Privileged AppContainer with a fresh identity for each job. The launcher
  verifies the token, child restriction and Job membership before resuming
  each process. Job Objects manage process lifetime. Isolation refuses
  other external commands, child creation and longer pipelines.
  The default snapshot covers the selected workspace. To read
  a different allowed directory or this thread's attachments, set `cwd`
  to the absolute path of the directory you need. Only that directory and
  its children are copied for the command. Use relative paths inside it.
  Revoking a declaration stops pending launches. A running process retains
  only its private copy. Host caches are excluded from automatic sharing.
  The snapshot is bounded to 32,768 entries, 512 MiB and 64 levels. Reparse
  points, hard-linked files, named data streams and changing inputs fail
  validation. Instances with a protected directory inside the project or
  with extra tool environment overrides cannot start isolated commands.
* For a public HTTPS read, use `sandbox_access=network` and give a
  justification. Use `curl https://example.org/path`
  or `curl --head https://example.org/path`. The existing escalation policy
  reviews the command before DNS resolution. Core makes one request in Rust.
  No network capability is granted to an executable. Use a lowercase public
  domain and a literal path without fragments or escapes. For public
  query parameters put double quotes around the entire URL, for example
  `curl "https://example.org/items?page=2&limit=10"`. Include a slash
  after the hostname. Use each of `page`, `per_page`, `limit`, `offset`,
  `sort`, `order` and `q` at most once. Use nonempty values containing
  only ASCII letters, digits or characters from `-._~`. The URL is visible in
  the review and sent as written. Never include secrets.
  Redirects, proxy settings, credentials, custom ports, local destinations,
  input, pipelines and terminals are unavailable. GET returns a successful
  response body up to 5 MiB without compression. HEAD returns the status
  and selected content metadata. The maximum wait is 60 seconds. Stopping
  a request cannot undo a transmission already made.
* Explicit host shell requests use Windows PowerShell without a profile.
  They require a justification and follow the same escalation settings as
  Linux, including separate decisions for stdin. The default is automatic
  review. User review prompts for permission, off refuses and yolo skips
  review. Host commands inherit the Core environment and have the user's
  file and network access. There is no fallback from isolated to host.
  For Git writes such as `git add`, `git commit` and `git push`, or for
  `git fetch`, explicitly request `sandbox_access=unsandboxed` and review
  the full PowerShell command, repository and destination. Use the trusted
  Git for Windows installation. Host Git can run repository hooks and
  filters and can use your configured credentials. The isolated Git worker
  cannot modify your index, refs or remotes.
  In native Windows testing, the Rust 1.99.0 MSVC build of `rustfmt`
  reports access denied when formatting in isolation. It needs to resolve
  a Windows drive path to load its configuration,
  even with standard input or an explicit configuration path. The process
  can read the files but cannot resolve that path. For formatting or
  `--check`, request `sandbox_access=unsandboxed` explicitly and
  review the absolute path to the trusted executable, the configuration
  and the inputs before allowing host access.
* Interactive shell jobs use ConPTY on Windows 10 version 1809 or later.
  Use `interactive: true` for a single isolated command or an approved host
  command. Supply `yield_ms` to keep input available for subsequent calls.
  Output and errors share the same terminal. Pipelines require ordinary
  pipes and `tools.shell` in JavaScript remains noninteractive.
  Enter is sent as a carriage return and closing input sends Ctrl-Z and
  Enter. Programs that do not honor terminal EOF may need a stop request.
  The interactive local terminal runs with the signed-in user's permissions.
* Opening HTML in the system default app requires NTFS zone streams.
  The verified page is saved in a private temporary directory and marked
  as Internet content before the Windows shell receives it.
* Windows Core cannot sign in to a Claude subscription or run a Claude
  Agent SDK session. The pinned bridge needs a private connection to a
  relay that allows only the required official destinations. The offline
  AppContainer cannot open the local proxy socket. Enabling general
  Internet access would defeat this restriction. Installing Claude Code
  on the host does not supply this boundary.
  Settings leaves existing plans visible and disables adding one when
  the connected Core does not offer it. A Windows desktop connected to
  a supported Linux Core can use that Core's sign-in. Claude API uses
  an API key and has separate billing. No plan falls back to it.
* Replaying untracked symbolic links requires Developer Mode or the
  Windows privilege to create links. Only relative links to existing
  local files and directories inside the clone are supported. Dangling
  targets and paths through other links are refused.
* Core scans the user temp directory on cold startup for private managed
  scratch roots older than seven days. A live lease prevents collection.
  For fixed scratch and attachments the owner must be absent and its
  parent accessible. Unmarked roots, reparse points and ambiguous entries
  are retained. Scans inspect up to 65,536 base entries, with limits of
  8,192 entries per directory and 65,536 entries per managed tree.
* Applying a confirmed file improvement requires a local fixed NTFS
  drive with Transactional NTFS (TxF) available. Microsoft has deprecated
  TxF. Unsupported volumes or conflicts with open editors can prevent
  an apply. The app never retries with a nontransactional write.
* The Windows artifact is unsigned. Live provider sign-in
  and full interactive sessions require additional verification.
