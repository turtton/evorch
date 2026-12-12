# A Codex run saved by the release before Sign in with ChatGPT

## Origin

- Producer: **12f1814a36cde6c4b5c77c905ba5e0899b2987e7** (`origin/main`, the release this migration branched from and merged), in a detached worktree that was removed afterwards. Neither this change nor any code of it ran when the files were written.
- Scenario: the old build's own `Live` harness of `encrypted_reasoning_cache/codex.rs` (a persisted Worker on the Codex wire, route `work`, model `mock-model`, a scripted mock endpoint): the worker reads through the scripted `read` tool (a tool call and its result), then answers "first answer", and waits. Nothing was edited, re-serialised or re-identified afterwards. No credentials are involved.
- `activation.sqlite`: `VACUUM INTO` of the live database after the worker reached `Waiting` (a consistent copy). The run is `run-1`. Its saved reasoning items carry the old replay scope: the old endpoint's fingerprint and the bare account identity `acc`.
- `requests.json`: the two HTTP requests that build sent, in order (the tool call request and the final-answer request): the path (`/backend-api/codex/responses`), which of the legacy headers were present, and the body (flat top-level `tools`).
- `capture.patch`: the only change to the old build, a throwaway `#[ignore]`d test; run with
  `OLD_FIXTURE_OUT=<dir> cargo nextest run -p runtime --features recovery-test-support --test cache_preservation_e2e --run-ignored only dump_old_codex_run`.

## Reading it

`migration.rs::a_run_the_previous_release_saved_continues_unchanged_after_the_update` copies the database, reads the saved run, restarts this release on it and sends the next messages. The old request's body is the independent record of what the previous release sent: the test allows only the tools' container (flat to one `functions` namespace, same definitions in the same order), the reasoning items before the boundary, and the new messages to differ.
