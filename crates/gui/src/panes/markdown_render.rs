//! Markdown presentation for transcript text.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::Ui;
use egui_commonmark::{CommonMarkCache, CommonMarkViewer, TextMarksFn};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

use crate::theme::tokens::palette;

mod cache;
mod conversation_links;
#[cfg(feature = "transcript-bench")]
pub(crate) mod counters;
pub(crate) mod layout_observations;
mod table;
#[cfg(any(test, target_arch = "wasm32"))]
mod web;

use cache::PreparedCache;
use conversation_links::ConversationLink;
#[cfg(test)]
pub use conversation_links::press_conversation_link;
pub use conversation_links::{ConversationTarget, take_conversation_links};

enum Block {
    Code(String),
    Table(table::Table),
}

/// Source-derived layout input for the viewer.
///
/// Preparing it parses the whole message, so it is cached across frames. The
/// only filesystem-dependent part is image URI rewriting, so `images` records
/// what it resolved and [`Prepared::is_current`] checks it before reuse.
struct Prepared {
    markdown: String,
    blocks: Vec<(String, Block)>,
    images: Vec<ImageLink>,
    image_uris: Vec<String>,
    /// The conversation links `markdown` holds (an assistant message only).
    links: Vec<ConversationLink>,
}

/// An image destination from the source and the path it resolved to.
struct ImageLink {
    destination: String,
    path: Option<PathBuf>,
}

impl ImageLink {
    fn resolve(destination: &str, base: Option<&Path>) -> Self {
        Self {
            destination: destination.to_owned(),
            path: super::file_viewer::resolve_file_link(destination, base).map(|link| link.path),
        }
    }
}

impl Prepared {
    /// Whether every image still resolves as it did when this was prepared
    /// (a symlink may have been retargeted, or a file created).
    fn is_current(&self, base: Option<&Path>) -> bool {
        self.images.iter().all(|image| {
            super::file_viewer::resolve_file_link(&image.destination, base).map(|link| link.path)
                == image.path
        })
    }

    /// Conservative heap bytes held, including container headers and spare
    /// capacity, so empty cells and many small blocks still count.
    fn bytes(&self) -> usize {
        use std::mem::size_of;
        let string = |value: &String| size_of::<String>() + value.capacity();
        let row = |row: &Vec<String>| {
            size_of::<Vec<String>>()
                + (row.capacity() - row.len()) * size_of::<String>()
                + row.iter().map(string).sum::<usize>()
        };
        let block = |(id, block): &(String, Block)| {
            string(id)
                + size_of::<Block>()
                + match block {
                    Block::Code(code) => code.capacity(),
                    Block::Table(table) => {
                        row(&table.header)
                            + (table.rows.capacity() - table.rows.len()) * size_of::<Vec<String>>()
                            + table.rows.iter().map(row).sum::<usize>()
                            + table
                                .linked
                                .iter()
                                .map(|row| {
                                    size_of::<Vec<Option<conversation_links::Linked>>>()
                                        + row.capacity()
                                            * size_of::<Option<conversation_links::Linked>>()
                                        + row
                                            .iter()
                                            .flatten()
                                            .map(conversation_links::Linked::bytes)
                                            .sum::<usize>()
                                })
                                .sum::<usize>()
                    }
                }
        };
        let image = |image: &ImageLink| {
            string(&image.destination)
                + size_of::<ImageLink>()
                + image.path.as_ref().map_or(0, |path| path.as_os_str().len())
        };
        size_of::<Self>()
            + self.markdown.capacity()
            + (self.blocks.capacity() - self.blocks.len()) * size_of::<(String, Block)>()
            + self.blocks.iter().map(block).sum::<usize>()
            + self.images.capacity() * size_of::<ImageLink>()
            + self.images.iter().map(image).sum::<usize>()
            + self.image_uris.capacity() * size_of::<String>()
            + self.image_uris.iter().map(String::capacity).sum::<usize>()
            + self.links.capacity() * size_of::<ConversationLink>()
            + conversation_links::links_bytes(&self.links)
    }
}

thread_local! {
    static PREPARED: RefCell<PreparedCache> = RefCell::new(PreparedCache::default());
}

#[cfg(test)]
thread_local! {
    /// Number of full preprocessing passes run on this thread.
    static PREPARE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn render_markdown(ui: &mut Ui, source: &str, id_salt: &str) {
    render_markdown_with_base(ui, source, id_salt, None, None);
}

/// `base` resolves relative links; `root` anchors the paths their menus copy.
pub fn render_markdown_with_base(
    ui: &mut Ui,
    source: &str,
    id_salt: &str,
    base: Option<&Path>,
    root: Option<&Path>,
) {
    render(ui, source, id_salt, base, root, false, None, None);
}

fn link_base_id() -> egui::Id {
    egui::Id::unique("markdown-render-link-base")
}

/// Tells the markdown drawn from now until [`clear_link_base`] where the shell
/// resolves the local links it collects (`None`: nowhere), so a link menu judges a
/// relative link as the shell will. Images keep resolving against their own base.
pub fn set_link_base(ctx: &egui::Context, base: Option<&Path>) {
    ctx.data_mut(|data| data.insert_temp(link_base_id(), base.map(Path::to_path_buf)));
}

pub fn clear_link_base(ctx: &egui::Context) {
    ctx.data_mut(|data| data.remove::<Option<PathBuf>>(link_base_id()));
}

/// Markdown whose relative links resolve against `workspace`, the working tree on
/// this machine, and are never handed to the desktop. While there is no workspace,
/// a relative link's menu says it cannot open instead of offering the browser.
pub fn render_markdown_in_workspace(
    ui: &mut Ui,
    source: &str,
    id_salt: &str,
    workspace: Option<&Path>,
) {
    render_markdown_in_workspace_marked(ui, source, id_salt, workspace, None);
}

/// [`render_markdown_in_workspace`] whose drawn text is offered to `marks`, piece by piece
/// in drawing order, to be drawn with a background (search hits).
pub fn render_markdown_in_workspace_marked(
    ui: &mut Ui,
    source: &str,
    id_salt: &str,
    workspace: Option<&Path>,
    marks: Option<&TextMarksFn<'_>>,
) {
    render(
        ui,
        source,
        id_salt,
        workspace,
        workspace,
        workspace.is_none(),
        marks,
        None,
    );
}

/// [`render_markdown_in_workspace_marked`] for a settled assistant message: the conversation
/// ids it names open the conversation when pressed (see [`take_conversation_links`]).
/// `known_thread` says whether the client holds a thread, which a bare uuid needs to be a link.
pub fn render_conversation_markdown(
    ui: &mut Ui,
    source: &str,
    id_salt: &str,
    workspace: Option<&Path>,
    marks: Option<&TextMarksFn<'_>>,
    known_thread: &dyn Fn(&str) -> bool,
) {
    render(
        ui,
        source,
        id_salt,
        workspace,
        workspace,
        workspace.is_none(),
        marks,
        Some(known_thread),
    );
}

#[allow(clippy::too_many_arguments)]
fn render(
    ui: &mut Ui,
    source: &str,
    id_salt: &str,
    base: Option<&Path>,
    root: Option<&Path>,
    missing_workspace: bool,
    marks: Option<&TextMarksFn<'_>>,
    known_thread: Option<&dyn Fn(&str) -> bool>,
) {
    #[cfg(feature = "transcript-bench")]
    let _timer = counters::render_timer();
    super::file_viewer::install_image_loader(ui.ctx());
    let commands_before = ui.ctx().output(|output| output.commands.len());
    let ambient = if base.is_none() && !missing_workspace {
        ui.ctx()
            .data(|data| data.get_temp::<Option<PathBuf>>(link_base_id()))
    } else {
        None
    };
    let (link_base, link_root, missing_workspace) = match ambient {
        Some(Some(shell_base)) => (
            Some(shell_base.clone()),
            root.map(Path::to_path_buf).or(Some(shell_base)),
            false,
        ),
        Some(None) => (None, root.map(Path::to_path_buf), true),
        None => (
            base.map(Path::to_path_buf),
            root.map(Path::to_path_buf),
            missing_workspace,
        ),
    };
    let link_menu = move |ui: &mut Ui, destination: &str| {
        show_link_menu(
            ui,
            destination,
            link_base.as_deref(),
            link_root.as_deref(),
            missing_workspace,
        );
    };
    ui.push_id(id_salt, |ui| {
        let color = ui.visuals().override_text_color.unwrap_or(palette().TEXT);
        ui.visuals_mut().widgets.noninteractive.fg_stroke.color = color;
        ui.visuals_mut().widgets.active.fg_stroke.color = color;
        ui.visuals_mut().extreme_bg_color = palette().SURFACE_RAISED;
        // Leave room for glyph ink extending beyond the logical wrapping width.
        let width = (ui.available_width() - crate::theme::tokens::SP_1).max(0.0);
        ui.set_width(width);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        let prepared = prepared_markdown(source, base, known_thread.is_some());
        let mut cache = CommonMarkCache::default();
        conversation_links::register(&mut cache, &prepared.links, known_thread);
        let table_link_menu = link_menu.clone();
        let markdown = prepared.markdown.as_str();
        let html_blocks = Arc::clone(&prepared);
        #[cfg(feature = "transcript-bench")]
        counters::viewer(markdown);
        CommonMarkViewer::new()
            .link_menu_fn(Some(&link_menu))
            .link_filter_fn(Some(&super::web_link::is_clickable_link))
            .text_marks_fn(marks)
            .render_html_fn(Some(&move |ui, html| {
                if let Some((id, Block::Table(table))) =
                    html_blocks.blocks.iter().find(|(id, _)| html.trim() == id)
                {
                    table::show(
                        ui,
                        id,
                        table,
                        ui.available_width().min(width),
                        &table_link_menu,
                        marks,
                        known_thread,
                    );
                    ui.end_row();
                } else if let Some((id, Block::Code(block))) =
                    html_blocks.blocks.iter().find(|(id, _)| html.trim() == id)
                {
                    let width = ui.available_width().min(width);
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            code_scroll_area(ui)
                                .id_salt(id)
                                .max_width(width)
                                .show(ui, |ui| {
                                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                                    let natural_width = ui.fonts_mut(|fonts| {
                                        fonts
                                            .layout_no_wrap(
                                                block.clone(),
                                                egui::TextStyle::Monospace.resolve(ui.style()),
                                                color,
                                            )
                                            .size()
                                            .x
                                    });
                                    ui.with_layout(
                                        egui::Layout::top_down(egui::Align::Min),
                                        |ui| {
                                            ui.set_width(
                                                (natural_width + crate::theme::tokens::SP_4)
                                                    .max(width),
                                            );
                                            #[cfg(feature = "transcript-bench")]
                                            counters::viewer(block);
                                            CommonMarkViewer::new().text_marks_fn(marks).show(
                                                ui,
                                                &mut CommonMarkCache::default(),
                                                block,
                                            );
                                        },
                                    );
                                });
                        },
                    );
                    ui.end_row();
                } else {
                    #[cfg(feature = "transcript-bench")]
                    counters::viewer(html);
                    CommonMarkViewer::new()
                        .link_filter_fn(Some(&super::web_link::is_clickable_link))
                        .text_marks_fn(marks)
                        .show(ui, &mut CommonMarkCache::default(), html);
                }
            }))
            .show(ui, &mut cache, markdown);
        conversation_links::collect(ui.ctx(), &cache, &prepared.links);
        if !prepared.image_uris.is_empty() {
            layout_observations::images(ui.ctx());
        }
        for uri in &prepared.image_uris {
            super::agent::async_layout::observe_image(ui.ctx(), uri);
        }
    });
    // The viewer's hyperlinks open whatever scheme the text names; only web and
    // local-file links may stay.
    super::web_link::retain_openable(ui.ctx(), commands_before);
}

fn code_scroll_area(ui: &mut Ui) -> egui::ScrollArea {
    let area = egui::ScrollArea::horizontal();
    if !crate::core_client::web_shell::coarse_pointer(ui.ctx()) {
        layout_observations::horizontal_scroll(ui.ctx());
        return area;
    }
    layout_observations::clipped_code(ui.ctx());
    // egui can pin a nested horizontal bar to the transcript's bottom edge.
    // Keep its paint and hit rect inside its own block even then. Clipping
    // instead of hiding the bar preserves the row height and horizontal offset
    // when the whole block moves below the viewport.
    let mut clip = ui.clip_rect();
    clip.min.y = clip.top().max(ui.available_rect_before_wrap().top());
    ui.set_clip_rect(clip);
    // A nested horizontal area's content drag wins the hit test even for a
    // vertical swipe. Leave the content to the enclosing transcript. Reserve
    // room below wide code blocks for a thin bar with a larger touch target.
    let bar = &mut ui.spacing_mut().scroll;
    bar.floating = true;
    bar.bar_width = crate::theme::tokens::ROW_COMPACT;
    bar.floating_allocated_width = bar.bar_width;
    bar.floating_width = crate::theme::tokens::SP_2;
    bar.handle_min_length = crate::theme::tokens::TOUCH_TARGET;
    bar.foreground_color = true;
    bar.dormant_handle_opacity = 0.45;
    bar.active_handle_opacity = 0.6;
    area.scroll_source(egui::scroll_area::ScrollSource {
        drag: egui::scroll_area::DragScroll::Never,
        ..Default::default()
    })
}

/// Cached [`prepare`] result for `source`, which must be rendered every frame.
fn prepared_markdown(source: &str, base: Option<&Path>, links: bool) -> Arc<Prepared> {
    PREPARED.with(|cache| {
        cache
            .borrow_mut()
            .get_or_prepare(source, base, links, || prepare(source, base, links))
    })
}

/// Empties the prepared cache, for a bench trial that starts cold.
#[cfg(feature = "transcript-bench")]
pub(crate) fn clear_prepared() {
    PREPARED.with(|cache| *cache.borrow_mut() = PreparedCache::default());
}

/// Rewrites local images and splits code blocks and tables out of `source`.
fn prepare(source: &str, base: Option<&Path>, links: bool) -> Prepared {
    #[cfg(feature = "transcript-bench")]
    counters::prepared();
    #[cfg(test)]
    PREPARE_COUNT.with(|count| count.set(count.get() + 1));
    #[cfg(target_arch = "wasm32")]
    let web_source = web::links(source);
    #[cfg(target_arch = "wasm32")]
    let source = web_source.as_ref();
    let (source, images) = prepare_local_images(source, base);
    let source = source.as_str();
    let mut start = 0;
    let mut block_start = None;
    let mut blocks = Vec::new();
    let mut image_uris = Vec::new();
    let mut markdown = String::new();
    let mut block = String::new();
    let mut table = table::Table::default();
    let mut in_head = false;
    let mut fence = String::from("~~~");
    while source.contains(&fence) {
        fence.push('~');
    }
    let mut marker = String::from("evorch-scroll");
    while source.contains(&marker) {
        marker.push('-');
    }
    for (event, range) in Parser::new_ext(source, Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                let uri = dest_url.into_string();
                // Match the viewer's implicit file scheme: observing a bare
                // path would miss the loader actually used by markdown.
                image_uris.push(if uri.contains("://") || uri.starts_with("data:") {
                    uri
                } else {
                    format!("file://{uri}")
                });
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                block_start = Some((range.start, TagEnd::CodeBlock));
                block.push_str(&fence);
                if let pulldown_cmark::CodeBlockKind::Fenced(language) = kind {
                    block.push_str(&language);
                }
                block.push('\n');
            }
            Event::Start(Tag::Table(_)) => {
                block_start = Some((range.start, TagEnd::Table));
            }
            Event::Start(Tag::TableHead) => in_head = true,
            Event::End(TagEnd::TableHead) => in_head = false,
            Event::Start(Tag::TableRow) => table.rows.push(Vec::new()),
            Event::Start(Tag::TableCell) => {
                let cell = table::cell_source(&source[range]);
                match table.rows.last_mut() {
                    Some(row) if !in_head => row.push(cell),
                    _ => table.header.push(cell),
                }
            }
            Event::Text(text) if matches!(block_start, Some((_, TagEnd::CodeBlock))) => {
                block.push_str(&text);
            }
            Event::End(end @ (TagEnd::CodeBlock | TagEnd::Table)) => {
                if let Some((open, _)) = block_start.take() {
                    if end == TagEnd::CodeBlock {
                        if !block.ends_with('\n') {
                            block.push('\n');
                        }
                        block.push_str(&fence);
                    }
                    // Replace only this element; retain the enclosing list/quote syntax
                    // so the viewer lays out all surrounding prose in one normal pass.
                    markdown.push_str(&source[start..open]);
                    let placeholder = format!("<!--{marker}-{}-->", blocks.len());
                    markdown.push_str(&placeholder);
                    markdown.push('\n');
                    let content = if end == TagEnd::Table {
                        Block::Table(std::mem::take(&mut table))
                    } else {
                        Block::Code(std::mem::take(&mut block))
                    };
                    blocks.push((placeholder, content));
                    start = range.end;
                }
            }
            _ => {}
        }
    }
    markdown.push_str(&source[start..]);
    let mut found = Vec::new();
    if links {
        for (_, block) in &mut blocks {
            if let Block::Table(table) = block {
                table.link_cells();
            }
        }
        if let Some(linked) = conversation_links::linkify(&markdown) {
            markdown = linked.markdown;
            found = linked.links;
        }
    }
    Prepared {
        markdown,
        blocks,
        images,
        image_uris,
        links: found,
    }
}

fn show_link_menu(
    ui: &mut Ui,
    destination: &str,
    base: Option<&Path>,
    root: Option<&Path>,
    missing_workspace: bool,
) {
    if let Some(link) = super::file_viewer::resolve_file_link(destination, base) {
        if ui.button("Open").clicked() {
            ui.ctx().open_url(egui::OpenUrl::same_tab(destination));
            ui.close();
        }
        super::file_viewer::copy_path_items(ui, &link.path, root);
        return;
    }
    // A link that would resolve against any base is a relative path, which only the
    // missing workspace could open.
    if missing_workspace
        && super::file_viewer::resolve_file_link(destination, Some(Path::new("/"))).is_some()
    {
        ui.add_enabled(false, egui::Button::new("Open"))
            .on_disabled_hover_text("The workspace is not available on this machine.");
        if ui.button("Copy link").clicked() {
            ui.ctx().copy_text(destination.to_owned());
            ui.close();
        }
        return;
    }
    // Only web links reach this menu (see `is_clickable_link`); `open_web_url`
    // keeps the check at the one place that opens a URL externally.
    if ui.button("Open in browser").clicked()
        && super::web_link::open_web_url(ui.ctx(), egui::OpenUrl::same_tab(destination))
    {
        ui.close();
    }
    if ui.button("Copy URL").clicked() {
        ui.ctx().copy_text(destination.to_owned());
        ui.close();
    }
}

fn prepare_local_images(source: &str, base: Option<&Path>) -> (String, Vec<ImageLink>) {
    if base.is_none() {
        return (source.to_owned(), Vec::new());
    }
    let mut images = Vec::new();
    let mut result = String::new();
    let mut image = None;
    let mut start = 0;
    for (event, range) in Parser::new_ext(source, Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                let link = ImageLink::resolve(&dest_url, base);
                image = link
                    .path
                    .as_deref()
                    .and_then(super::file_viewer::image_uri)
                    .map(|uri| (range.start, uri, String::new()));
                images.push(link);
            }
            Event::Text(text) if image.is_some() => {
                if let Some((_, _, alt)) = &mut image {
                    alt.push_str(&text);
                }
            }
            Event::End(TagEnd::Image) => {
                if let Some((open, uri, alt)) = image.take() {
                    result.push_str(&source[start..open]);
                    let alt = alt
                        .replace('\\', "\\\\")
                        .replace('[', "\\[")
                        .replace(']', "\\]");
                    result.push_str(&format!("![{alt}]({uri})"));
                    start = range.end;
                }
            }
            _ => {}
        }
    }
    result.push_str(&source[start..]);
    (result, images)
}

#[cfg(test)]
mod tests;
