# Planner predecessor captures

Producer: `55f4f0b4` (main, #1568), the build before a Planner could hold a dedicated scratch (#1550). The only producer change is `capture.patch`: the test, and the fixture executor holding the standard tools and the web tools as a build does, so the saved restart metadata names the tools of a real build. With the patch applied to that revision, point `PLANNER_CAPTURE_OUT` at a new directory and run:

```sh
PLANNER_CAPTURE_OUT=/path/to/new/directory \
  cargo test --locked -p runtime -F recovery-test-support \
  --test cache_preservation_e2e capture_before_planner_scratch -- --ignored
```

- `snapshot`: an interactive Orchestrator delegates a Planner child (`read` once, then the plan). The child finishes, the parent takes the report and is stopped, so the DB holds the real saved Planner (a descriptor without any scratch mark, its read-only catalog and its System) next to its parent.
- `planned`: the same pair with an idle (Waiting) Planner, captured with the production expected-member, permissions and tool snapshot paths for both runs, committed and armed before adoption.

`run.sqlite` is a consistent SQLite `VACUUM INTO` copy, and `requests.json` comes directly from the input-derived mock's recorded HTTP bodies. No files were edited after capture, and no credentials or provider traffic were used.
