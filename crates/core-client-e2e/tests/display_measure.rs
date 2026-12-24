//! Display-path measurement of the core-client page (Stage 16b PR V): the real helper (real
//! CEF) renders a stamped page, the production core shares its frames over the data
//! plane, the production connection actor and the browser feature of the page receive them,
//! convert them and hand them to the GUI thread, and the page's texture is uploaded to a
//! real wgpu device. The interval measured is
//!
//!   page stamp (the page paints the time into the pixels) -> the texture upload has
//!   finished (the staged write was submitted and the device went idle).
//!
//! That is *not* "shown on a screen": no window system, compositor or display is involved,
//! and the paint is recorded into an offscreen target. A second figure, the same stamp ->
//! the end of an offscreen paint pass of the page, is reported next to it.
//!
//! This is evidence for docs/dev/renderer-measurement.md, not a CI assertion: every test is
//! `#[ignore]`d, asserts only that frames arrive, and prints one JSON line (also appended to
//! `$EVORCH_MEASURE_OUT`). Run one test per process, with a real helper:
//!
//! `EVORCH_RENDERER_EXE=$PWD/target/debug/evorch-renderer EVORCH_MEASURE_OUT=out.jsonl \
//!  cargo nextest run -p core-client-e2e --test display_measure \
//!  --run-ignored only --no-capture -E 'test(open_and_scroll_small_artifact)'`
//!
//! `EVORCH_MEASURE_ADAPTER=cpu` picks a software adapter; `EVORCH_MEASURE_SECS` and
//! `EVORCH_SOAK_SECS` set the windows.
#![cfg(target_os = "linux")]
#![allow(clippy::too_many_lines)]

use std::{
    collections::HashMap,
    io::Write as _,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use egui_kittest::{TestRenderer, kittest::Queryable};
use egui_wgpu::wgpu;
use serde_json::{Value, json};

#[path = "cef_support/mod.rs"]
mod support;
use support::{Env, Window, now_ticks, open_window, stamp};

/// Counts what this process allocates (the core, the client and the page).
mod counting {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    pub static LIVE: AtomicU64 = AtomicU64::new(0);
    pub struct Counting;
    // SAFETY: every call is forwarded to `System` unchanged; only a counter is touched.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            LIVE.fetch_add(layout.size() as u64, Relaxed);
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            LIVE.fetch_add(layout.size() as u64, Relaxed);
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            LIVE.fetch_sub(layout.size() as u64, Relaxed);
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            LIVE.fetch_sub(layout.size() as u64, Relaxed);
            LIVE.fetch_add(new_size as u64, Relaxed);
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }
}
#[global_allocator]
static ALLOCATOR: counting::Counting = counting::Counting;

// ---- the process ----------------------------------------------------------------------

fn field_kib(path: &str, key: &str) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix(key))
                .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse().ok())
        })
        .unwrap_or(0)
}

/// Every descendant of this process (the helper and the CEF processes under it).
fn descendants() -> Vec<i32> {
    let mut parents = HashMap::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some(parent) = stat.rsplit_once(')').and_then(|(_, rest)| {
            rest.split_whitespace()
                .nth(1)
                .and_then(|p| p.parse::<i32>().ok())
        }) {
            parents.insert(pid, parent);
        }
    }
    let me = std::process::id() as i32;
    parents
        .keys()
        .copied()
        .filter(|&pid| {
            let mut at = pid;
            for _ in 0..64 {
                match parents.get(&at) {
                    Some(&parent) if parent == me => return true,
                    Some(&parent) if parent > 1 => at = parent,
                    _ => return false,
                }
            }
            false
        })
        .collect()
}

// ---- the GPU -----------------------------------------------------------------------------

struct Gpu {
    state: egui_wgpu::RenderState,
    info: wgpu::AdapterInfo,
}

fn gpu() -> Arc<Gpu> {
    let mut setup = egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    setup
        .instance_descriptor
        .backends
        .remove(wgpu::Backends::BROWSER_WEBGPU);
    let software = std::env::var("EVORCH_MEASURE_ADAPTER").as_deref() == Ok("cpu");
    setup.native_adapter_selector = Some(Arc::new(move |adapters, _| {
        let rank = |a: &wgpu::Adapter| match (a.get_info().device_type, software) {
            (wgpu::DeviceType::Cpu, true) => 0,
            (wgpu::DeviceType::DiscreteGpu, false) => 0,
            (wgpu::DeviceType::IntegratedGpu, false) => 1,
            (wgpu::DeviceType::Cpu, false) => 3,
            _ => 2,
        };
        adapters
            .iter()
            .min_by_key(|a| rank(a))
            .cloned()
            .ok_or_else(|| "no adapter".to_owned())
    }));
    let state = egui_kittest::wgpu::create_render_state(
        egui_wgpu::WgpuSetup::CreateNew(setup),
        egui_wgpu::RendererOptions::PREDICTABLE,
    );
    let info = state.adapter.get_info();
    Arc::new(Gpu { state, info })
}

#[derive(Default)]
struct Log {
    uploads: Vec<Upload>,
    paints: Vec<Paint>,
    /// Bytes of the page's textures that are alive, per window.
    texture_bytes: HashMap<usize, u64>,
    /// Keeps only the latest records (a long soak must not grow with its own bookkeeping): the
    /// counters below stay absolute, the vectors are cut back whenever they hold twice as many.
    retain_last: Option<usize>,
    dropped_uploads: usize,
    dropped_paints: usize,
    uploads_per_window: HashMap<usize, usize>,
}

impl Log {
    fn push_upload(&mut self, upload: Upload) {
        *self.uploads_per_window.entry(upload.window).or_default() += 1;
        self.uploads.push(upload);
        if let Some(keep) = self.retain_last
            && self.uploads.len() >= 2 * keep
        {
            let cut = self.uploads.len() - keep;
            self.uploads.drain(..cut);
            self.dropped_uploads += cut;
        }
    }
    fn push_paint(&mut self, paint: Paint) {
        self.paints.push(paint);
        if let Some(keep) = self.retain_last
            && self.paints.len() >= 2 * keep
        {
            let cut = self.paints.len() - keep;
            self.paints.drain(..cut);
            self.dropped_paints += cut;
        }
    }
    /// How many pictures were uploaded so far, dropped records included.
    fn uploads_len(&self) -> usize {
        self.dropped_uploads + self.uploads.len()
    }
    /// The pictures uploaded after the first `seen` ones (a count of `uploads_len`).
    fn uploads_since(&self, seen: usize) -> &[Upload] {
        &self.uploads[seen
            .saturating_sub(self.dropped_uploads)
            .min(self.uploads.len())..]
    }
}
#[allow(dead_code)]
struct Upload {
    window: usize,
    done: u32,
    stamp: Option<u32>,
    size: [usize; 2],
    micros: u64,
    /// The colour (RGB) of the picture's centre pixel.
    centre: [u8; 3],
}
#[allow(dead_code)]
struct Paint {
    window: usize,
    done: u32,
    stamp: Option<u32>,
    micros: u64,
}

/// A renderer that uploads and paints for real and writes down when it finished.
struct Measured {
    window: usize,
    gpu: Arc<Gpu>,
    renderer: egui_wgpu::Renderer,
    log: Arc<Mutex<Log>>,
    live: HashMap<egui::TextureId, u64>,
    last_stamp: Option<u32>,
}

impl Measured {
    fn new(window: usize, gpu: &Arc<Gpu>, log: &Arc<Mutex<Log>>) -> Self {
        Self {
            window,
            gpu: gpu.clone(),
            renderer: egui_wgpu::Renderer::new(
                &gpu.state.device,
                gpu.state.target_format,
                egui_wgpu::RendererOptions::PREDICTABLE,
            ),
            log: log.clone(),
            live: HashMap::new(),
            last_stamp: None,
        }
    }
    fn idle(&self) {
        self.gpu
            .state
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .expect("the device went idle");
    }
}

impl TestRenderer for Measured {
    fn handle_delta(&mut self, delta: &mut egui::TexturesDelta) {
        let started = Instant::now();
        let mut pictures = Vec::new();
        #[expect(clippy::iter_over_hash_type)]
        for (id, images) in delta.set.drain() {
            for image in images {
                if image.pos.is_none() {
                    let egui::ImageData::Color(color) = &image.image;
                    let [w, h] = color.resolution();
                    self.live.insert(id, (w * h * 4) as u64);
                    // The page's pictures; the font atlas and widgets are smaller.
                    if w >= 256 && h >= 144 {
                        let at = |i: usize| color.pixels()[i].r();
                        let c = color.pixels()[(h / 2) * w + w / 2];
                        pictures.push((stamp(at, w, h), [w, h], [c.r(), c.g(), c.b()]));
                    }
                }
                self.renderer.update_texture(
                    &self.gpu.state.device,
                    &self.gpu.state.queue,
                    id,
                    &image,
                );
            }
        }
        #[expect(clippy::iter_over_hash_type)]
        for id in delta.free.drain() {
            self.renderer.free_texture(&id);
            self.live.remove(&id);
        }
        if pictures.is_empty() {
            return;
        }
        // The staged writes go out with an empty submission; the upload has finished when
        // the device is idle again.
        self.gpu.state.queue.submit(std::iter::empty());
        self.idle();
        let done = now_ticks();
        let micros = started.elapsed().as_micros() as u64;
        let mut log = self.log.lock().unwrap();
        let bytes = self.live.values().filter(|b| **b >= 256 * 144 * 4).sum();
        log.texture_bytes.insert(self.window, bytes);
        for (stamp, size, centre) in pictures {
            self.last_stamp = stamp;
            log.push_upload(Upload {
                window: self.window,
                done,
                stamp,
                size,
                micros,
                centre,
            });
        }
    }

    fn render(
        &mut self,
        ctx: &egui::Context,
        output: &egui::FullOutput,
    ) -> Result<image::RgbaImage, String> {
        let started = Instant::now();
        let (device, queue) = (&self.gpu.state.device, &self.gpu.state.queue);
        let size = ctx.content_rect().size() * ctx.pixels_per_point();
        let screen = egui_wgpu::ScreenDescriptor {
            pixels_per_point: ctx.pixels_per_point(),
            size_in_pixels: [size.x.round() as u32, size.y.round() as u32],
        };
        let jobs = ctx.tessellate(output.shapes.clone(), ctx.pixels_per_point());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("measure"),
        });
        let user = self
            .renderer
            .update_buffers(device, queue, &mut encoder, &jobs, &screen);
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("measure target"),
            size: wgpu::Extent3d {
                width: screen.size_in_pixels[0],
                height: screen.size_in_pixels[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.gpu.state.target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("measure pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            self.renderer.render(&mut pass, &jobs, &screen);
        }
        queue.submit(user.into_iter().chain(std::iter::once(encoder.finish())));
        self.idle();
        self.log.lock().unwrap().push_paint(Paint {
            window: self.window,
            done: now_ticks(),
            stamp: self.last_stamp,
            micros: started.elapsed().as_micros() as u64,
        });
        Ok(image::RgbaImage::new(1, 1))
    }
}

// ---- the rig ---------------------------------------------------------------------------

struct Rig {
    env: Env,
    wins: Vec<Window>,
    log: Arc<Mutex<Log>>,
    gpu: Arc<Gpu>,
    tick: Duration,
    next: Instant,
}

impl Rig {
    /// A core holding `pages`, with no window yet.
    async fn bare(gpu: Arc<Gpu>, pages: &[(&str, Vec<u8>, &str)], tick: Duration) -> Self {
        support::use_real_helper();
        let env = support::start(pages).await;
        let log = Arc::new(Mutex::new(Log::default()));
        Self {
            env,
            wins: Vec::new(),
            log,
            gpu,
            tick,
            next: Instant::now(),
        }
    }

    /// One more window of `size`, with no preview open.
    fn add_window(&mut self, size: egui::Vec2) {
        let index = self.wins.len();
        let mut window = open_window(
            &self.env,
            size,
            Some(Measured::new(index, &self.gpu, &self.log)),
        );
        // The device's own limit, as the real window's painter reports it.
        window.harness.input_mut().max_texture_side =
            Some(self.gpu.state.device.limits().max_texture_dimension_2d as usize);
        self.wins.push(window);
    }

    /// One frame of every window; a window that uploaded a picture also paints.
    fn frame(&mut self) {
        for index in 0..self.wins.len() {
            let before = self.log.lock().unwrap().uploads_len();
            self.wins[index].harness.step();
            if self.log.lock().unwrap().uploads_len() > before {
                let _ = self.wins[index].harness.render();
            }
        }
    }

    /// Frames at the rig's rate until `done`. The wait has no limit of its own: the frames are
    /// the measurement tool's pacing, and a run that never gets there is cut by the runner's
    /// timeout (the `measure` nextest profile), not by a wall-clock threshold here.
    async fn until(&mut self, mut done: impl FnMut(&Rig) -> bool) {
        loop {
            self.frame();
            if done(self) {
                return;
            }
            self.pace().await;
        }
    }

    /// Waits for the next frame time of the rig.
    async fn pace(&mut self) {
        self.next += self.tick;
        let now = Instant::now();
        if self.next > now {
            tokio::time::sleep(self.next - now).await;
        } else {
            self.next = now;
        }
    }

    /// Frames at the rig's rate for `duration`: the length of a measurement window.
    async fn run(&mut self, duration: Duration) {
        let end = Instant::now() + duration;
        while Instant::now() < end {
            self.frame();
            self.pace().await;
        }
    }

    /// Frames until the window's session with the core is up (an Open asked for before is
    /// dropped by the snapshot that starts the session).
    async fn until_connected(&mut self, window: usize) {
        self.until(|r| r.wins[window].shared.lock().unwrap().connected)
            .await;
    }

    fn click(&mut self, window: usize, label: &str) {
        self.wins[window].harness.get_by_label(label).click();
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    sorted[(((sorted.len() - 1) as f64) * p).round() as usize]
}
fn quantiles(mut values: Vec<f64>) -> Value {
    values.sort_by(f64::total_cmp);
    json!({
        "n": values.len(),
        "p50": percentile(&values, 0.5),
        "p95": percentile(&values, 0.95),
        "p99": percentile(&values, 0.99),
        "max": values.last().copied().unwrap_or(f64::NAN),
    })
}

fn emit(value: &Value) {
    let line = value.to_string();
    println!("{line}");
    if let Some(path) = std::env::var_os("EVORCH_MEASURE_OUT") {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }
}

/// A snapshot of what the processes hold.
fn sample(rig: &Rig) -> Value {
    let tree = descendants();
    let sum = |key: &str| -> u64 {
        tree.iter()
            .map(|pid| field_kib(&format!("/proc/{pid}/smaps_rollup"), key))
            .sum()
    };
    let rss_tree: u64 = tree
        .iter()
        .map(|pid| field_kib(&format!("/proc/{pid}/status"), "VmRSS:"))
        .sum();
    let texture_bytes: u64 = rig.log.lock().unwrap().texture_bytes.values().sum();
    json!({
        "rss_self_kib": field_kib("/proc/self/status", "VmRSS:"),
        "pss_self_kib": field_kib("/proc/self/smaps_rollup", "Pss:"),
        "rss_helper_tree_kib": rss_tree,
        "pss_helper_tree_kib": sum("Pss:"),
        "heap_live_bytes": counting::LIVE.load(std::sync::atomic::Ordering::Relaxed),
        "fds": std::fs::read_dir("/proc/self/fd").map(|d| d.count()).unwrap_or(0),
        "threads": field_kib("/proc/self/status", "Threads:"),
        "processes_in_helper_tree": tree.len(),
        "texture_bytes_gpu": texture_bytes,
    })
}

/// The page area is the window's width less the page margin and its scroll bar; a window of
/// this width gives a 1280-point wide area (a 720p frame is 1280 wide; its height is what the pane
/// leaves).
const W720: f32 = 1280.0 + 34.0;

// ---- open and scroll a small artifact ------------------------------------------------------

/// A small static page (well under 32 KiB): a fixed layer covering the viewport is green, and
/// turns blue on a scroll down and green on a scroll up. Nothing animates, so a picture whose
/// centre has the expected colour shows the page itself (not a loading or white first frame)
/// or the result of the scroll.
const SCROLL_PAGE: &str = r##"<!doctype html><html><body style="margin:0;height:20000px;background:#fff">
<div id="m" style="position:fixed;inset:0;background:rgb(0,160,80)"></div>
<script>
const m = document.getElementById('m');
let last = window.scrollY;
window.addEventListener('scroll', () => {
  const y = window.scrollY;
  m.style.background = y > last ? 'rgb(0,80,200)' : 'rgb(0,160,80)';
  last = y;
}, { passive: true });
</script></body></html>"##;
const GREEN: [u8; 3] = [0, 160, 80];
const BLUE: [u8; 3] = [0, 80, 200];

fn near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 8)
}

/// Time (ms) from `action` until an uploaded picture's centre has the colour `want`.
async fn until_colour(rig: &mut Rig, action: impl FnOnce(&mut Rig), want: [u8; 3]) -> f64 {
    let seen = rig.log.lock().unwrap().uploads_len();
    let started = Instant::now();
    action(rig);
    rig.until(|r| {
        r.log
            .lock()
            .unwrap()
            .uploads_since(seen)
            .iter()
            .any(|u| near(u.centre, want))
    })
    .await;
    started.elapsed().as_secs_f64() * 1000.0
}

/// The GUI-owned preview path, for docs/dev/renderer-measurement.md §11 (the same scenario and
/// conditions as the baseline measured before the switch): Open of a small HTML artifact until
/// its own content is uploaded, and wheel steps until the page's reaction is uploaded. The
/// first Open in the process also binds and starts the window's helper (cold); the Opens after
/// a close reuse it (warm, inside its idle period). A rough, few-sample comparison, not a gate.
#[test]
#[ignore = "measurement; needs real CEF, a guard bundle and a GPU adapter"]
fn open_and_scroll_small_artifact() {
    let gpu = gpu();
    let count = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let opens = count("EVORCH_MEASURE_OPENS", 3);
    let scrolls = count("EVORCH_MEASURE_SCROLLS", 10);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async move {
            let page = SCROLL_PAGE.as_bytes().to_vec();
            let page_bytes = page.len();
            let mut rig = Rig::bare(
                gpu,
                &[("scroll.html", page, "text/html")],
                Duration::from_millis(16),
            )
            .await;
            rig.add_window(egui::vec2(W720, 1500.0));
            rig.until_connected(0).await;
            rig.run(Duration::from_secs(2)).await;
            let artifact = rig.env.artifacts[0].0.clone();
            let mut open_ms = Vec::new();
            let mut scroll_ms = Vec::new();
            let mut first_upload_ms = Vec::new();
            for round in 0..opens {
                if round > 0 {
                    rig.click(0, &format!("Close {}", artifact.artifact_id));
                    rig.until(|r| {
                        r.wins[0]
                            .harness
                            .query_by_label_contains("Nothing is open")
                            .is_some()
                    })
                    .await;
                    // The pause of the baseline measured before the switch (docs/dev/renderer-measurement.md
                    // §11), shorter than the helper's idle period of 30 s: the helper is reused.
                    rig.run(Duration::from_secs(25)).await;
                }
                let seen = rig.log.lock().unwrap().uploads_len();
                let t0 = now_ticks();
                let target = artifact.clone();
                let opened = until_colour(
                    &mut rig,
                    |r| r.wins[0].shared.lock().unwrap().features.open_preview(target),
                    GREEN,
                )
                .await;
                open_ms.push(opened);
                // The first picture of any content (a white first frame included).
                if let Some(first) = rig.log.lock().unwrap().uploads_since(seen).first() {
                    first_upload_ms.push(f64::from(first.done.wrapping_sub(t0)) / 10.0);
                }
                rig.run(Duration::from_millis(500)).await;
                // The page area starts under the preview's tool row.
                let capture = rig.wins[0].harness.get_by_label("Capture").rect();
                let at = egui::pos2(capture.left() + 300.0, capture.bottom() + 300.0);
                rig.wins[0].harness.hover_at(at);
                rig.run(Duration::from_millis(200)).await;
                for n in 0..scrolls {
                    let down = n % 2 == 0;
                    let ms = until_colour(
                        &mut rig,
                        |r| {
                            r.wins[0].harness.event(egui::Event::MouseWheel {
                                unit: egui::MouseWheelUnit::Point,
                                delta: egui::vec2(0.0, if down { -400.0 } else { 400.0 }),
                                phase: egui::TouchPhase::Move,
                                source: egui::MouseWheelSource::Wheel,
                                modifiers: egui::Modifiers::NONE,
                            });
                        },
                        if down { BLUE } else { GREEN },
                    )
                    .await;
                    scroll_ms.push(json!({ "round": round, "down": down, "ms": ms }));
                    rig.run(Duration::from_millis(300)).await;
                }
            }
            let cold = open_ms.first().copied();
            let warm: Vec<f64> = open_ms.iter().skip(1).copied().collect();
            let scroll_values: Vec<f64> =
                scroll_ms.iter().filter_map(|s| s["ms"].as_f64()).collect();
            emit(&json!({
                "scenario": "open-and-scroll-small-artifact",
                "path": "gui-owned",
                "adapter": { "name": rig.gpu.info.name, "type": format!("{:?}", rig.gpu.info.device_type), "backend": format!("{:?}", rig.gpu.info.backend) },
                "page_bytes": page_bytes,
                "window_points": [W720, 1500.0],
                "open_to_content_upload_ms": open_ms,
                "open_to_content_upload_cold_ms": cold,
                "open_to_content_upload_warm_ms": quantiles(warm),
                "open_to_first_upload_ms": first_upload_ms,
                "wheel_to_reaction_upload_ms": quantiles(scroll_values),
                "wheel_samples": scroll_ms,
                "end": sample(&rig),
            }));
        });
}
