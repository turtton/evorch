# Release procedure

This page describes how evorch is released: the version scheme, the tags that mark release candidates, how a tag is trusted, and the steps an operator runs on the host. The decision is in [ADR 0011](../adr/0011-release-and-diagnostics-ops.md).

## 1. Status

- **Local scripts** (`scripts/release/`): available (U2).
- **Weekly workflow** (`.github/workflows/release.yml`, scripts in `scripts/release/ci/`): implemented. Complete the GitHub settings in section 9 before the first real (scheduled or `dry_run=false`) run. Until the first candidate is published, a run only reports "No candidate"; no v tag, Release or bump PR is created.

## 2. Flow

1. **build-and-tag**: the operator builds a commit of `main` on the host and creates a signed run tag (`run/<SHA>`).
2. **Soak**: the build is used for at least 24 hours.
3. **mark-candidate**: the operator creates a signed candidate tag (`candidate/<TS>`) on the same commit.
4. **Weekly workflow**: selects the newest candidate, creates the `v<YYYY.M.D>` tag and a GitHub Release (section 8).
5. **Bump PR**: after publication, the workflow opens a PR that updates the workspace version and `CHANGELOG.md`. A person merges it.
6. **Prune**: the workflow deletes run tags older than 56 days.

## 3. Versioning

- Versions use CalVer `YYYY.M.D` without zero padding. Cargo rejects leading zeros in version numbers.
- The version is the UTC date of publication. CI decides it.
- The v tag is placed on the candidate commit.
- The bump PR runs after publication. Until it merges, the workspace version and `CHANGELOG.md` still show the previous release. So a published binary may report the previous version. Its exact source is identified by its tag and by `EVORCH_BUILD_REV`, which the flake sets to the short revision of the build.
- **Which date**: the workflow reads the UTC date once, before it fetches anything (V). It reads the date again before it creates the tag and before it creates the Release. If the date differs from V, it stops without going on (F13).
- **Which candidate**: only the newest candidate (the greatest name) is considered. If it is the commit of the last published release, or an ancestor of it, there is nothing to publish: the run succeeds with "No candidate" and reports anything odd as a warning. If it is not valid, the run fails (F8); it never falls back to an older candidate.
- **Order**: the candidate commit must descend from the last published release (F8 otherwise). V must be later than the last release (F10): at most one release per UTC day.
- **Reuse of a v tag**: an existing `v<V>` without a Release is reused only if it is a lightweight tag on the candidate commit. Any other tag or draft without a Release stops the run (F9).

## 4. Tags

| Kind | Name | Message (LF-separated, one line each, in this order, no other lines) | Tagger date |
|---|---|---|---|
| run | `run/<40-digit SHA>` | `evorch run` / `sha <SHA>` / `built-at <TS>` / `out <store path>` | same as built-at |
| candidate | `candidate/<TS>` | `evorch candidate` / `sha <SHA>` / `built-at <TS of the run>` | same as the TS in the name |
| release | `v<YYYY.M.D>` | — (lightweight tag; it has no message) | — |

- `TS` is `YYYYMMDDTHHMMSSZ` in UTC. Sorting TS strings lexically sorts them by time.
- run and candidate tags are annotated and signed. No other form is accepted.
- The v tag is a lightweight tag. The workflow creates it through the refs API on the candidate commit. It is never moved or deleted automatically.
- **Message check**: when reading the message from the GitHub tag API, remove only a trailing part that is exactly equal to `.verification.signature`. If the message has no such trailing part, the rule applies to the whole message. The remaining text must match the format above exactly, including the final newline. Lines beginning with `-----BEGIN` are never used to cut the message.

## 5. Trust

A tag is accepted only when all of the following hold (`rel_validate_tag` in `scripts/release/lib.sh`):

1. The remote has both `refs/tags/<name>` and its peeled form `refs/tags/<name>^{}`, and the peeled value is the target commit. A lightweight tag (commit only), or a missing tag, is rejected.
2. The GitHub tag API returns a tag object whose SHA, tag name, object type (commit) and object SHA match the expected values.
3. `verification.verified` is `true`.
4. The signature is OpenPGP or SSH. S/MIME signatures are rejected.
5. The tagger email exactly matches `top.gear7509@turtton.net` (`REL_TRUSTED_EMAIL` in `scripts/release/lib.sh`).
6. The message matches the format in section 4, and its `sha` is the target commit. For a run tag, the name is `run/<SHA>` and the tagger date equals built-at, which is not in the future. For a candidate tag, the tagger date equals the TS in the name, and built-at + 24 hours ≤ tagger date ≤ now.

The result is 0 (accepted), 1 (rejected) or 2 (the query failed; the check stopped without a verdict).

**What acceptance establishes**

- **GPG**: a key that GitHub had registered at verification time, for an account that has the trusted email as a verified address, signed the tag object: its target, name, tagger, and message.
- **SSH**: only that GitHub verification succeeded, the signature method is SSH, and the tagger email matches the trusted email. The check does not claim that the SSH key and the email belong to the same account (R2).

**Residual risks**

- **R1**: Any key or account that can produce an accepted signature passes. The host agent can also use the commit signing key, so a signature cannot show whether the operator or an agent created the tag. The procedure relies on the operator running it on the host terminal (section 6).
- **R2**: For SSH, the check does not establish that the signing key and the tagger email belong to the same account. The documentation does not confirm this.
- **R3**: It is not confirmed whether GitHub's persistent verification records apply to tags. If they do, an accepted tag stays accepted after its key is removed, so a suspicious tag must be deleted by hand. If they do not, existing tags fail verification and processing stops.
- **R4**: If the trusted email moves to another account (for example, after the domain is lost), keys of that account pass.
- **R5**: If GitHub's verification is defective, a wrong accept or reject can happen. If the API is unavailable, the check stops with code 2.

## 6. Local operation

Run these commands on the operator's host terminal. Do not run them from a sandbox or from an agent. They need the host's nix daemon, signing key, `gh` authentication, and network access.

**Before first use**

- `origin` points to `github.com/turtton/evorch`, over `https://`, `git@` or `ssh://`, with or without `.git`. The check uses the configured URL, not an `insteadOf` rewrite.
- The committer email is verified on the GitHub account, and the signing key is registered to the account. For GPG, the signing key also has that email as an identity.
- `gpg.format` is unset, `openpgp`, or `ssh`. The signing key is configured.
- Before marking a candidate, the commit's `ci` and `nix-build` checks are `success`.

**`scripts/release/build-and-tag.sh [--rev REV] [--print-evorch]`** (`REV` defaults to `origin/main`)

1. Checks the arguments, `origin` and the signing setup.
2. Fetches `main` with `git fetch --no-tags --no-write-fetch-head origin +refs/heads/main:refs/remotes/origin/main`. It accepts only a commit reachable from `main` and resolves it to a 40-digit SHA. `.`, `path:…`, tree IDs and other non-commit values are rejected.
3. Checks the existing run tag, if any, on the remote and locally. If it passes, the script reports `exists` and builds nothing by default. With `--print-evorch`, it builds `#evorch` for the same commit without touching `./result`.
4. Builds `github:turtton/evorch/<SHA>#default` with `nix build --out-link <repository root>/result --print-out-paths`. The working tree is not used. `./result` then points to that build (a nix GC root, ignored by Git). When step 3 reports `exists`, the link is not touched. Immediately after the build succeeds, records the current UTC time as built-at in the TS format from section 4.
5. Creates the signed annotated tag `run/<SHA>` with `git tag -s` and the tagger date set to built-at. Then pushes it with `git push --no-follow-tags origin "<signed object>:refs/tags/run/<SHA>"`. The push never uses force.
6. Checks the pushed tag with `rel_validate_tag`. The result must be accepted, and the accepted object must be the one this run created.

Output on stdout: `sha <SHA>`, `out <store path>` (only when created), and `created` or `exists`, followed by `run/<SHA>`. With `--print-evorch`, it additionally builds `github:turtton/evorch/<SHA>#evorch` using `nix build --no-link --print-out-paths` after the tag step succeeds and prints `evorch <store path>`. If that build fails or does not print exactly one store path, the command exits 1 and leaves the accepted tag in place.

**`scripts/release/mark-candidate.sh [--rev REV] [--yes]`**

1. Sets up like build-and-tag, and checks that `REV` is a commit reachable from `main`. Without `--rev`, `REV` is the commit of the newest annotated run tag on the remote, by tagger date (built-at); the tag objects are fetched without writing local refs. If that tag is refused or too young, the script stops and never falls back to an older run tag.
2. Requires the run tag for `REV` to pass the check, and reads its built-at.
3. Takes the current UTC time as N. Stops unless built-at ≤ N and built-at + 24 hours ≤ N.
4. Names the tag `candidate/<TS(N)>`. Stops if a local tag with that name exists.
5. Shows the SHA, the subject, built-at and the elapsed time, and asks for confirmation. `--yes` skips the prompt. An answer other than yes, or end of input, stops the command.
6. Creates the signed candidate tag with the tagger date N, pushes it as in build-and-tag, and checks the result.

Output on stdout: `created candidate/<TS>` on success.

**Exit codes (both scripts)**

- **0**: the target tag exists on the remote and passes the check. For `created`, the accepted object is the one this run signed.
- **1**: rejected, a state mismatch, or a failure. Nothing is written, or only the local object this run created is deleted. Two cases are exceptions: after a push, a tag that fails the check stays on the remote (F2), and after a push, a tag replaced by another object is left unchanged (F7).
- **2**: bad arguments, environment, or a failed query.

**Local tags and signing**

The scripts never overwrite, force-fetch or delete a local tag that they did not create. If a local tag with the same name exists and differs from the one the remote accepted, the script stops (F1). It deletes only the object it created itself, and only after checking that the object ID still equals the one it created.

If signing fails, the script creates no new ref. It never falls back to an unsigned tag, a lightweight tag or another signing method, and it never bypasses a signing failure.

**pre-push hook**

When a push contains only tags (creating or deleting them), the pre-push hook skips clippy. Any other push runs clippy as before. Do not bypass the hook with `--no-verify`.

## 7. Manual fixes

The scripts print the F number of the matching fix in their error messages.

- **F1**: A local tag with the same name exists. Inspect it with `git cat-file -p <ref>`, delete it with `git tag -d <name>`, then run the command again.
- **F2**: The remote tag fails the check. Fix the cause. Delete the remote tag with `git push origin :refs/tags/<tag>` and the local tag with `git tag -d <tag>`, then run the command again.
- **F3**: Exit code 2, or a query failed. Run the command again. The weekly workflow also prints F3 when a request failed or when a candidate or tag changed while it ran: run the workflow again.
- **F4**: A concurrent run won the race. Wait until the other run finishes, then run the command again.
- **F5**: The soak period is not complete, or built-at is in the future. Wait, or check the system clock.
- **F6**: A candidate name collided within the same second. Run the command again.
- **F7**: Right after the push, the remote tag was replaced by an object other than the one this run signed. The script changes no ref. Check by hand who replaced the tag.

The weekly workflow (section 8) prints these. Delete tags and branches only as an admin. The workflow never deletes a v tag, a candidate tag, a Release or a bump branch.

- **F8**: The newest candidate is refused (not a valid annotated tag, a malformed name, not on `main`, `ci` and `nix-build` did not both succeed, or it does not descend from the last release). Mark a new candidate (section 6), or delete the refused candidate tag as an admin. A candidate is never skipped in favor of an older one.
- **F9**: A v tag and its Release disagree: a draft Release, a published Release without a tag, a v tag without a Release (other than a lightweight `v<V>` on the candidate commit), or the tag is not lightweight or does not point to the candidate. Check with `git ls-remote origin 'refs/tags/v*'` and `gh release list`. Delete the draft Release and the unpublished v tag as an admin (bypass the ruleset), then run the workflow again. Do not publish a leftover tag by hand.
- **F10**: The last release is from the same UTC day as this run (or from a later one). Run the workflow again on a later UTC day.
- **F11**: The bump branch or its commit is not as expected: the branch `release/bump-<T>` exists without an open PR, or the commit is not verified, its parent is not the fixed commit of `main`, or a ref or the PR head is not the commit. Close the PR, delete the branch `release/bump-<T>`, and run the workflow again.
- **F12**: The version of `main` is unexpected: the workspace version or the newest version in `CHANGELOG.md` is newer than the last release, or the workspace version is neither `0.1.0` (the initial state) nor a CalVer. Fix it with a PR.
- **F13**: The UTC date changed during a run.
  - (a) It stopped before the tag was created: nothing was written. Run the workflow again.
  - (b) It stopped after `v<V>` was created: the tag has no Release. Check `gh release view v<V>` reports "not found". Delete the tag as an admin (bypass the ruleset): `git push origin :refs/tags/v<V>`. Then run the workflow again. If it runs again without that, it stops with F9.

## 8. Weekly workflow

`.github/workflows/release.yml` runs `scripts/release/ci/*.sh` (they source `scripts/release/lib.sh`, so the trust check of section 5 is the same). All jobs run on `ubuntu-latest` with a 10 minute limit. The workflow has no permissions by default, and runs are serialized (`concurrency: release`, no cancellation).

**Triggers**

- `schedule`: Monday 00:00 UTC.
- `workflow_dispatch` with the boolean input `dry_run` (default `true`). The Run workflow button exists only once the workflow file is on the default branch.
- Writes need all of: the ref is `refs/heads/main`, and the run is scheduled or dispatched with `dry_run=false`. Any other run (another branch, `dry_run=true`) only runs the `preview` job.

**Jobs**

| Job | Runs when | Permissions | Does |
|---|---|---|---|
| `preview` | not a write run | `contents`, `checks`, `pull-requests`: read | `release.sh --dry-run`, `bump-pr.sh --dry-run`, `prune-runs.sh --dry-run` |
| `release` | write run | `contents`: write, `checks`: read | `release.sh` |
| `bump` | write run, after `release` | `contents`: read; the App token (below) | `bump-pr.sh` |
| `prune` | write run, independent of the others | `contents`: write | `prune-runs.sh` |

Every writing job starts with the guard step `Require refs/heads/main`, before any checkout, token or write. The `if` comparison of GitHub Actions ignores case, so a branch named `Main` would start the jobs; the guard fails them.

All scripts print one line `result ...` to stdout and append it to the job summary. Exit codes: 0 success (also when there was nothing to do), 1 refused or inconsistent (with an F number from section 7), 2 bad arguments, environment or a failed query.

**`release.sh [--dry-run]`**

1. Reads the UTC date V (before it fetches `main`). Lists the releases and the v tags.
2. No candidate, the newest candidate is not newer than the last release, or its commit is already released: warns about drafts, unpublished v tags and Releases without a tag (F9), prints "No candidate", `result no-candidate`, exit 0. Nothing is written.
3. Otherwise the newest candidate must pass: annotated tag with a well-formed name (F8), commit on `main`, `ci` and `nix-build` succeeded (check runs of the github-actions app) (F8), the trust check of section 5 (F8), the same tag object at each look (F3), no draft and no Release without a tag (F9), no v tag without a Release except a lightweight `v<V>` on the candidate (F9), descendant of the last release (F8), and V after the last release (F10).
4. `--dry-run` prints the full notes (stderr and job summary) and `result would-publish v<V> <SHA> <candidate>`.
5. Otherwise: look at the candidate tag again; read the date again (F13); create the lightweight tag `v<V>` with the refs API (unless it already exists on the candidate); check that the tag is lightweight and on the candidate (F9); read the date again (F13); `gh release create v<V> --verify-tag`; check the tag and the published Release; `result published v<V> <SHA>`. If a request failed but its effect is there, the script goes on after asking once; otherwise it stops.

The notes name the install command, the commit, the first-parent commits since the last release (up to 500) and a compare link. Follow-up work that adds assets or attestations (#1810, #1811) belongs between the tag check and `gh release create`. If it uses a draft Release, it must change how F9 treats drafts.

**`bump-pr.sh [--dry-run]`**

- Fixes the commit M of `origin/main` once and reads everything from the tree of M, never from the checked-out files: `Cargo.toml`, `Cargo.lock`, `CHANGELOG.md`, the members under `crates/`.
- T is the newest published version. Nothing published: `result no-release`. The workspace version and the newest `## <CalVer>` of `CHANGELOG.md` both equal T: `result up-to-date`. An open PR from a `release/bump-` branch: `result pending`. The initial state (version `0.1.0`, no `CHANGELOG.md`) counts as older than every CalVer; any other version that is not a CalVer is F12.
- New files: the workspace version in `Cargo.toml`, the `Cargo.lock` entries of the workspace members (the entries without a source that have the old version; external crates and path dependencies stay), and `CHANGELOG.md` (created with `# Changelog` when missing) with a section per published version newer than the newest one listed.
- `--dry-run` prints the diff and `result would-open release/bump-<T>`.
- Writes use the App token: create the branch `release/bump-<T>` at M (failure or an unknown result stops, F11); one `createCommitOnBranch` with `expectedHeadOid` M; check that the commit is verified, that its only parent is M and that the branch points to it (F11); `gh pr create`; check the PR head (F11). `result opened release/bump-<T> <URL>`. A person reviews and merges the PR.

**`prune-runs.sh [--dry-run]`**

- Considers `run/<40-digit SHA>` tags. A tag that passes the trust check and has built-at more than 56 days before now is deleted; others are kept (a tag that fails the check is reported as a warning).
- One `git push --no-follow-tags --force-with-lease=refs/tags/run/<SHA>:<verified tag object> origin :refs/tags/run/<SHA> ...`. A tag that changed in the meantime is not deleted. The result is read back from the remote. Nothing due: no push, `result prune 0`. Candidate and v tags are never touched.

## 9. GitHub settings

Complete these before the first real run. They are repository settings and cannot be set by the workflow.

1. **Tag rulesets** (Settings, Rules, Rulesets; target: tags). Bypass list: repository admins only.
   - `v*` and `candidate/*`: restrict updates and deletions. Creation stays allowed (the workflow creates `v*`, operators push `candidate/*`).
   - `run/*`: restrict updates only. The workflow deletes old run tags.
2. **Immutable releases**: enable them (Settings, General, Releases) before the first publication. A published Release then keeps its tag and assets.
3. **GitHub App** for the bump PR. Create it under Developer settings, GitHub Apps.
   - Repository permissions: Contents read and write, Pull requests read and write. Nothing else. No webhook.
   - Install it on `turtton/evorch` only.
   - Generate a private key. Add the repository variable `RELEASE_APP_CLIENT_ID` (the Client ID of the App) and the repository secret `RELEASE_APP_PRIVATE_KEY` (the PEM file). Nothing else uses them.
   - The commit the App makes through the GraphQL API is signed by GitHub and has to show as verified. The script refuses a commit that does not.
4. **Signing**: finish the setup that section 6 lists under "Before first use". Candidate tags are only accepted when the trust check of section 5 passes.

## 10. Dry run

1. **Before merging the U3 PR**: use a throwaway clone, never the clone you work in (`rel_fetch_main` updates `refs/remotes/origin/main`).

   Run it in a subshell: if the clone, the `cd`, the token or any script fails, nothing after that point runs and your own shell and clone stay untouched. Replace the branch name with the U3 branch if it differs.

   ```sh
   (
     set -eu
     branch=feat/release-weekly-workflow
     d=$(mktemp -d)
     git clone --branch "$branch" https://github.com/turtton/evorch.git "$d/e"
     cd "$d/e"
     GH_TOKEN=$(gh auth token)
     [ -n "$GH_TOKEN" ]
     export GH_TOKEN
     scripts/release/ci/release.sh --dry-run
     scripts/release/ci/bump-pr.sh --dry-run
     scripts/release/ci/prune-runs.sh --dry-run
   )
   ```

   Expected before the first candidate: `result no-candidate`, `result no-release`, and no `would-delete`. `release.sh` prints the notes and `bump-pr.sh` the diff to stderr. In a workflow the notes also go to the job summary, but the bump diff only to the step log.
2. **After merging**: `gh workflow run release.yml -f dry_run=true` and `gh run watch`. The `preview` job should pass, with "No candidate" in the summary. `--ref` does not prevent writes: `--ref main -f dry_run=false` publishes. Always pass `-f dry_run=true` for a preview.
3. **First publication**:
   1. Run `build-and-tag.sh` and use the build for at least 24 hours.
   2. Run `mark-candidate.sh`.
   3. Run the workflow with `dry_run=true`. Check `would-publish` and the notes in the summary.
   4. Wait for Monday's scheduled run, or run it with `gh workflow run release.yml -f dry_run=false` on `main`.
   5. Check the tag and the Release with `git ls-remote origin 'refs/tags/v*'` and `gh release view`.
   6. Review and merge the bump PR.

   Do not start a run shortly before or after 00:00 UTC (F13).
