# Screenshots

Images that the top-level [README.md](../../../README.md) displays. They are product screenshots,
committed here. Review screenshots are not committed; attach them to the pull request instead
([AGENTS.md](../../../AGENTS.md)).

## Shot list

The shots draw the real GUI from a committed fixture. The threads, lanes, subagents and messages
are the author's real session, translated or paraphrased into English, with ids replaced. Every
number and state comes from `crates/gui/visual-support/readme/measured.json`: answers of the
author's running core to the same read-only queries the GUI sends, each with the time it was
retrieved. They are not one snapshot. A wall time that was still running is shown as retrieved. The
quota bars are the value the user gave, with the time it was recorded. Provider profile names are
replaced by neutral ones. A value the core did not return stays a dash. The subagent transcripts are
short English paraphrases. The role chains and routes are the author's settings, read from the
running core's read-only settings query. One exception to the measured values: blocked and other
non-in-progress plan nodes, and the states in the plan history, are shown as completed at the user's
request; in-progress states are unchanged. The plan history is real: one page of it ending at the
revision of the committed tree, read later than the other values, without descriptions, results,
blockers or run ids. Its times of day are drawn in UTC. The plan is a dummy plan, and its titles are from the real plan. Its in-progress tasks
are listed first, so that one screenful shows all of them (they are spread over the real order).

Every shot draws the same 1280×800 window at twice the pixel density (2560×1600) in the
`graphite` theme. `overview.png` keeps the whole window. Each feature shot keeps only the parts of
it that its README text describes, cut along the rects the GUI drew them at (the dock's panes, and
the status line, plan band, subagent card, footer and Model Settings modal) and put side by side or
one above the other on the canvas colour with a 24 px gap. The crop is code in
`crates/gui/visual-support/readme.rs` (`parts`, `render`); no pixel position is written down.

Before drawing, the scenarios arrange the window as a person could: they fold leaves the shot does
not need, drag the Agents list until two subagent cards are whole (`subagents-and-lanes`,
`overview`) and widen the Plan pane (`plan`). `subagents-and-lanes` also drops the blank rows under
the longer pane. `plan` keeps the tree down to a whole task row and, under it, the History heading
with its five newest rows. `role-agents` leaves out the strip where the role's Advanced fold is half
scrolled out of view and puts the modal's footer right below the rest. `usage` ends above the Request
health chart, which does not fit the window.

| File | Size (px) | What the shot must show | Scenario (`--set readme`) |
| --- | --- | --- | --- |
| `overview.png` | 2560×1600 | The whole window: the lead thread with several lanes in the sidebar, its conversation and plan band, and the Agents tab with two whole subagent cards. The lower left leaf is folded. | `overview` |
| `subagents-and-lanes.png` | 1311×1237 | The sidebar, with the lead thread and its lanes, beside the Agents pane with two whole subagent cards, each with its status, and a transcript pane. | `subagents-and-lanes` |
| `cache-tps-ttft.png` | 1158×358 | A finished subagent card with cost, cache hit rate, TPS, TTFT and wall time, above the status line with the cache hit rate, TPS and TTFT of the latest request next to their averages. No minimum value is required. | `cache-tps-ttft` |
| `plan.png` | 1007×1243 | The plan band above the Plan tab, of a dummy plan with its original in-progress tasks retained and other tasks shown as completed at the user's request: all in-progress tasks, the first completed ones and the five newest rows of the plan history, with states replaced the same way. | `plan` |
| `role-agents.png` | 2212×1485 | The Model Settings modal on the Agent Roles tab, with its footer and without the Advanced fold, with every role (core agents, specialists and system roles) and its model chain from the author's settings. | `role-agents` |
| `usage.png` | 1545×1421 | The Usage tab, Overview over the last 7 days down to the Token activity chart, above the footer with the cost of today and the remaining quota: Codex 7d, OpenCode Go 5h, Weekly and Monthly, all at 100% (the value the user asked for on 2027-01-02). | `usage` |

## How the shots are made

1. Write `crates/gui/visual-support/readme/inputs.json` (English structure, paraphrased messages,
   model chains, the quota reading and where it came from) and, outside the repository, a local
   table that maps the real thread and run ids to the synthetic keys. The quota source is written
   as `user-provided quota reading`. The local table and every other real id stay out of commits.
2. Build `crates/evorch/examples/readme_measurements.rs` and run it against the core that is
   already running (it never starts or stops a core, changes settings or calls a provider). It
   writes `measured.json` and, outside the repository, the plan titles to translate. The plan history
   is that of the plan thread at the revision of the tree; `--history-to <revision>` reads it for a
   tree measured earlier. The history of the committed fixture was added that way: check that the
   task ids of the new run name the same titles, then copy `plans.lead.history` into
   `measured.json`, and apply the completed states of the dummy plan to it.
3. Translate the plan titles into `inputs.json`.
4. Spot-check representative numbers in the events database with a read-only
   `sqlite3 'file:<db>?mode=ro'` and explain every difference. The criterion is no implausible
   numbers, not an exact match.
5. Run `scripts/readme-screenshots/capture.sh` to draw, crop and write the six PNGs. In a clean
   checkout, `scripts/readme-screenshots/capture.sh --check` redraws them and compares them with
   the committed ones; it writes nothing.
6. Before each commit, search the added lines, the README fixture, the `texts --set readme` output
   and the pull request text for real ids, credentials, personal paths and untranslated original
   text, and look at each PNG.
7. A person reviews each new or changed PNG in the pull request before it is merged. The script
   does not merge anything by itself.

`capture.sh` needs:

- **P1** Nix with flakes. It uses `$NIX`, else `nix` on `PATH`, else the newest
  `/nix/store/*-nix-<version>/bin/nix`.
- **P2** The repository's dev shell (cargo, bash, coreutils, git), for example through
  `.agents/skills/sandbox-build/scripts/with-dev-env.sh`.
- **P3** One network access the first time, if the Nix store does not have the IPA font yet.

It takes jq, fontconfig, the IPA font and the software Vulkan driver from the nixpkgs revision in
`flake.lock`, and never uses a `jq` from `PATH`. `IPAG_SHA256` in the script is the pinned font's
SHA-256. `NIX`, `JQ`, `FC_MATCH_DIR`, `VK_DRIVER_FILES`, `FONT_FILE` and `CAPTURE_BIN` replace what
the script resolves (`--check` refuses `FONT_FILE` and `CAPTURE_BIN`); `KEEP_WORK=1` keeps the work
directory. Run only one cargo build or test at a time.

When a screen changes, capture again and review the difference in the same pull request. A broken
or stale shot is caught by that review, and `--check` reports one that no longer matches the
fixtures.
