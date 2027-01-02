# Publication readiness: decision record

This page records the decisions for making evorch public: license, contribution policy, the scope of the English-language change, and the distribution plan. It also lists the items that are not decided yet.

## 1. License

### Decision

evorch stays under `MIT OR Apache-2.0`, as set by `license` in the workspace `Cargo.toml`. The root has `LICENSE-MIT` and `LICENSE-APACHE`. There is no Contributor License Agreement; contributions are inbound = outbound (see `CONTRIBUTING.md`).

The user-facing Nix package outputs declare `meta.license` as MIT and Apache-2.0.

### Components with their own license

| Component | License | Where the license text is | Status |
|---|---|---|---|
| `crates/apply-patch` (port of `codex-rs/apply-patch` from openai/codex) | `Apache-2.0` only (`license` in its `Cargo.toml`) | `crates/apply-patch/LICENSE-APACHE` | Present |
| Inter font (`crates/gui/assets/fonts/InterVariable.ttf`) | SIL Open Font License 1.1 | `crates/gui/assets/fonts/Inter-LICENSE.txt`; `README.md` in the same directory | Present and listed in `THIRD_PARTY_NOTICES.md` |
| oh-my-pi (Cursor provider and parts of the Claude provider) | MIT | `crates/providers/src/provider/cursor/OMP-LICENSE`; `OMP-NOTICE.md` | Present and listed in `THIRD_PARTY_NOTICES.md` |
| Vendored egui crates (`vendor/`) | MIT OR Apache-2.0 | `LICENSE-MIT` and `LICENSE-APACHE` in each vendored crate | Present and listed in `THIRD_PARTY_NOTICES.md` |
| CEF / Chromium (binary distribution) | CEF: BSD-3-Clause; Chromium third-party licenses | `LICENSE.txt` and `LICENSES.chromium.html` in the pinned CEF distribution | Present in the distribution and listed in `THIRD_PARTY_NOTICES.md` |

### Apache-2.0 NOTICE obligation for `crates/apply-patch`

- The upstream project, openai/codex, has a `NOTICE` file. At the revision recorded in `crates/apply-patch/UPSTREAM.md` (`7c568b331b9e0810ae7164f4bd680cec5f69f2fc`) it reads:

  ```text
  OpenAI Codex
  Copyright 2025 OpenAI

  This project includes code derived from Ratatui (https://github.com/ratatui/ratatui), licensed under the MIT license.
  Copyright (c) 2016-2022 Florian Dehau
  Copyright (c) 2023-2025 The Ratatui Developers
  ```

- Because the upstream has a NOTICE file, Apache-2.0 section 4(d) applies: a derivative work must carry the attribution notices from that NOTICE that pertain to the derivative work.
- The root `NOTICE` reproduces the upstream NOTICE text. We compared it with the upstream file at the pinned revision, and the text is identical.
- `crates/apply-patch/NOTICE` carries the `OpenAI Codex / Copyright 2025 OpenAI` attribution. The Ratatui attribution covers Ratatui-derived code in the Codex TUI, which is not part of `crates/apply-patch`, so section 4(d) does not require it in the crate.
- Apache-2.0 section 4(b): the ported files under `crates/apply-patch/src/` and `tests/` carry a header that names the upstream path and revision and states that the file was modified. The files that have no upstream counterpart (`src/fs.rs`, `src/targets.rs`, `tests/commit.rs`, `tests/engine.rs`, `tests/link_chain.rs`, `tests/symlink_moves.rs`, `tests/target_binding.rs`) do not refer to Codex. Files that cannot carry a header (`assets/apply_patch.lark`, the scenario fixtures) are covered by `UPSTREAM.md` and `THIRD_PARTY_NOTICES.md`.

**Conclusion**: The NOTICE obligation exists and is already met by the root `NOTICE` and `crates/apply-patch/NOTICE`. No new NOTICE file is needed.

## 2. Contribution policy

`CONTRIBUTING.md` sets these rules:

- Contributions are welcome whether the contributor is human or AI.
- Bug reports and pull requests that fix bugs are welcome.
- New features start with an issue. The approach is agreed in the issue before implementation.
- A feature the owner (`@turtton`) does not use: the proposer opens the pull request and maintains the feature afterwards. Bug reports for that feature mention the responsible contributor. If the responsible contributor does not respond to a mention within one month, the feature is removed.
- New issues, pull requests, commit messages and documents are written in English.

The English templates are `.github/ISSUE_TEMPLATE/bug_report.md`, `.github/ISSUE_TEMPLATE/feature_request.md` and `.github/pull_request_template.md`. They use only the labels that already exist in the repository (`bug`, `enhancement`). No labels were created.

The root `SECURITY.md` explains private vulnerability reporting and the supported-version policy.

The one-month rule is read as follows: when the responsible contributor is mentioned on a bug report and does not respond within one month of that mention, the feature is removed.

## 3. Scope of the English-language change

Target: outward-facing material, which is the README, `CONTRIBUTING.md`, the templates, the messages CI posts on pull requests, and new issues, pull requests, commits and documents. The user-facing documents under `docs/` and `AGENTS.md` / `CLAUDE.md` are included. `docs/dev/` and `docs/adr/` are not translated. The CI messages under `scripts/` are handled in a separate pull request.

Findings and actions:

- Only the files below contained Japanese prose. The other `docs/` files outside `docs/dev/` and `docs/adr/` were already English.
  - `docs/README.md`: the descriptions of the ADR index entries.
  - `docs/product/mission.md`, `docs/product/overview.md`, `docs/product/roadmap.md`: translated; the `docs/product/` directory was removed on 2026-12-19.
- `AGENTS.md` and `CLAUDE.md` contain no Japanese on `main`, so they were not changed.
- `docs/config/evorch-config-v3.schema.json` contains no Japanese.
- Links and anchors: before `docs/product/` was removed on 2026-12-19, the heading `Orchestrator と delegation` in `docs/product/overview.md` became `Orchestrator and delegation`. The links to it in `docs/dev/design-rationale.md` and in `docs/adr/0022-parent-child-tree-addressing-and-nested-delegation.md` were updated to the new anchor. That ADR change is one line; the rest of `docs/adr/` is untouched. No other link to a Japanese anchor was found.
- `docs/dev/clarifications/open.md` was removed together with its link from the docs index, because it was the record of the removed intent-cli queue.

## 4. Distribution

- **First public release: Nix flake only.**
- **Later: GitHub Releases with an AppImage, and `cargo install`.** Both start after the GitHub integration work in another lane is complete. The AppImage release includes the third-party notices for CEF / Chromium and Inter. Tracked in two GitHub issues owned by @turtton.
- **macOS**: out of scope for this plan. The owner handles it separately.

## 5. Cache configuration

- The public flake and OCI pod image remove the personal `home` Attic substituter and its key; `https://attic.taile2777.ts.net/evorch` and its `evorch` key are the only Attic cache configured (the pod image also retains `cache.nixos.org`).

## 6. Open items found during this review

The following item has since been resolved:

- The Inter font (SIL OFL 1.1) is listed in `THIRD_PARTY_NOTICES.md`; its license text is in the repository.
