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
quota bars are the author's own reading, with the time it was recorded. Provider profile names are
replaced by neutral ones. A value the core did not return stays a dash. The subagent transcripts are
short English paraphrases. The role chains and routes are the author's settings, read from the
running core's read-only settings query. One exception to the measured values: blocked and other
non-in-progress plan nodes are shown as completed at the user's request; in-progress nodes are
unchanged. The plan is a dummy plan, and its titles are from the real plan.

All shots are 2560×1600 (a 1280×800 window at twice the pixel density) in the `graphite` theme.

| File | What the shot must show | Scenario (`--set readme`) |
| --- | --- | --- |
| `subagents-and-lanes.png` | The lead thread with an open lane in the sidebar, the Lanes tab, and the Agents tab with two or more subagents, each with its status and a transcript pane. | `subagents-and-lanes` |
| `cache-tps-ttft.png` | The status line with the cache hit rate, TPS and TTFT of the latest request next to their averages, and a finished subagent card with cost, cache hit rate, TPS, TTFT and wall time. No minimum value is required. | `cache-tps-ttft` |
| `plan.png` | The plan band and Plan tab of a dummy plan with its original in-progress tasks retained and other tasks shown as completed at the user's request. The fixture does not load the plan history. | `plan` |
| `role-agents.png` | The Agent Roles tab with every role (core agents, specialists and system roles) and its model chain from the author's settings. | `role-agents` |
| `usage.png` | The Usage tab, Overview over the last 7 days, the cost of today in the footer, and the remaining quota: Codex 7d at 15%, OpenCode Go 5h, Weekly and Monthly at 100% (the author's reading of 2026-12-19). | `usage` |

## How the shots are made

1. Write `crates/gui/visual-support/readme/inputs.json` (English structure, paraphrased messages,
   model chains, the quota reading and where it came from) and, outside the repository, a local
   table that maps the real thread and run ids to the synthetic keys. The quota source is written
   as `user-provided quota reading`. The local table and every other real id stay out of commits.
2. Build `crates/evorch/examples/readme_measurements.rs` and run it against the core that is
   already running (it never starts or stops a core, changes settings or calls a provider). It
   writes `measured.json` and, outside the repository, the plan titles to translate.
3. Translate the plan titles into `inputs.json`.
4. Spot-check representative numbers in the events database with a read-only
   `sqlite3 'file:<db>?mode=ro'` and explain every difference. The criterion is no implausible
   numbers, not an exact match.
5. Run `scripts/readme-screenshots/capture.sh` to draw and write the five PNGs. In a clean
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
