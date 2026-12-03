# Team removal predecessor captures

Producer: `e172b25a207f7eaf5fe2aeb2acbd29bf8ea6293a` (main with #1334, schema v95), before Team removal. This recapture replaces the initial capture made on `17013bc7288e7bdd7b1e233a3708d0bbdde3a1c9` at the start of the task: #1334 added `implementation_worker` to saved descriptors. The only producer change was the test added by `capture.patch`. With the patch applied to that revision, point `TEAM_CAPTURE_OUT` at a new directory and run:

```sh
TEAM_CAPTURE_OUT=/path/to/new/directory \
  cargo test --locked -p runtime -F recovery-test-support \
  --test cache_preservation_e2e capture_before_team_removal -- --ignored
```

- `snapshot`: a normal Orchestrator receives a scripted `delegate` call with `task:null` and a retired category (so no child runs), sends the resulting error and waits. Stop and join before copying its DB. The real v95 saved snapshot and resume intent hold the old descriptor, effective ToolSpecs and history.
- `planned`: the same scenario in its own runtime, captured with the production expected-member, permissions and tool snapshot paths, committed and armed before adoption. The recipe still has `team:null` when the old build computes the evidence. The fixture exercises a protocol-matched handoff, not preflight across protocols 16 and 17.
- `openai-compatible/team`: actual old Orchestrator and Worker of a durable Team. The coordinator's description and the worker's extra tools are present in the requests; the database contains their corresponding non-restorable snapshots.

`run.sqlite` is a consistent SQLite `VACUUM INTO` copy, and `requests.json` comes directly from the input-derived mock's recorded HTTP bodies. No files were edited after capture, and no credentials or provider traffic were used.
