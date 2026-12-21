# Third-party notices

evorch itself is licensed under either of the MIT license ([`LICENSE-MIT`](LICENSE-MIT))
or the Apache License 2.0 ([`LICENSE-APACHE`](LICENSE-APACHE)), at your option.
This file lists code and material in this repository that originates elsewhere,
where it lives, and under which license it is used.

## Windows coreutils (MIT)

The Windows desktop artifact includes the unmodified multi-call executable
from [uutils coreutils 0.13.0](https://github.com/uutils/coreutils/releases/tag/0.13.0)
for x64 MSVC. The upstream package includes the following license.

Copyright (c) uutils developers

Permission is hereby granted, free of charge, to any person obtaining a copy of
this software and associated documentation files (the "Software"), to deal in
the Software without restriction, including without limitation the rights to
use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software is furnished to do so,
subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

## Windows Lua interpreter (MIT)

The Windows desktop artifact includes a standalone interpreter built
from the [Lua 5.4.8 source release](https://www.lua.org/ftp/lua-5.4.8.tar.gz).
The following notice comes from its src/lua.h file.

Copyright (C) 1994-2025 Lua.org, PUC-Rio.

Permission is hereby granted, free of charge, to any person obtaining
a copy of this software and associated documentation files (the
"Software"), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish,
distribute, sublicense, and/or sell copies of the Software, and to
permit persons to whom the Software is furnished to do so, subject to
the following conditions:

The above copyright notice and this permission notice shall be
included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

## Windows search tools (MIT)

The Windows desktop package includes the unmodified x64 MSVC executables
of [ripgrep 16.0.0](https://github.com/BurntSushi/ripgrep/releases/tag/16.0.0)
and [fd 10.5.2](https://github.com/sharkdp/fd/releases/tag/v10.5.2) under
their MIT licenses. The package includes the upstream license notices beside
the executables in the search directory.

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
