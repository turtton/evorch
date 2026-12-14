//! The fixed shape of every ffprobe/ffmpeg command line, the probe output check,
//! the pre-launch request check and the JPEG stream splitter. Nothing here starts
//! a process or touches a file.

use std::path::Path;

use crate::image::MAX_IMAGE_BYTES;

use super::{FrameRequest, MAX_CALL_DATA_URL_BYTES, MAX_FRAMES_PER_CALL, jpeg_data_url_len};

pub(super) const DEFAULT_FPS: f64 = 1.0;
pub(super) const MAX_FPS: f64 = 30.0;
/// ffmpeg is given the rate with six decimals; below this it would read as zero.
const MIN_FPS: f64 = 1e-6;
pub(super) const DEFAULT_LONG_SIDE: u32 = 768;
pub(super) const MAX_SIDE: u32 = 1536;

/// The container a file is read as, forced by its extension. The probe checks the
/// demuxer that actually ran against it, so a file cannot choose its own format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoKind {
    demuxer: &'static str,
    media_type: &'static str,
}

impl VideoKind {
    #[must_use]
    pub fn from_path(path: &Path) -> Option<Self> {
        let (demuxer, media_type) = match path.extension()?.to_str()?.to_ascii_lowercase().as_str()
        {
            "mp4" | "m4v" => ("mov", "video/mp4"),
            "mov" => ("mov", "video/quicktime"),
            "webm" => ("matroska", "video/webm"),
            "mkv" => ("matroska", "video/x-matroska"),
            _ => return None,
        };
        Some(Self {
            demuxer,
            media_type,
        })
    }

    #[must_use]
    pub const fn media_type(self) -> &'static str {
        self.media_type
    }

    /// The fd-only protocol whitelist, `-f <demuxer>` and, for mov,
    /// `-enable_drefs 0` (no external data references).
    fn input_options(self) -> Vec<String> {
        let mut options = vec!["-protocol_whitelist".to_owned(), "fd".to_owned()];
        options.extend(["-f".to_owned(), self.demuxer.to_owned()]);
        if self.demuxer == "mov" {
            options.extend(["-enable_drefs".to_owned(), "0".to_owned()]);
        }
        options
    }
}

pub(super) fn probe_args(kind: VideoKind) -> Vec<String> {
    let mut args: Vec<String> = ["-v", "error", "-hide_banner"].map(str::to_owned).into();
    args.extend(kind.input_options());
    args.extend(
        [
            "-show_entries",
            "format=format_name,duration:stream=index,codec_type,width,height,avg_frame_rate:stream_side_data=rotation",
            "-of",
            "json",
            "-i",
            "fd:",
        ]
        .map(str::to_owned),
    );
    args
}

/// Arguments that list the protocols this ffprobe was built with.
pub(super) fn protocols_args() -> Vec<String> {
    ["-hide_banner", "-protocols"].map(str::to_owned).into()
}

/// Whether the `-protocols` listing holds the `fd` protocol.
pub(super) fn lists_fd_protocol(listing: &[u8]) -> bool {
    String::from_utf8_lossy(listing)
        .lines()
        .any(|line| line.trim() == "fd")
}

pub(super) fn decode_args(kind: VideoKind, plan: &Plan) -> Vec<String> {
    let mut args: Vec<String> = ["-nostdin", "-v", "error", "-hide_banner"]
        .map(str::to_owned)
        .into();
    args.extend(kind.input_options());
    args.extend([
        "-ss".to_owned(),
        format!("{:.3}", plan.start),
        "-to".to_owned(),
        format!("{:.3}", plan.end),
        "-i".to_owned(),
        "fd:".to_owned(),
    ]);
    args.extend(["-map", "0:v:0", "-an", "-sn", "-dn"].map(str::to_owned));
    args.extend([
        "-vf".to_owned(),
        // `eof_action=pass` keeps the last frame of a range shorter than one frame period.
        format!(
            "fps={:.6}:eof_action=pass,scale={}:{}",
            plan.fps, plan.width, plan.height
        ),
        "-frames:v".to_owned(),
        plan.frames.to_string(),
    ]);
    args.extend(["-f", "image2pipe", "-c:v", "mjpeg", "-q:v", "5", "pipe:1"].map(str::to_owned));
    args
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Probe {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub source_fps: f64,
}

/// The probe's JSON, accepted only when the forced demuxer ran, there is a video
/// stream and the duration is a finite positive number.
pub(super) fn parse_probe(stdout: &[u8], kind: VideoKind) -> Result<Probe, &'static str> {
    let json: serde_json::Value =
        serde_json::from_slice(stdout).map_err(|_| "the probe output is not understood")?;
    let format = &json["format"];
    let forced = format["format_name"]
        .as_str()
        .is_some_and(|names| names.split(',').any(|name| name == kind.demuxer));
    if !forced {
        return Err("the file is not in the container its extension names");
    }
    let duration = format["duration"]
        .as_str()
        .and_then(|text| text.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .ok_or("the video has no usable duration")?;
    let stream = json["streams"]
        .as_array()
        .and_then(|streams| {
            streams
                .iter()
                .find(|stream| stream["codec_type"] == "video")
        })
        .ok_or("the file has no video stream")?;
    let side = |key: &str| {
        stream[key]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
    };
    let (Some(width), Some(height)) = (side("width"), side("height")) else {
        return Err("the video stream has no size");
    };
    // ffmpeg turns the picture upright before any filter, so sizes are the displayed ones.
    let quarter_turn = stream["side_data_list"]
        .as_array()
        .and_then(|list| list.iter().find_map(|data| data["rotation"].as_f64()))
        .is_some_and(|degrees| degrees.is_finite() && (degrees.abs().round() as i64) % 180 == 90);
    let (width, height) = if quarter_turn {
        (height, width)
    } else {
        (width, height)
    };
    Ok(Probe {
        duration,
        width,
        height,
        source_fps: stream["avg_frame_rate"]
            .as_str()
            .and_then(parse_rate)
            .unwrap_or(0.0),
    })
}

fn parse_rate(text: &str) -> Option<f64> {
    let (num, den) = text.split_once('/')?;
    let (num, den) = (num.parse::<f64>().ok()?, den.parse::<f64>().ok()?);
    (den != 0.0 && (num / den).is_finite()).then(|| num / den)
}

/// A request that passed every check that needs no process.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Plan {
    pub start: f64,
    pub end: f64,
    pub fps: f64,
    pub frames: u32,
    pub width: u32,
    pub height: u32,
}

impl Plan {
    /// The data URL bytes set aside before the decoder starts: every frame at the
    /// largest size one image may have, capped by what one call may return.
    pub(super) fn reserve(&self) -> u64 {
        (u64::from(self.frames) * jpeg_data_url_len(MAX_IMAGE_BYTES as u64))
            .min(MAX_CALL_DATA_URL_BYTES)
    }
}

/// Checks a request against the probed video. Every refusal happens before a
/// process or a reservation exists.
pub(super) fn plan(request: &FrameRequest, probe: &Probe) -> Result<Plan, String> {
    if request.crop_requested {
        return Err("Cropping is not supported; request the whole frame.".into());
    }
    if !request.frames_requested {
        return Err("Only frames can be returned for a video; audio is not provided.".into());
    }
    let start = request.start_seconds;
    if !start.is_finite() || start < 0.0 {
        return Err("start_seconds must be a number of at least 0.".into());
    }
    let end = match request.end_seconds {
        Some(end) if !end.is_finite() => return Err("end_seconds must be a number.".into()),
        Some(end) => end.min(probe.duration),
        None => probe.duration,
    };
    if end <= start {
        return Err(format!(
            "The requested range is empty; the video is {:.1} s long.",
            probe.duration
        ));
    }
    let fps = request.fps.unwrap_or(DEFAULT_FPS);
    if !fps.is_finite() || !(MIN_FPS..=MAX_FPS).contains(&fps) {
        return Err(format!("fps must be between {MIN_FPS:.6} and {MAX_FPS}."));
    }
    let wanted = ((end - start) * fps - 1e-9).ceil().max(1.0);
    if wanted > f64::from(MAX_FRAMES_PER_CALL) {
        return Err(format!(
            "That range would return more than {MAX_FRAMES_PER_CALL} frames; request a shorter interval or a lower fps."
        ));
    }
    let (width, height) = output_size(request.size, probe)?;
    Ok(Plan {
        start,
        end,
        fps,
        frames: wanted as u32,
        width,
        height,
    })
}

/// Even output dimensions: the requested ones (rounded up), or the source scaled
/// so its long side is at most `DEFAULT_LONG_SIDE`.
fn output_size(requested: Option<(u32, u32)>, probe: &Probe) -> Result<(u32, u32), String> {
    let even = |value: u32| (value + value % 2).max(2);
    if let Some((width, height)) = requested {
        if width == 0 || height == 0 || width.max(height) > MAX_SIDE {
            return Err(format!(
                "size must be between 1 and {MAX_SIDE} pixels on both sides."
            ));
        }
        return Ok((even(width), even(height)));
    }
    let long = probe.width.max(probe.height);
    if long <= DEFAULT_LONG_SIDE {
        return Ok((even(probe.width), even(probe.height)));
    }
    let scale = f64::from(DEFAULT_LONG_SIDE) / f64::from(long);
    let side = |value: u32| even((f64::from(value) * scale).round() as u32);
    Ok((side(probe.width), side(probe.height)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SplitError {
    NotJpeg,
    FrameTooLarge,
    TooLarge,
}

/// Cuts decoder output into JPEG frames (SOI .. EOI) as it is read, and counts the
/// data URL bytes of what has arrived, including the frame in progress.
pub(super) struct FrameSplitter {
    current: Vec<u8>,
    previous_ff: bool,
    frames: Vec<Vec<u8>>,
    completed_data_url_bytes: u64,
    reserve: u64,
    wanted: usize,
}

impl FrameSplitter {
    pub(super) fn new(reserve: u64, wanted: usize) -> Self {
        Self {
            current: Vec::new(),
            previous_ff: false,
            frames: Vec::new(),
            completed_data_url_bytes: 0,
            reserve,
            wanted,
        }
    }

    pub(super) fn frame_count(&self) -> usize {
        self.frames.len()
    }

    pub(super) fn has_partial_frame(&self) -> bool {
        !self.current.is_empty()
    }

    pub(super) fn into_frames(self) -> Vec<Vec<u8>> {
        self.frames
    }

    /// Feeds one chunk. Stops at the first violation; the caller kills the decoder.
    /// Whatever follows the last wanted frame's EOI, in this chunk or later, is ignored.
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<(), SplitError> {
        for &byte in chunk {
            if self.frames.len() >= self.wanted {
                break;
            }
            match (self.current.len(), byte) {
                (0, 0xff) | (1, 0xd8) => {}
                (0 | 1, _) => return Err(SplitError::NotJpeg),
                _ => {}
            }
            self.current.push(byte);
            if self.current.len() > MAX_IMAGE_BYTES {
                return Err(SplitError::FrameTooLarge);
            }
            if self.previous_ff && byte == 0xd9 {
                let frame = std::mem::take(&mut self.current);
                self.completed_data_url_bytes += jpeg_data_url_len(frame.len() as u64);
                self.frames.push(frame);
                self.previous_ff = false;
            } else {
                self.previous_ff = byte == 0xff;
            }
            if self.total_data_url_bytes() > self.reserve {
                return Err(SplitError::TooLarge);
            }
        }
        Ok(())
    }

    fn total_data_url_bytes(&self) -> u64 {
        let partial = if self.current.is_empty() {
            0
        } else {
            jpeg_data_url_len(self.current.len() as u64)
        };
        self.completed_data_url_bytes + partial
    }
}
