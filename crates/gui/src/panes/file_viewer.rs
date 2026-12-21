//! Bounded, read-only previews for local files linked from conversations.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

use egui::{ColorImage, TextureHandle};
use egui_extras::syntax_highlighting::{CodeTheme, highlight};

const RELOAD_POLL_INTERVAL: Duration = Duration::from_secs(1);
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMAGE_SIDE: u32 = 8192;
const MAX_IMAGE_PIXELS: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileLink {
    pub path: PathBuf,
    pub line: Option<usize>,
}

#[cfg(windows)]
use crate::windows_path::{comparable as display_path, local_path};

#[cfg(not(windows))]
fn local_path(_path: &Path) -> bool {
    true
}
#[cfg(not(windows))]
fn display_path(path: &Path) -> &Path {
    path
}

/// A possible file target. Classifying rendered links must not access
/// the filesystem or guess a working directory.
#[cfg(not(target_arch = "wasm32"))]
fn parse_file_link(link: &str) -> Option<FileLink> {
    let link = link.trim();
    if link.is_empty() || link.starts_with('#') || link.starts_with("//") {
        return None;
    }
    let (spelling, anchor) = link.split_once('#').unwrap_or((link, ""));
    let line = anchor
        .strip_prefix('L')
        .or_else(|| anchor.strip_prefix("line="))
        .and_then(|value| value.split(['-', ':']).next()?.parse().ok());
    let raw = if spelling
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        file_url_path(spelling)?
    } else {
        PathBuf::from(percent_decode(spelling)?)
    };
    // On Windows C:123 is drive-relative. Do not turn it into line
    // 123 of a relative file called C.
    #[cfg(windows)]
    if !raw.is_absolute() && matches!(raw.components().next(), Some(Component::Prefix(_))) {
        return None;
    }
    let (text, location) = split_location(raw.to_str()?);
    let path = Path::new(text);
    if text.is_empty()
        // Only a literal scheme counts. An escaped colon in a Unix
        // filename must survive even when followed by an editor location.
        || (!path.is_absolute() && text.contains(':') && url::Url::parse(spelling).is_ok())
        || !local_path(path)
    {
        return None;
    }
    Some(FileLink {
        path: path.to_path_buf(),
        line: line.or(location).filter(|line| *line > 0),
    })
}

#[cfg(target_arch = "wasm32")]
fn parse_file_link(_link: &str) -> Option<FileLink> {
    None
}

pub(crate) fn is_file_link(link: &str) -> bool {
    parse_file_link(link).is_some()
}

/// Explicit absolute paths may point outside the project, as in editor links.
pub fn resolve_file_link(link: &str, base: Option<&Path>) -> Option<FileLink> {
    let FileLink { path, line } = parse_file_link(link)?;
    let path = if path.is_absolute() {
        path
    } else {
        base?.join(path)
    };
    if !local_path(&path) {
        return None;
    }
    let path = path
        .canonicalize()
        .unwrap_or_else(|_| normalize_path(&path));
    local_path(&path).then_some(FileLink { path, line })
}

fn split_location(path: &str) -> (&str, Option<usize>) {
    let Some((prefix, suffix)) = path.rsplit_once(':') else {
        return (path, None);
    };
    let Ok(last) = suffix.parse::<usize>() else {
        return (path, None);
    };
    if let Some((path, line)) = prefix.rsplit_once(':')
        && let Ok(line) = line.parse()
    {
        return (path, Some(line));
    }
    (prefix, Some(last))
}

fn percent_decode(value: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut input = value.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let high = (input.next()? as char).to_digit(16)?;
            let low = (input.next()? as char).to_digit(16)?;
            bytes.push((high * 16 + low) as u8);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            component => result.push(component.as_os_str()),
        }
    }
    result
}

/// Consume this pane's local links and leave web links for the desktop.
/// Refused paths and relative links without a base must stay inside the app.
pub(crate) fn take_file_links(
    ctx: &egui::Context,
    from: usize,
    base: Option<&Path>,
) -> Vec<FileLink> {
    ctx.output_mut(|output| {
        let mut links = Vec::new();
        let mut index = 0;
        output.commands.retain(|command| {
            let eligible = index >= from;
            index += 1;
            if eligible && let egui::OutputCommand::OpenUrl(url) = command {
                if super::web_link::is_web_url(&url.url) {
                    return true;
                }
                if let Some(link) = resolve_file_link(&url.url, base) {
                    links.push(link);
                }
                return false;
            }
            true
        });
        links
    })
}

#[derive(Clone)]
enum LoadedFile {
    Text(Arc<str>),
    Image(Arc<ColorImage>),
}

type LoadResult = Result<LoadedFile, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = path.metadata().ok()?;
    Some(FileStamp {
        modified: metadata.modified().ok(),
        len: metadata.len(),
    })
}

#[derive(Clone)]
struct Loaded {
    result: LoadResult,
    // Taken before reading, so a write racing the read still differs next poll.
    stamp: Option<FileStamp>,
}

#[derive(Default)]
struct LoadSlot {
    loaded: Mutex<Option<Loaded>>,
    ready: Condvar,
}

impl LoadSlot {
    fn get(&self) -> Option<Loaded> {
        self.loaded
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn result(&self) -> Option<LoadResult> {
        self.get().map(|loaded| loaded.result)
    }
}

#[derive(Clone)]
struct FileCache {
    slot: Arc<LoadSlot>,
    texture: Option<TextureHandle>,
}

#[derive(Clone, Default)]
struct ReloadWatch {
    next_check: f64,
    next: Option<FileCache>,
}

fn cache_id(path: &Path) -> egui::Id {
    egui::Id::unique(("file-preview-cache", path))
}
fn watch_id(path: &Path) -> egui::Id {
    egui::Id::unique(("file-preview-watch", path))
}
fn line_id(path: &Path) -> egui::Id {
    egui::Id::unique(("file-preview-line", path))
}

pub(crate) fn request_line(ctx: &egui::Context, link: &FileLink) {
    if let Some(line) = link.line {
        ctx.data_mut(|data| data.insert_temp(line_id(&link.path), line));
    }
}

pub(crate) fn forget_file(ctx: &egui::Context, path: &Path) {
    let cache = ctx.data_mut(|data| {
        let cache = data.get_temp::<FileCache>(cache_id(path));
        data.remove::<FileCache>(cache_id(path));
        data.remove::<ReloadWatch>(watch_id(path));
        cache
    });
    if let Some(Ok(LoadedFile::Text(source))) = cache.and_then(|cache| cache.slot.result()) {
        for event in pulldown_cmark::Parser::new(&source) {
            if let pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image { dest_url, .. }) = event
                && let Some(link) = resolve_file_link(&dest_url, path.parent())
                && let Some(uri) = image_uri(&link.path)
            {
                ctx.forget_image(&uri);
            }
        }
    }
    if let Some(uri) = image_uri(path) {
        ctx.forget_image(&uri);
    }
}

fn cached_file(ctx: &egui::Context, path: &Path) -> FileCache {
    if let Some(cache) = ctx.data_mut(|data| data.get_temp::<FileCache>(cache_id(path))) {
        return cache;
    }
    let cache = start_file_load(ctx, path);
    ctx.data_mut(|data| data.insert_temp(cache_id(path), cache.clone()));
    cache
}

fn start_file_load(ctx: &egui::Context, path: &Path) -> FileCache {
    let cache = FileCache {
        slot: Arc::default(),
        texture: None,
    };
    let slot = cache.slot.clone();
    let path_owned = path.to_path_buf();
    let ctx_owned = ctx.clone();
    let layout_generation = super::agent::async_layout::generation(ctx);
    std::thread::spawn(move || {
        let stamp = file_stamp(&path_owned);
        let result = load_file(&path_owned);
        *slot
            .loaded
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Loaded { result, stamp });
        layout_generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        slot.ready.notify_all();
        ctx_owned.request_repaint();
    });
    cache
}

/// Swaps in a changed file once its new version has loaded, so the current
/// content never flashes back to a loading state. One metadata call per poll
/// keeps the UI-thread check cheap; the read itself stays in the background.
fn reload_if_changed(ui: &egui::Ui, path: &Path, shown: Option<FileStamp>, poll: Duration) {
    let ctx = ui.ctx();
    let id = watch_id(path);
    let mut watch = ctx
        .data_mut(|data| data.get_temp::<ReloadWatch>(id))
        .unwrap_or_default();
    let now = ui.input(|input| input.time);
    if let Some(next) = watch.next.take_if(|next| next.slot.get().is_some()) {
        forget_file(ctx, path);
        ctx.data_mut(|data| data.insert_temp(cache_id(path), next));
        ctx.request_repaint();
    } else if watch.next.is_none() && now >= watch.next_check {
        watch.next_check = now + poll.as_secs_f64();
        if file_stamp(path) != shown {
            watch.next = Some(start_file_load(ctx, path));
        }
    }
    ctx.data_mut(|data| data.insert_temp(id, watch));
    ctx.request_repaint_after(poll);
}

const IMAGE_SCHEME: &str = "evorch-preview://";

/// Reject remote authorities before conversion. On Windows even a remote
/// file URL can otherwise convert successfully to a UNC path.
#[cfg(not(target_arch = "wasm32"))]
fn file_url_path(raw: &str) -> Option<PathBuf> {
    // The URL parser can discard a host when it encounters a drive
    // segment. Require a local authority in the original spelling too.
    let (scheme, address) = raw.split_once("://")?;
    let (authority, path) = address.split_once('/')?;
    if !scheme.eq_ignore_ascii_case("file")
        || (!authority.is_empty() && !authority.eq_ignore_ascii_case("localhost"))
        || path.starts_with(['/', '\\'])
    {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "file"
        || url
            .host_str()
            .is_some_and(|host| !host.is_empty() && !host.eq_ignore_ascii_case("localhost"))
    {
        return None;
    }
    #[cfg(windows)]
    {
        // A bare drive letter alone is not an absolute file URL.
        let drive = percent_decode(url.path().strip_prefix('/')?)?;
        if !matches!(drive.as_bytes(), [letter, b':', b'/', ..] if letter.is_ascii_alphabetic()) {
            return None;
        }
    }
    url.to_file_path().ok()
}

#[cfg(not(target_arch = "wasm32"))]
fn path_of_file_url(raw: &str) -> Option<PathBuf> {
    file_url_path(raw).filter(|path| local_path(path))
}

/// A browser tab has no local files for a URL to name.
#[cfg(target_arch = "wasm32")]
fn path_of_file_url(_url: &str) -> Option<PathBuf> {
    None
}

/// The `file://` URL of a local path.
#[cfg(not(target_arch = "wasm32"))]
fn file_url_of_path(path: &Path) -> Option<url::Url> {
    if !local_path(path) {
        return None;
    }
    url::Url::from_file_path(path).ok()
}

#[cfg(target_arch = "wasm32")]
fn file_url_of_path(_path: &Path) -> Option<url::Url> {
    None
}

pub(crate) fn image_uri(path: &Path) -> Option<String> {
    file_url_of_path(path).map(|url| format!("{IMAGE_SCHEME}{url}"))
}

pub(crate) fn install_image_loader(ctx: &egui::Context) {
    let loader = LocalImageLoader::default();
    if !ctx.is_loader_installed(egui::load::ImageLoader::id(&loader)) {
        ctx.add_image_loader(Arc::new(loader));
    }
}

/// Installs the loader and returns a way to block until every load it has started has ended (and
/// to learn how many there were), so a test waits on the loader's own completion signal instead of polling frames.
#[cfg(test)]
pub(crate) fn install_image_loader_for_tests(ctx: &egui::Context) -> impl Fn() -> usize + use<> {
    let loader = Arc::new(LocalImageLoader::default());
    ctx.add_image_loader(loader.clone());
    move || {
        let slots: Vec<_> = loader
            .cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .map(|file| file.slot.clone())
            .collect();
        for slot in &slots {
            wait_for_slot(slot);
        }
        slots.len()
    }
}

/// Blocks until the preview of `path`, drawn at least once, has been read.
#[cfg(test)]
pub(crate) fn wait_for_file_for_tests(ctx: &egui::Context, path: &Path) {
    let cache = ctx
        .data_mut(|data| data.get_temp::<FileCache>(cache_id(path)))
        .expect("the preview was drawn");
    wait_for_slot(&cache.slot);
}

/// Blocks on the loader's completion signal, so tests need not poll or sleep.
#[cfg(test)]
fn wait_for_slot(slot: &LoadSlot) {
    let mut loaded = slot
        .loaded
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    while loaded.is_none() {
        loaded = slot
            .ready
            .wait(loaded)
            .unwrap_or_else(|error| error.into_inner());
    }
}

#[derive(Default)]
struct LocalImageLoader {
    cache: Mutex<BTreeMap<String, FileCache>>,
}

impl egui::load::ImageLoader for LocalImageLoader {
    fn id(&self) -> &str {
        concat!(module_path!(), "::LocalImageLoader")
    }

    fn load(
        &self,
        ctx: &egui::Context,
        uri: &str,
        _: egui::load::SizeHint,
    ) -> egui::load::ImageLoadResult {
        use egui::load::{ImagePoll, LoadError};
        let file_uri = uri
            .strip_prefix(IMAGE_SCHEME)
            .ok_or(LoadError::NotSupported)?;
        let path = path_of_file_url(file_uri)
            .ok_or_else(|| LoadError::Loading("Invalid image path.".into()))?;
        let mut cache = self.cache.lock().unwrap_or_else(|error| error.into_inner());
        let file = cache
            .entry(uri.to_owned())
            .or_insert_with(|| start_file_load(ctx, &path));
        match file.slot.result() {
            Some(Ok(LoadedFile::Image(image))) => Ok(ImagePoll::Ready { image }),
            Some(Ok(LoadedFile::Text(_))) => Err(LoadError::Loading("Not an image file.".into())),
            Some(Err(error)) => Err(LoadError::Loading(error)),
            None => Ok(ImagePoll::Pending { size: None }),
        }
    }

    fn forget(&self, uri: &str) {
        self.cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(uri);
    }

    fn forget_all(&self) {
        self.cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    fn byte_size(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .map(|file| match file.slot.result() {
                Some(Ok(LoadedFile::Image(image))) => image.pixels().len() * 4,
                Some(Ok(LoadedFile::Text(text))) => text.len(),
                Some(Err(error)) => error.len(),
                None => 0,
            })
            .sum()
    }
}

fn load_file(path: &Path) -> LoadResult {
    let metadata = path
        .metadata()
        .map_err(|error| format!("Cannot open file: {error}"))?;
    if !metadata.is_file() {
        return Err("Select a regular file.".into());
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err("Files larger than 32 MiB cannot be previewed.".into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| format!("Cannot read file: {error}"))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("Files larger than 32 MiB cannot be previewed.".into());
    }
    if let Ok(format) = image::guess_format(&bytes) {
        let dimensions = image::ImageReader::with_format(Cursor::new(&bytes), format)
            .into_dimensions()
            .map_err(|error| format!("Cannot read image: {error}"))?;
        if dimensions.0 > MAX_IMAGE_SIDE
            || dimensions.1 > MAX_IMAGE_SIDE
            || u64::from(dimensions.0) * u64::from(dimensions.1) > MAX_IMAGE_PIXELS
        {
            return Err(
                "Images are previewed up to 8192 px per side and 16 megapixels in total.".into(),
            );
        }
        let mut reader = image::ImageReader::with_format(Cursor::new(&bytes), format);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_IMAGE_SIDE);
        limits.max_image_height = Some(MAX_IMAGE_SIDE);
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        let image = reader
            .decode()
            .map_err(|error| format!("Cannot read image: {error}"))?
            .to_rgba8();
        return Ok(LoadedFile::Image(Arc::new(
            ColorImage::from_rgba_unmultiplied(
                [image.width() as usize, image.height() as usize],
                image.as_raw(),
            ),
        )));
    }
    if bytes.len() > MAX_TEXT_BYTES {
        return Err("Text is previewed up to 2 MiB.".into());
    }
    if bytes.contains(&0) {
        return Err("This binary format cannot be previewed.".into());
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| "Not UTF-8 text, or an unsupported binary format.".to_owned())?;
    Ok(LoadedFile::Text(text.into()))
}

/// Local Markdown images use the same bounded loader as standalone previews.
pub(crate) fn local_image_ui(ui: &mut egui::Ui, path: &Path) {
    let mut cache = cached_file(ui.ctx(), path);
    let loaded = cache.slot.result();
    match loaded {
        Some(Ok(LoadedFile::Image(image))) => {
            let texture = cache.texture.get_or_insert_with(|| {
                ui.ctx().load_texture(
                    path.display().to_string(),
                    image.as_ref().clone(),
                    egui::TextureOptions::LINEAR,
                )
            });
            ui.add(
                egui::Image::new(&*texture)
                    .max_width(ui.available_width())
                    .shrink_to_fit(),
            );
            ui.ctx()
                .data_mut(|data| data.insert_temp(cache_id(path), cache));
        }
        Some(Ok(LoadedFile::Text(_))) => {
            ui.label("Not an image file.");
        }
        Some(Err(error)) => {
            crate::theme::widgets::reason_label(ui, ui.visuals().error_fg_color, error);
        }
        None => {
            ui.label("Loading image…");
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
    }
}

fn relative_path(path: &Path, root: Option<&Path>) -> Option<PathBuf> {
    let root = root?;
    let relative = match path.strip_prefix(root) {
        Ok(relative) => relative.to_path_buf(),
        // Link targets are canonicalized; the project root may not be.
        Err(_) => path
            .strip_prefix(root.canonicalize().ok()?)
            .ok()?
            .to_path_buf(),
    };
    (!relative.as_os_str().is_empty()).then_some(relative)
}

pub(crate) fn copy_path_items(ui: &mut egui::Ui, path: &Path, root: Option<&Path>) {
    let relative = relative_path(path, root);
    if ui
        .add_enabled(relative.is_some(), egui::Button::new("Copy relative path"))
        .clicked()
    {
        if let Some(relative) = relative {
            ui.ctx().copy_text(relative.display().to_string());
        }
        ui.close();
    }
    if ui.button("Copy absolute path").clicked() {
        ui.ctx().copy_text(display_path(path).display().to_string());
        ui.close();
    }
}

pub fn file_viewer_pane(ui: &mut egui::Ui, path: &Path, root: Option<&Path>) {
    file_viewer(ui, path, root, RELOAD_POLL_INTERVAL);
}

fn path_header(ui: &mut egui::Ui, path: &Path, root: Option<&Path>) {
    let absolute = display_path(path).display().to_string();
    ui.horizontal(|ui| {
        match relative_path(path, root) {
            Some(relative) => {
                crate::theme::widgets::copy_id_button(
                    ui,
                    "Copy relative path",
                    &relative.display().to_string(),
                );
            }
            None => {
                crate::theme::widgets::copy_id_button(ui, "Copy absolute path", &absolute);
            }
        }
        ui.add(
            egui::Label::new(absolute.as_str())
                .truncate()
                .sense(egui::Sense::click()),
        )
        .on_hover_text(absolute.as_str())
        .context_menu(|ui| copy_path_items(ui, path, root));
    });
}

fn file_viewer(ui: &mut egui::Ui, path: &Path, root: Option<&Path>, reload_poll: Duration) {
    ui.push_id(path, |ui| {
        path_header(ui, path, root);
        ui.separator();
        let loaded = cached_file(ui.ctx(), path).slot.get();
        if let Some(loaded) = &loaded {
            reload_if_changed(ui, path, loaded.stamp, reload_poll);
        }
        match loaded.map(|loaded| loaded.result) {
            None => {
                ui.label("Loading file…");
                ui.ctx().request_repaint_after(Duration::from_millis(50));
            }
            Some(Err(error)) => {
                crate::theme::widgets::reason_label(ui, ui.visuals().error_fg_color, error);
            }
            Some(Ok(LoadedFile::Image(_))) => {
                egui::ScrollArea::both()
                    .id_salt("image")
                    .show(ui, |ui| local_image_ui(ui, path));
            }
            Some(Ok(LoadedFile::Text(text))) => {
                let extension = path
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let is_markdown = matches!(extension.as_str(), "md" | "markdown" | "mdown");
                let source_id = ui.scope_id().with("show-source");
                let pending_line = ui
                    .ctx()
                    .data_mut(|data| data.get_temp::<usize>(line_id(path)));
                let mut source = ui
                    .ctx()
                    .data_mut(|data| data.get_temp::<bool>(source_id))
                    .unwrap_or(!is_markdown);
                if pending_line.is_some() {
                    source = true;
                }
                if is_markdown {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut source, false, "Preview");
                        ui.selectable_value(&mut source, true, "Source");
                    });
                }
                ui.ctx()
                    .data_mut(|data| data.insert_temp(source_id, source));
                if source {
                    let theme = CodeTheme::from_style(ui.style());
                    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
                    let lines: Vec<_> = text.lines().collect();
                    let mut scroll = egui::ScrollArea::both().id_salt("source");
                    if let Some(line) = pending_line {
                        let line = line.min(lines.len().max(1));
                        scroll = scroll
                            .vertical_scroll_offset((line.saturating_sub(1) as f32) * row_height);
                        ui.ctx()
                            .data_mut(|data| data.remove::<usize>(line_id(path)));
                    }
                    ui.spacing_mut().item_spacing.y = 0.0;
                    scroll.show_rows(ui, row_height, lines.len(), |ui, range| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for index in range {
                            ui.horizontal(|ui| {
                                ui.monospace(format!("{:>5}", index + 1));
                                let job = highlight(
                                    ui.ctx(),
                                    ui.style(),
                                    &theme,
                                    lines[index],
                                    &extension,
                                );
                                ui.add(egui::Label::new(job).selectable(true).extend());
                            });
                        }
                    });
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("markdown")
                        .show(ui, |ui| {
                            super::markdown_render::render_markdown_with_base(
                                ui,
                                &text,
                                "file-markdown",
                                path.parent(),
                                root,
                            );
                        });
                }
            }
        }
    });
}

#[cfg(test)]
pub(super) mod tests;
