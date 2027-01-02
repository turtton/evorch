# Third-party notices

evorch itself is licensed under either of the MIT license ([`LICENSE-MIT`](LICENSE-MIT))
or the Apache License 2.0 ([`LICENSE-APACHE`](LICENSE-APACHE)), at your option.
This file lists code and material in this repository that originates elsewhere,
where it lives, and under which license it is used.

## oh-my-pi (MIT)

- Upstream: <https://github.com/can1357/oh-my-pi>
- License: MIT. Copyright (c) 2025 Mario Zechner, (c) 2025-2026 Can Bölük,
  (c) 2026 Stencil Labs, Inc. Full text:
  [`crates/providers/src/provider/cursor/OMP-LICENSE`](crates/providers/src/provider/cursor/OMP-LICENSE).
- Used in the Cursor provider, `crates/providers/src/provider/cursor/` (protocol, wire
  format, OAuth, model routes, quota, error classification), adapted from
  revision `1263bcd83293946b445e0561fc49a464366f0ead`.
- The exact scope is described in
  [`crates/providers/src/provider/OMP-NOTICE.md`](crates/providers/src/provider/OMP-NOTICE.md).

## OpenAI Codex (Apache-2.0)

- Upstream: <https://github.com/openai/codex>. Copyright 2025 OpenAI.
- License: Apache License 2.0 ([`crates/apply-patch/LICENSE-APACHE`](crates/apply-patch/LICENSE-APACHE)).
  The upstream NOTICE is reproduced in the root [`NOTICE`](NOTICE).
- Used in:
  - `crates/apply-patch/` ports `codex-rs/apply-patch` (parser, streaming
    parser, matching, file update, scenario fixtures, Lark grammar and tool
    description) at revision `7c568b331b9e0810ae7164f4bd680cec5f69f2fc`. The
    ported files carry a header stating their origin and that they were
    modified; the file-by-file mapping and differences are in
    [`crates/apply-patch/UPSTREAM.md`](crates/apply-patch/UPSTREAM.md). This
    crate is licensed under Apache-2.0 only.
  - `crates/runtime/tests/recovery_activation_cache/apply_patch_description.rs`
    contains an earlier wording of the Codex `apply_patch` tool description
    (`OLD_WIRE_DESCRIPTION`) as a test fixture.
  - `evals/run-js/setup/t6-debug-fix*.patch` are evaluation fixtures whose
    context lines and hunks are taken from the Codex-derived files in
    `crates/apply-patch/src/`; they are patch files and carry no header, so
    their Codex-derived parts are covered by this entry.

## Vendored egui crates (MIT OR Apache-2.0)

Patched copies under `vendor/` (see [`vendor/README.md`](vendor/README.md) for
the local changes). Each keeps its upstream license files.

| Crate | Upstream | Copyright | License files |
|---|---|---|---|
| `egui-winit` 0.38.0 | <https://github.com/emilk/egui> | Emil Ernerfeldt | `vendor/egui-winit/LICENSE-MIT`, `LICENSE-APACHE` (egui repository root, tag `0.38.0`) |
| `egui_commonmark` 0.27.0 | <https://github.com/lampsitter/egui_commonmark> | Erlend Walstad | `vendor/egui_commonmark/LICENSE-MIT`, `LICENSE-APACHE` |
| `egui_commonmark_backend` 0.27.0 | same | Erlend Walstad | `vendor/egui_commonmark_backend/LICENSE-MIT`, `LICENSE-APACHE` |

## Catppuccin (MIT)

- Upstream: <https://github.com/catppuccin/palette>, version 1.8.0.
- License: MIT. Copyright (c) 2021 Catppuccin. The permission notice is the one in
  [`LICENSE-MIT`](LICENSE-MIT).
- Used in `Palette::catppuccin_mocha()` of `crates/gui/src/theme/tokens.rs`: colour values of
  the Mocha flavor, for the Catppuccin Mocha theme. evorch is not affiliated with Catppuccin.

## Inter (SIL Open Font License 1.1)

- Upstream: <https://github.com/rsms/inter>. Copyright (c) 2016 The Inter Project Authors.
- License: SIL Open Font License 1.1. Full text:
  [`crates/gui/assets/fonts/Inter-LICENSE.txt`](crates/gui/assets/fonts/Inter-LICENSE.txt).
- Used in `crates/gui/assets/fonts/InterVariable.ttf` (Inter 4.1 variable font; see
  [`crates/gui/assets/fonts/README.md`](crates/gui/assets/fonts/README.md)).

## CEF / Chromium

- Upstream: <https://github.com/chromiumembedded/cef>. The pinned CEF distribution is
  `154.0.34` (cef-rs `154.5.0`, Chromium `154.0.8037.98`), downloaded from
  <https://cef-builds.spotifycdn.com/cef_binary_154.0.34+g14c5a08+chromium-154.0.8037.98_linux64_minimal.tar.bz2>
  as pinned in `flake.nix`.
- License: CEF is BSD-3-Clause; its license text is `LICENSE.txt` in the CEF distribution.
  Chromium's third-party licenses are listed in `LICENSES.chromium.html`, shipped in the
  CEF distribution.
- Used by `crates/browser-cef` for the in-app HTML artifact preview.
