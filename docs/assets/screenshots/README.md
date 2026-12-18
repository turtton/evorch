# Screenshots

Images that the top-level [README.md](../../../README.md) displays. They are product screenshots,
committed here. Review screenshots are not committed; attach them to the pull request instead
([AGENTS.md](../../../AGENTS.md)).

## Shot list

All shots use a synthetic fixture, not a real account or real project data. Capture each one in
the same window size and theme (`graphite`), and show no personal paths, keys or thread text.

| File | What the shot must show | Demo state (start point) |
| --- | --- | --- |
| `subagents-and-lanes.png` | The Orchestrator with two or more subagents and at least one lane running in parallel, with status for each. | `workspace-conversation`, extended with a lane and a subagent |
| `cache-tps-ttft.png` | A finished run with a high prompt cache hit rate, TPS and TTFT visible in the footer or run header. The values come from a measured run. | New scenario; no existing one shows these values |
| `plan.png` | A thread's plan with completed, in-progress and pending steps. | New scenario; no existing one shows a plan |
| `role-agents.png` | The Agent roles tab with the Orchestrator, Explorer, Planner, Worker and Reviewer assigned to models. | `settings-models` (Agent roles tab) |
| `usage.png` | Usage and cost for the current thread or project, with a provider's remaining quota. | New scenario; no existing one shows usage |

## How the shots are made

- The shots are captured by script from the synthetic fixture in
  `crates/gui/visual-support/scenarios.rs`, through the `core_client_capture` binary. The old
  `--demo` flag is refused by the current GUI, so do not use it. A capture writes a PNG and a
  manifest next to it, so a changed screen can be compared pixel by pixel.
- A person reviews each new or changed PNG in a pull request before it is merged. The script does
  not merge anything by itself.
- When a screen changes, capture again and review the difference in the same pull request. A
  broken or stale shot is caught by that review, not by the script.
