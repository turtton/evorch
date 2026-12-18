# Release procedure

This page describes how evorch is released: the version scheme, the tags that mark release candidates, how a tag is trusted, and the steps an operator runs on the host. The decision is in [ADR 0011](../adr/0011-release-and-diagnostics-ops.md).

## 1. Status

- **Local scripts** (`scripts/release/`): available after the U2 PR is merged. Until then, the commands in section 6 do not exist.
- **Weekly job**: planned for a later unit; until that unit is merged, no v tags, Releases or bump PRs are created.

## 2. Flow

1. **build-and-tag**: the operator builds a commit of `main` on the host and creates a signed run tag (`run/<SHA>`).
2. **Soak**: the build is used for at least 24 hours.
3. **mark-candidate**: the operator creates a signed candidate tag (`candidate/<TS>`) on the same commit.
4. **(planned) Weekly job**: selects a candidate, creates the `v<YYYY.M.D>` tag and a GitHub Release.
5. **Bump PR**: after publication, updates the workspace version and `CHANGELOG.md`.

## 3. Versioning

- Versions use CalVer `YYYY.M.D` without zero padding. Cargo rejects leading zeros in version numbers.
- The version is the UTC date of publication. CI decides it.
- The v tag is placed on the candidate commit.
- The bump PR runs after publication. Until it merges, the workspace version and `CHANGELOG.md` still show the previous release. So a published binary may report the previous version. Its exact source is identified by its tag and by `EVORCH_BUILD_REV`, which the flake sets to the short revision of the build.
- Finer rules are defined together with the weekly job.

## 4. Tags

| Kind | Name | Message (LF-separated, one line each, in this order, no other lines) | Tagger date |
|---|---|---|---|
| run | `run/<40-digit SHA>` | `evorch run` / `sha <SHA>` / `built-at <TS>` / `out <store path>` | same as built-at |
| candidate | `candidate/<TS>` | `evorch candidate` / `sha <SHA>` / `built-at <TS of the run>` | same as the TS in the name |
| release (planned) | `v<YYYY.M.D>` | — | — |

- `TS` is `YYYYMMDDTHHMMSSZ` in UTC. Sorting TS strings lexically sorts them by time.
- run and candidate tags are annotated and signed. No other form is accepted.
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

**`scripts/release/build-and-tag.sh [--rev REV]`** (`REV` defaults to `origin/main`)

1. Checks the arguments, `origin` and the signing setup.
2. Fetches `main` with `git fetch --no-tags --no-write-fetch-head origin +refs/heads/main:refs/remotes/origin/main`. It accepts only a commit reachable from `main` and resolves it to a 40-digit SHA. `.`, `path:…`, tree IDs and other non-commit values are rejected.
3. Checks the existing run tag, if any, on the remote and locally. If it passes, the script reports `exists` and builds nothing.
4. Builds `github:turtton/evorch/<SHA>#default` with `nix build --no-link --print-out-paths`. The working tree is not used. Immediately after the build succeeds, records the current UTC time as built-at in the TS format from section 4.
5. Creates the signed annotated tag `run/<SHA>` with `git tag -s` and the tagger date set to built-at. Then pushes it with `git push --no-follow-tags origin "<signed object>:refs/tags/run/<SHA>"`. The push never uses force.
6. Checks the pushed tag with `rel_validate_tag`. The result must be accepted, and the accepted object must be the one this run created.

Output on stdout: `sha <SHA>`, `out <store path>` (only when created), and `created` or `exists`, followed by `run/<SHA>`.

**`scripts/release/mark-candidate.sh --rev REV [--yes]`**

1. `--rev` is required. Sets up like build-and-tag, and checks that `REV` is a commit reachable from `main`.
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
- **F3**: Exit code 2, or a query failed. Run the command again.
- **F4**: A concurrent run won the race. Wait until the other run finishes, then run the command again.
- **F5**: The soak period is not complete, or built-at is in the future. Wait, or check the system clock.
- **F6**: A candidate name collided within the same second. Run the command again.
- **F7**: Right after the push, the remote tag was replaced by an object other than the one this run signed. The script changes no ref. Check by hand who replaced the tag.

## 8. Weekly job (planned)

A weekly GitHub Actions job is planned. It will select a candidate, publish it under a `v<YYYY.M.D>` tag with a GitHub Release, and open the bump PR. It is not implemented. The selection rules and the GitHub settings it needs (rulesets, app and so on) will be documented together with its implementation.
