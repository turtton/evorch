//! Pixels: a raw BGRA frame to a texture, and a Capture PNG to a bounded image.
//!
//! Receiving is the local renderer owner's business; this runs on the GUI thread
//! at render time (a frame is converted and uploaded once, at most one frame
//! per tab per render) except for the PNG decode, which runs on a helper
//! thread (a few at most) and hands the image back through a channel the
//! render polls.
use std::{
    io::Cursor,
    sync::{Arc, Condvar, Mutex, mpsc},
};

#[cfg(not(target_arch = "wasm32"))]
use egui::Color32;
use egui::{ColorImage, Context, TextureHandle, TextureOptions};
use image::{ImageReader, Limits};
#[cfg(not(target_arch = "wasm32"))]
use renderer_ipc::ReceivedFrame;

/// The largest image either side shows, the renderer's own viewport bound.
pub(super) const MAX_WIDTH: u32 = 3840;
pub(super) const MAX_HEIGHT: u32 = 2160;
/// Memory the decoder may allocate for one Capture (RGBA of the largest image).
const MAX_DECODE_BYTES: u64 = MAX_WIDTH as u64 * MAX_HEIGHT as u64 * 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PixelError {
    Size,
    Short,
    Decode(String),
}

impl PixelError {
    pub fn describe(&self) -> String {
        match self {
            Self::Size => "image size is outside the supported range".to_owned(),
            Self::Short => "frame is shorter than its size".to_owned(),
            Self::Decode(error) => format!("image could not be decoded: {error}"),
        }
    }
}

/// A frame of premultiplied BGRA8, `width * height * 4` bytes, as an image.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn bgra_to_image(frame: &ReceivedFrame) -> Result<ColorImage, PixelError> {
    let (w, h) = (frame.width, frame.height);
    if w == 0 || h == 0 || w > MAX_WIDTH || h > MAX_HEIGHT {
        return Err(PixelError::Size);
    }
    let (w, h) = (w as usize, h as usize);
    if frame.bgra.len() < w * h * 4 {
        return Err(PixelError::Short);
    }
    let pixels = frame.bgra[..w * h * 4]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| Color32::from_rgba_premultiplied(px[2], px[1], px[0], px[3]))
        .collect();
    Ok(ColorImage::new([w, h], pixels))
}

/// A decoded Capture: dimensions are read from the header and checked before
/// the decoder allocates anything.
pub(super) fn decode_capture(bytes: &[u8]) -> Result<ColorImage, PixelError> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| PixelError::Decode(e.to_string()))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_WIDTH);
    limits.max_image_height = Some(MAX_HEIGHT);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|e| PixelError::Decode(e.to_string()))?;
    let rgba = decoded.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    if size[0] == 0 || size[1] == 0 {
        return Err(PixelError::Size);
    }
    Ok(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

/// A card snapshot's Capture as a picture of at most `max_w` x `max_h`, in proportion. The
/// decoder is held to the same limits as [`decode_capture`] before it allocates, and the large
/// image is gone when this returns.
pub(super) fn decode_thumbnail(
    bytes: &[u8],
    max_w: u32,
    max_h: u32,
) -> Result<ColorImage, PixelError> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| PixelError::Decode(e.to_string()))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_WIDTH);
    limits.max_image_height = Some(MAX_HEIGHT);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    let rgba = reader
        .decode()
        .map_err(|e| PixelError::Decode(e.to_string()))?
        .to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    if w == 0 || h == 0 {
        return Err(PixelError::Size);
    }
    // Never enlarged: a picture smaller than the frame stays as it is.
    let scale = (f64::from(max_w) / f64::from(w))
        .min(f64::from(max_h) / f64::from(h))
        .min(1.0);
    let (tw, th) = (
        ((f64::from(w) * scale).round() as u32).max(1),
        ((f64::from(h) * scale).round() as u32).max(1),
    );
    let small = image::imageops::thumbnail(&rgba, tw, th);
    Ok(ColorImage::from_rgba_unmultiplied(
        [small.width() as usize, small.height() as usize],
        small.as_raw(),
    ))
}

/// Decoder threads that may be alive at once. A decode cannot be interrupted,
/// so a thread counts until it really ends, also when its job was dropped.
pub(super) const MAX_DECODERS: usize = 2;

/// How many decoder threads are alive. Cloned into each thread; the count is
/// released when the thread ends.
#[derive(Clone, Default)]
pub(super) struct Decoders(Arc<(Mutex<usize>, Condvar)>);

struct Permit(Decoders);

impl Decoders {
    fn acquire(&self) -> Option<Permit> {
        let mut active = self.0.0.lock().ok()?;
        if *active >= MAX_DECODERS {
            return None;
        }
        *active += 1;
        Some(Permit(self.clone()))
    }

    /// Blocks until at most `n` decoder threads are alive (tests: the signal
    /// that a thread ended).
    #[cfg(all(test, target_os = "linux"))]
    pub fn wait_at_most(&self, n: usize) {
        let guard = self.0.0.lock().unwrap();
        drop(self.0.1.wait_while(guard, |active| *active > n).unwrap());
    }

    #[cfg(all(test, target_os = "linux"))]
    pub fn active(&self) -> usize {
        *self.0.0.lock().unwrap()
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Ok(mut active) = (self.0).0.0.lock() {
            *active -= 1;
        }
        (self.0).0.1.notify_all();
    }
}

/// One decode in the background. Dropping it discards the result; the thread
/// still counts against [`MAX_DECODERS`] until it ends.
pub(super) struct DecodeJob {
    result: mpsc::Receiver<Result<ColorImage, PixelError>>,
    /// A result a test took off the channel to know the decode finished.
    #[cfg(test)]
    waited: Mutex<Option<Result<ColorImage, PixelError>>>,
}

impl DecodeJob {
    /// `None` when every decoder is busy or the thread cannot start; the
    /// bytes are dropped then.
    pub fn start(bytes: Vec<u8>, repaint: Context, decoders: &Decoders) -> Option<Self> {
        Self::start_with(bytes, repaint, decoders, decode_capture)
    }

    pub fn start_with(
        bytes: Vec<u8>,
        repaint: Context,
        decoders: &Decoders,
        decode: impl FnOnce(&[u8]) -> Result<ColorImage, PixelError> + Send + 'static,
    ) -> Option<Self> {
        let permit = decoders.acquire()?;
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("browser-capture-decode".into())
            .spawn(move || {
                let result = decode(&bytes);
                drop(bytes);
                // A dropped job has no receiver; the image is discarded here.
                if tx.send(result).is_ok() {
                    repaint.request_repaint();
                }
                drop(permit);
            })
            .ok()?;
        Some(Self {
            result: rx,
            #[cfg(test)]
            waited: Mutex::default(),
        })
    }

    /// The result if the decode finished. A decode that could not even start
    /// reports as a failure.
    pub fn poll(&self) -> Option<Result<ColorImage, PixelError>> {
        #[cfg(test)]
        if let Some(result) = self.waited.lock().unwrap().take() {
            return Some(result);
        }
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(PixelError::Decode("decoder stopped".to_owned())))
            }
        }
    }

    /// Blocks until the decode finished (tests: an explicit completion signal);
    /// the result is then returned by the next `poll`.
    #[cfg(all(test, target_os = "linux"))]
    pub fn wait_ready(&self) {
        let result = self
            .result
            .recv()
            .unwrap_or_else(|_| Err(PixelError::Decode("decoder stopped".to_owned())));
        *self.waited.lock().unwrap() = Some(result);
    }
}

/// The texture of the picture on screen. It is uploaded from the GUI thread
/// only, replaced when the size changes and dropped on `clear`.
#[derive(Default)]
pub(super) struct Picture {
    texture: Option<TextureHandle>,
    /// Sequence of the frame on screen, for frames.
    pub sequence: Option<u64>,
}

impl Picture {
    pub fn show(&mut self, ctx: &Context, name: &str, image: ColorImage, sequence: Option<u64>) {
        self.sequence = sequence;
        // egui panics on a texture larger than the device's limit: such a picture (a frame
        // sized before the limit was known) is not shown.
        let side = ctx.input(|i| i.max_texture_side);
        if image.resolution()[0] > side || image.resolution()[1] > side {
            self.texture = None;
            return;
        }
        match &mut self.texture {
            Some(texture) => texture.set(image, TextureOptions::LINEAR),
            None => self.texture = Some(ctx.load_texture(name, image, TextureOptions::LINEAR)),
        }
    }

    pub fn clear(&mut self) {
        self.texture = None;
        self.sequence = None;
    }

    pub fn texture(&self) -> Option<&TextureHandle> {
        self.texture.as_ref()
    }
}
