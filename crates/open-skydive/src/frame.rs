use crate::types::{Coord, CoordSpace, ErrorCode, FrameTarget, Result, SkydiveError};
use base64::Engine;
use image::{DynamicImage, ImageFormat, RgbaImage, imageops::FilterType};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::Cursor;

pub const DEFAULT_CAPACITY: usize = 8;
pub const KEYFRAME_FALLBACK_MS: u64 = 2_000;
pub const FRAME_TTL_MS: u64 = 2_000;
pub const MAX_SEQ_GAP: u64 = 3;
pub const MAX_CHANGED_RATIO: f32 = 0.05;

#[derive(Clone, Debug)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub display_id: String,
    pub dpi_scale: f64,
    pub origin_x: f64,
    pub origin_y: f64,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameEncoding {
    Jpeg,
    Png,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EncodeSpec {
    pub max_width: u32,
    pub encoding: FrameEncoding,
    pub jpeg_quality: u8,
}
impl Default for EncodeSpec {
    fn default() -> Self {
        Self {
            max_width: 1280,
            encoding: FrameEncoding::Jpeg,
            jpeg_quality: 80,
        }
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FrameKind {
    Keyframe,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Frame {
    pub seq: u64,
    pub id: String,
    pub captured_at_mono_ms: u64,
    pub emitted_at_mono_ms: u64,
    pub display_id: String,
    pub width: u32,
    pub height: u32,
    pub src_width: u32,
    pub src_height: u32,
    pub scale: f64,
    pub dpi_scale: f64,
    pub origin_x: f64,
    pub origin_y: f64,
    pub kind: FrameKind,
    pub changed_ratio: f32,
    pub encoding: FrameEncoding,
    pub bytes: usize,
    pub hash: String,
    pub payload_base64: String,
    #[serde(skip)]
    raw_rgba: Vec<u8>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FramesSince {
    pub frames: Vec<Frame>,
    pub dropped: u64,
    pub last_seq: u64,
}
pub struct FrameService {
    frames: VecDeque<Frame>,
    capacity: usize,
    next_seq: u64,
    last_keyframe_at: Option<u64>,
    last_source: Option<RawFrame>,
    last_change_at: Option<u64>,
    dropped: u64,
}
impl Default for FrameService {
    fn default() -> Self {
        Self {
            frames: VecDeque::with_capacity(DEFAULT_CAPACITY),
            capacity: DEFAULT_CAPACITY,
            next_seq: 0,
            last_keyframe_at: None,
            last_source: None,
            last_change_at: None,
            dropped: 0,
        }
    }
}
impl FrameService {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            ..Self::default()
        }
    }
    pub fn ingest(
        &mut self,
        raw: RawFrame,
        spec: EncodeSpec,
        now_ms: u64,
        force: bool,
    ) -> Result<Option<Frame>> {
        if raw.width == 0
            || raw.height == 0
            || raw.rgba.len() != raw.width as usize * raw.height as usize * 4
            || !raw.dpi_scale.is_finite()
            || raw.dpi_scale <= 0.0
        {
            return Err(SkydiveError::new(
                ErrorCode::InvalidRequest,
                "invalid frame dimensions, pixel buffer, or dpi scale",
            ));
        }
        let ratio = self
            .last_source
            .as_ref()
            .map(|prev| changed_ratio(prev, &raw))
            .unwrap_or(1.0);
        let fallback = self
            .last_keyframe_at
            .map(|t| now_ms.saturating_sub(t) >= KEYFRAME_FALLBACK_MS)
            .unwrap_or(false);
        if self.last_source.is_some() && !force && ratio < 0.005 && !fallback {
            return Ok(None);
        }
        let image =
            RgbaImage::from_raw(raw.width, raw.height, raw.rgba.clone()).ok_or_else(|| {
                SkydiveError::new(ErrorCode::InvalidRequest, "pixel buffer size mismatch")
            })?;
        let original = DynamicImage::ImageRgba8(image);
        let scaled = if spec.max_width > 0 && raw.width > spec.max_width {
            original.resize(spec.max_width, u32::MAX, FilterType::Triangle)
        } else {
            original
        };
        let (width, height) = (scaled.width(), scaled.height());
        let mut encoded = Cursor::new(Vec::new());
        let format = match spec.encoding {
            FrameEncoding::Jpeg => ImageFormat::Jpeg,
            FrameEncoding::Png => ImageFormat::Png,
        };
        match spec.encoding {
            FrameEncoding::Jpeg => image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut encoded,
                spec.jpeg_quality.clamp(1, 100),
            )
            .encode_image(&scaled.to_rgb8())
            .map_err(|e| SkydiveError::new(ErrorCode::Internal, e.to_string()))?,
            FrameEncoding::Png => scaled
                .write_to(&mut encoded, format)
                .map_err(|e| SkydiveError::new(ErrorCode::Internal, e.to_string()))?,
        };
        let bytes = encoded.into_inner();
        let hash = hex(&Sha256::digest(&bytes));
        self.next_seq += 1;
        let frame = Frame {
            seq: self.next_seq,
            id: self.next_seq.to_string(),
            captured_at_mono_ms: now_ms,
            emitted_at_mono_ms: now_ms,
            display_id: raw.display_id.clone(),
            width,
            height,
            src_width: raw.width,
            src_height: raw.height,
            scale: raw.width as f64 / width as f64,
            dpi_scale: raw.dpi_scale,
            origin_x: raw.origin_x,
            origin_y: raw.origin_y,
            kind: FrameKind::Keyframe,
            changed_ratio: ratio,
            encoding: spec.encoding,
            bytes: bytes.len(),
            hash,
            payload_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
            raw_rgba: raw.rgba.clone(),
        };
        if ratio >= 0.005 {
            self.last_change_at = Some(now_ms);
        }
        self.last_source = Some(raw);
        self.last_keyframe_at = Some(now_ms);
        if self.frames.len() == self.capacity {
            self.frames.pop_front();
            self.dropped += 1;
        }
        self.frames.push_back(frame.clone());
        Ok(Some(frame))
    }
    /// Re-sample the source immediately after a consent delay. If every source
    /// pixel matches the latest frame, refresh its verified timestamp without
    /// publishing a duplicate frame. Otherwise ingest the new observation and let
    /// the caller reject the action as stale.
    pub fn refresh_if_identical(&mut self, raw: RawFrame, now_ms: u64) -> Result<bool> {
        let Some(latest) = self.frames.back_mut() else {
            return Ok(false);
        };
        let identical = latest.src_width == raw.width
            && latest.src_height == raw.height
            && latest.display_id == raw.display_id
            && (latest.dpi_scale - raw.dpi_scale).abs() < 0.001
            && latest.raw_rgba == raw.rgba;
        if identical {
            latest.captured_at_mono_ms = now_ms;
            latest.emitted_at_mono_ms = now_ms;
            self.last_source = Some(raw);
            return Ok(true);
        }
        self.ingest(raw, EncodeSpec::default(), now_ms, false)?;
        Ok(false)
    }

    /// How much the newest observation differs from the frame an action is bound to.
    ///
    /// The bound frame's own `changed_ratio` describes how it differed from its
    /// predecessor, and the first frame of a session has none, so it is 1.0. An
    /// unchanged re-sample is not published, so reading the newest published frame back
    /// would report that stale value as a change that never happened. This compares the
    /// action's own frame against the latest observation instead.
    ///
    /// `None` means the bound frame is no longer buffered and the action must be refused.
    pub fn change_since(&self, frame_id: &str, seq: u64) -> Option<f32> {
        let frame = self
            .frames
            .iter()
            .find(|f| f.id == frame_id && f.seq == seq)?;
        let latest = self.last_source.as_ref()?;
        if frame.src_width != latest.width
            || frame.src_height != latest.height
            || frame.raw_rgba.len() != latest.rgba.len()
        {
            return Some(1.0);
        }
        Some(changed_ratio_frames_against(&frame.raw_rgba, &latest.rgba))
    }

    pub fn latest(&self) -> Option<&Frame> {
        self.frames.back()
    }
    pub fn since(&self, seq: u64, limit: usize) -> FramesSince {
        let first = self
            .frames
            .front()
            .map(|f| f.seq)
            .unwrap_or(self.next_seq + 1);
        let dropped = if seq + 1 < first { first - seq - 1 } else { 0 };
        let frames = self
            .frames
            .iter()
            .filter(|f| f.seq > seq)
            .take(limit)
            .cloned()
            .collect();
        FramesSince {
            frames,
            dropped,
            last_seq: self.next_seq,
        }
    }
    pub fn resolve(&self, target: &FrameTarget, now_ms: u64) -> Result<Coord> {
        if target.space != CoordSpace::FramePx {
            return Err(SkydiveError::new(
                ErrorCode::InvalidRequest,
                "target coordinate space must be frame_px",
            ));
        }
        let frame = self
            .frames
            .iter()
            .find(|f| f.id == target.frame_id && f.seq == target.base_seq)
            .ok_or_else(|| {
                SkydiveError::new(ErrorCode::FrameExpired, "frame is no longer buffered")
            })?;
        let latest = self
            .frames
            .back()
            .ok_or_else(|| SkydiveError::new(ErrorCode::FrameExpired, "no current frame"))?;
        if now_ms.saturating_sub(frame.captured_at_mono_ms) > FRAME_TTL_MS
            || latest.seq.saturating_sub(frame.seq) > MAX_SEQ_GAP
            || changed_ratio_frames(frame, latest) > MAX_CHANGED_RATIO
        {
            return Err(SkydiveError::new(
                ErrorCode::FrameExpired,
                "frame is stale; capture a new frame and locate the target again",
            ));
        }
        if frame.display_id != target.display_id
            || (frame.dpi_scale - target.dpi_scale).abs() > 0.001
        {
            return Err(SkydiveError::new(
                ErrorCode::InvalidRequest,
                "displayId or dpiScale does not match the source frame",
            ));
        }
        if target.x < 0.0
            || target.y < 0.0
            || target.x >= frame.width as f64
            || target.y >= frame.height as f64
        {
            return Err(SkydiveError::new(
                ErrorCode::InvalidRequest,
                "frame coordinates are outside the captured image",
            ));
        }
        Ok(Coord {
            space: CoordSpace::LogicalPt,
            x: frame.origin_x + target.x * frame.scale / frame.dpi_scale,
            y: frame.origin_y + target.y * frame.scale / frame.dpi_scale,
            display_id: frame.display_id.clone(),
            dpi_scale: frame.dpi_scale,
        })
    }
    pub fn is_stable(&self, now_ms: u64, quiet_ms: u64) -> bool {
        self.last_change_at
            .map(|t| now_ms.saturating_sub(t) >= quiet_ms)
            .unwrap_or(false)
    }
    pub fn stats(&self) -> (usize, u64, u64) {
        (self.frames.len(), self.dropped, self.next_seq)
    }
    pub fn clear(&mut self) {
        self.frames.clear();
        self.last_source = None;
        self.last_keyframe_at = None;
        self.last_change_at = None;
    }
}
fn changed_ratio(a: &RawFrame, b: &RawFrame) -> f32 {
    if a.width != b.width || a.height != b.height || a.rgba.len() != b.rgba.len() {
        return 1.0;
    }
    let pixels = (a.width as usize * a.height as usize).max(1);
    let changed = a
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.rgba.as_chunks::<4>().0.iter())
        .filter(|(x, y)| x.iter().zip(y.iter()).any(|(u, v)| u.abs_diff(*v) > 8))
        .count();
    changed as f32 / pixels as f32
}
fn changed_ratio_frames_against(stored: &[u8], newest: &[u8]) -> f32 {
    let pixels = (stored.len() / 4).max(1);
    let changed = stored
        .as_chunks::<4>()
        .0
        .iter()
        .zip(newest.as_chunks::<4>().0.iter())
        .filter(|(x, y)| x.iter().zip(y.iter()).any(|(u, v)| u.abs_diff(*v) > 8))
        .count();
    changed as f32 / pixels as f32
}
fn changed_ratio_frames(a: &Frame, b: &Frame) -> f32 {
    if a.src_width != b.src_width
        || a.src_height != b.src_height
        || a.raw_rgba.len() != b.raw_rgba.len()
    {
        return 1.0;
    }
    let pixels = (a.src_width as usize * a.src_height as usize).max(1);
    a.raw_rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.raw_rgba.as_chunks::<4>().0.iter())
        .filter(|(x, y)| x.iter().zip(y.iter()).any(|(u, v)| u.abs_diff(*v) > 8))
        .count() as f32
        / pixels as f32
}
fn hex(bytes: &[u8]) -> String {
    const CHARS: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(CHARS[(b >> 4) as usize] as char);
        out.push(CHARS[(b & 15) as usize] as char);
    }
    out
}
