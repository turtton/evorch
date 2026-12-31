# Vendored crates

| Crate | Upstream | Local change |
|---|---|---|
| `egui-winit` 0.38.0 | <https://github.com/emilk/egui> | Emit an empty keyboard-paste signal when no text is available, so a focused composer can read an OS clipboard image; nonempty text and RequestPaste are unchanged. Also kept as in egui 0.36: Ctrl+Shift+X/C/V are cut, copy and paste (the terminal copies on Ctrl+Shift+C); a middle click does not paste the PRIMARY selection; a settled text selection is not published to PRIMARY, only an explicit copy leaves the app |
| `egui_commonmark` 0.27.0 | <https://github.com/lampsitter/egui_commonmark> | `CommonMarkViewer::show_passive` (and `CommonMarkViewerInternal::new_passive`): the parser events lose every image (from its start to its end event, alt text included) and every raw HTML event before anything is drawn, so a table, quote or list item cannot carry one past a check made on the top level only; used for the text of a third party (a pull request description, ADR 0043), where no image may be requested; `CommonMarkViewer::link_menu_fn` and `link_filter_fn` builders; `text_marks_fn` builder, which `event` feeds each drawn text piece (and a `Break` at block boundaries) and `event_text` splits at the marks it returns |
| `egui_commonmark_backend` 0.27.0 | same | `RenderLinkMenuFn`, `CommonMarkOptions::link_menu_fn`, attach it to hyperlinks in `Link::end`; `LinkFilterFn`, `CommonMarkOptions::link_filter_fn`, `Link::end` draws a link the filter rejects as a plain label; `text_observer` (re-exported by `egui_commonmark`): a host that calls `begin`/`finish` around a viewer, with the viewer inside `owned_by`, gets back each text widget as painted (galley, position, clip, owner, and for a code block the `TextEdit`'s primary cursor). Labels, links, soft/hard breaks, list indents, table cell spacing and the code block's `TextEdit` report through it; outside `begin`/`finish` the hooks only call the widget. Used to quote the on-screen selection ("Explain this"); no layout, drawing or input behaviour changes; `TextMarksFn`, `TextPiece`, `TextMark`, `CommonMarkOptions::text_marks_fn`: `Style::to_marked_richtext`, `Link::reveal`, `CodeBlock::end` marks the layout job and `code_block` scrolls to the marked character (search highlighting; a mark may also set the color of its text); `ImmutableCheckbox` draws its border in the weak text colour instead of `bg_stroke`'s, so an empty task-list box can be seen |

Each vendored crate keeps its upstream license files (`LICENSE-MIT` and
`LICENSE-APACHE`); see `THIRD_PARTY_NOTICES.md` at the repository root.

The first commit that added each crate is the unmodified crates.io release, so
`git log -p vendor/` shows the local patch on its own. Remove the crate and its
`[patch.crates-io]` entry in the root `Cargo.toml` once upstream ships an
equivalent hook.

The shared `depsOnlyArgs.extraDummyScript` in `flake.nix` preserves this vendor
tree in Crane’s dependency-only source. Registry crates such as `eframe` need
the patched crates’ real public APIs; empty workspace stubs cannot satisfy them.

That copy is `vendorDepsSrc` in `flake.nix`: the tree without the files directly
under `vendor/` (this one), and at a crate root the `*.md` files (any case),
the `LICENSE*` and `COPYING*` files (any case; a `README` without an extension
stays), `Cargo.toml.orig`, `Cargo.lock` and `.cargo_vcs_info.json`, and the
`tests`, `benches`, `examples`, `docs` and `.github` directories, so a change to
one of those does not rebuild the Nix dependency derivations (`src/` and
`Cargo.toml` always stay). A crate
manifest that declares an explicit `[[test]]`, `[[bench]]`, `[[example]]` or
`[[bin]]` target, or enables its auto-discovery, needs that filter adjusted
first, because cargo checks the declared files exist.
