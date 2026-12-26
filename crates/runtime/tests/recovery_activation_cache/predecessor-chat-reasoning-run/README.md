# Chat reasoning predecessor captures

Producer: `7fc8ce3c6ec7ab63b33c045ce1c2fe52f3595903` (main, the base of the change that added the replay marker to reasoning blocks). The only producer change is `capture.patch`: the `with_chat_reasoning` and `with_extra_tool_call` mock helpers (as in `crates/mock-openai/src/scenario.rs` of this change) and an `#[ignore]` test. With the patch applied to that revision (`git apply --unidiff-zero capture.patch`, as it has no context lines), point `REASONING_CAPTURE_OUT` at a new directory and run:

```sh
REASONING_CAPTURE_OUT=/path/to/new/directory \
  cargo test --locked -p runtime -F recovery-test-support \
  --test cache_preservation_e2e capture_chat_reasoning_before_replay_marker -- --ignored
```

- `deepseek/` and `kimi/`: a Worker chat on `deepseek-v4-pro` / `kimi-k3` over Chat Completions. The first response is a reasoning `R1` with two tool calls (`call-a`, `call-b`); after their results the second response is a reasoning `R2` with the text `first answer`. The run is stopped and joined while waiting for input, then its database is copied. It holds the real saved history, whose reasoning blocks have no `replay` key.
- `requests.json` is the two HTTP bodies the producer sent, taken from the input-derived mock. `deepseek` carries no `reasoning_content` (that build sends it to Kimi/Moonshot models only) and `kimi` carries `R1`.

`activation.sqlite` is a consistent SQLite `VACUUM INTO` copy. No files were edited after capture, and no credentials or provider traffic were used.

The successor test that reads them is `a_chat_saved_before_the_marker_resumes_on_the_same_wire_prefix` in `../reasoning_replay.rs`. It compares the tools of the recorded request byte for byte, so a later change to a tool schema or description has to be mirrored there the way the other `predecessor-*` captures are (see `take_rewritten_wire`).
