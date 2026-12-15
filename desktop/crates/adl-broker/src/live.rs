//! Live view: an agent watches a display instead of asking for a screenshot after every step.
//!
//! The broker keeps, per agent, the last frame that agent was shown. `watch` waits until the
//! display differs from it and has stopped changing, then returns only the rectangle that
//! changed, how long it took, and a capture id for that rectangle so points in the small image
//! can be clicked directly. The first look (or a large change) returns the whole display.
//!
//! Frames come from the backend's live stream when it has one (the compositor sends pixels only
//! when they change, so an idle screen costs nothing); otherwise from screenshots, sampled more
//! slowly. One view never mixes the two: a stream frame may carry the pointer where a screenshot
//! does not, and that would read as a change.
//!
//! Nothing is written anywhere and frames are dropped when the task or session ends, the layer
//! stops, or the view has been idle for `Config::live_idle_ms`.

use crate::adapter::PixelRect;
use crate::broker::{Broker, Principal};
use crate::util::{now_ms, random_id};
use adl_schema::coords::CaptureMeta;
use adl_schema::*;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const DEFAULT_TIMEOUT_MS: u64 = 3_000;
pub const MAX_TIMEOUT_MS: u64 = 15_000;
pub const DEFAULT_SETTLE_MS: u64 = 250;
pub const MAX_SETTLE_MS: u64 = 2_000;
/// Changes smaller than this do not end a plain wait: a blinking caret is not news.
pub const DEFAULT_MIN_PIXELS: u32 = 200;
/// Padding around the changed rectangle, for context.
const PAD: u32 = 24;
const STREAM_TICK_MS: u64 = 50;
const SHOT_TICK_MS: u64 = 300;
/// How long to wait for a stream's first frame before this view uses screenshots instead.
const FIRST_FRAME_MS: u64 = 600;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct WatchRequest {
    pub display: String,
    pub timeout_ms: Option<u64>,
    pub settle_ms: Option<u64>,
    pub min_pixels: Option<u32>,
    /// Forget what this agent last saw and return the whole display.
    #[serde(default)]
    pub reset: bool,
    /// Only note the display as it is now (no image): the next watch reports what changed since.
    #[serde(default)]
    pub mark: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct WatchResult {
    /// The display differs from what this agent last saw.
    pub changed: bool,
    /// The image is the whole display, not a changed rectangle.
    pub keyframe: bool,
    /// The display had stopped changing for `settle_ms` when this was taken.
    pub settled: bool,
    pub waited_ms: u64,
    /// Time since this agent's previous look at this display.
    pub since_last_look_ms: Option<u64>,
    pub changed_pixels: u64,
    /// Where the image sits in the display, in display pixels.
    pub region: Option<Region>,
    pub display_pixel_width: u32,
    pub display_pixel_height: u32,
    /// "stream" or "screenshot".
    pub source: &'static str,
    /// Frames looked at while waiting.
    pub frames: u32,
    #[serde(flatten)]
    pub meta: Option<CaptureMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub png_base64: Option<String>,
}

#[derive(Clone)]
struct Frame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

struct View {
    display: String,
    frame: Frame,
    seq: Option<u64>,
    stream: bool,
    last_look: Instant,
    last_look_ms: u64,
}

#[derive(Default)]
pub struct LiveInner {
    views: HashMap<String, View>,
    /// Who holds the backend's frame stream: recordings and views.
    stream_users: usize,
}

/// Changed pixel count and bounding box between two frames of the same size.
fn diff(a: &Frame, b: &Frame) -> (u64, Option<Region>) {
    let stride = a.width as usize * 4;
    let (mut n, mut x0, mut x1, mut y0, mut y1) = (0u64, u32::MAX, 0u32, u32::MAX, 0u32);
    for (y, (ra, rb)) in a.rgba.chunks_exact(stride).zip(b.rgba.chunks_exact(stride)).enumerate() {
        if ra == rb {
            continue;
        }
        for (x, (pa, pb)) in ra.as_chunks::<4>().0.iter().zip(rb.as_chunks::<4>().0).enumerate() {
            if pa[..3] != pb[..3] {
                n += 1;
                x0 = x0.min(x as u32);
                x1 = x1.max(x as u32);
                y0 = y0.min(y as u32);
                y1 = y1.max(y as u32);
            }
        }
    }
    if n == 0 { (0, None) } else { (n, Some(Region { x: x0, y: y0, width: x1 - x0 + 1, height: y1 - y0 + 1 })) }
}

fn decode_png(png_bytes: &[u8]) -> Result<Frame> {
    let mut dec = png::Decoder::new(png_bytes);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().map_err(|e| AdlError::internal(format!("decode capture: {e}")))?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).map_err(|e| AdlError::internal(format!("decode capture: {e}")))?;
    let n = info.color_type.samples();
    let px = (info.width * info.height) as usize;
    let mut rgba = Vec::with_capacity(px * 4);
    for p in buf[..px * n].chunks_exact(n) {
        match n {
            1 => rgba.extend_from_slice(&[p[0], p[0], p[0], 255]),
            2 => rgba.extend_from_slice(&[p[0], p[0], p[0], p[1]]),
            3 => rgba.extend_from_slice(&[p[0], p[1], p[2], 255]),
            _ => rgba.extend_from_slice(&p[..4]),
        }
    }
    Ok(Frame { width: info.width, height: info.height, rgba })
}

fn encode_png(f: &Frame, r: Region) -> Result<Vec<u8>> {
    let mut rgb = Vec::with_capacity((r.width * r.height * 3) as usize);
    for y in r.y..r.y + r.height {
        let row = (y * f.width + r.x) as usize * 4;
        for p in f.rgba[row..row + r.width as usize * 4].as_chunks::<4>().0 {
            rgb.extend_from_slice(&p[..3]);
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, r.width, r.height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut wr = enc.write_header().map_err(|e| AdlError::internal(e.to_string()))?;
        wr.write_image_data(&rgb).map_err(|e| AdlError::internal(e.to_string()))?;
    }
    Ok(out)
}

fn pad(r: Region, w: u32, h: u32) -> Region {
    let (x, y) = (r.x.saturating_sub(PAD), r.y.saturating_sub(PAD));
    Region { x, y, width: (r.x + r.width + PAD).min(w) - x, height: (r.y + r.height + PAD).min(h) - y }
}

impl Broker {
    fn live(&self) -> std::sync::MutexGuard<'_, LiveInner> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take a share of the backend's frame stream, starting it for the first holder. False: the
    /// backend has no stream and nothing was taken.
    pub(crate) fn frame_stream_acquire(&self) -> bool {
        let mut l = self.live();
        if l.stream_users == 0 && !self.adapter.start_frame_stream() {
            return false;
        }
        l.stream_users += 1;
        true
    }

    pub(crate) fn frame_stream_release(&self) {
        let mut l = self.live();
        l.stream_users = l.stream_users.saturating_sub(1);
        if l.stream_users == 0 {
            self.adapter.stop_frame_stream();
        }
    }

    fn drop_views(&self, keep: impl Fn(&str, &View) -> bool) {
        let gone: Vec<View> = {
            let mut l = self.live();
            let keys: Vec<String> = l.views.iter().filter(|(k, v)| !keep(k, v)).map(|(k, _)| k.clone()).collect();
            keys.iter().filter_map(|k| l.views.remove(k)).collect()
        };
        for v in gone {
            if v.stream {
                self.frame_stream_release();
            }
        }
    }

    /// Drop every agent's view (the layer stopped, or the person took a step by hand).
    pub(crate) fn live_forget_all(&self) {
        self.drop_views(|_, _| false);
    }

    /// Drop views nobody has looked at for a while. Called from the session pump, so a stream
    /// is not left running for an agent that went away.
    pub(crate) fn live_sweep(&self) {
        if self.live().views.is_empty() {
            return;
        }
        let idle = Duration::from_millis(self.cfg.live_idle_ms);
        self.drop_views(|_, v| v.last_look.elapsed() < idle);
    }

    /// Whether any agent is watching, and whether the stream is on (status and tests).
    pub fn live_state(&self) -> (usize, usize) {
        let l = self.live();
        (l.views.len(), l.stream_users)
    }

    /// One frame of `display`. With `stream`, None when the compositor sent nothing new since `seq`.
    fn live_sample(&self, display: &str, stream: bool, seq: Option<u64>) -> Result<Option<(Frame, Option<u64>)>> {
        if !stream {
            let (png, _, _) = self.adapter.capture(display)?;
            return Ok(Some((decode_png(&png)?, None)));
        }
        let Some(probe) = self.adapter.stream_pixels(display, None) else { return Ok(None) };
        if seq == Some(probe.seq) {
            return Ok(None);
        }
        let full = PixelRect { x: 0, y: 0, width: probe.width, height: probe.height };
        let Some(got) = self.adapter.stream_pixels(display, Some(full)) else { return Ok(None) };
        let c = got.crop.unwrap_or(full);
        if got.rgba.len() != (c.width * c.height * 4) as usize || c.width == 0 || c.height == 0 {
            return Ok(None);
        }
        Ok(Some((Frame { width: c.width, height: c.height, rgba: got.rgba }, Some(got.seq))))
    }

    /// Open this agent's view of `display`: the stream when there is one and it has a frame.
    fn live_open(&self, display: &str) -> Result<(Frame, Option<u64>, bool)> {
        if self.frame_stream_acquire() {
            let t0 = Instant::now();
            loop {
                if let Some((f, seq)) = self.live_sample(display, true, None)? {
                    return Ok((f, seq, true));
                }
                if t0.elapsed() >= Duration::from_millis(FIRST_FRAME_MS) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(STREAM_TICK_MS));
            }
            self.frame_stream_release();
        }
        let (f, _) = self.live_sample(display, false, None)?.ok_or_else(|| AdlError::internal("no capture"))?;
        Ok((f, None, false))
    }

    /// Wait for `display` to differ from what this agent last saw and to stop changing, then
    /// return what changed. See the module documentation.
    pub fn watch(&self, p: &Principal, req: &WatchRequest) -> Result<WatchResult> {
        let gen0 = self.require_enabled()?;
        self.require_display_capture(p)?;
        let layout = self.adapter.layout()?;
        let d = layout.displays.iter().find(|d| d.id == req.display).ok_or_else(|| AdlError::not_found(format!("no display {}", req.display)))?.clone();
        let timeout = req.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS);
        let settle = req.settle_ms.unwrap_or(DEFAULT_SETTLE_MS).min(MAX_SETTLE_MS);
        let min_pixels = u64::from(req.min_pixels.unwrap_or(DEFAULT_MIN_PIXELS).max(1));
        let t0 = Instant::now();

        self.live_sweep();
        // Take the view out while waiting, so nothing is locked during sleeps.
        let old = {
            let mut l = self.live();
            match l.views.remove(&p.agent) {
                Some(v) if v.display == req.display && !req.reset => Some(v),
                other => {
                    drop(l);
                    if other.is_some_and(|v| v.stream) {
                        self.frame_stream_release();
                    }
                    None
                }
            }
        };
        let keep = |v: View| {
            self.live().views.insert(p.agent.clone(), v);
        };
        let result = |frame: &Frame, changed, keyframe, settled, n, region: Option<Region>, since, stream, frames| -> Result<WatchResult> {
            let mut out = WatchResult {
                changed, keyframe, settled, waited_ms: t0.elapsed().as_millis() as u64, since_last_look_ms: since, changed_pixels: n, region,
                display_pixel_width: frame.width, display_pixel_height: frame.height, source: if stream { "stream" } else { "screenshot" }, frames, meta: None, png_base64: None,
            };
            if let Some(r) = region {
                let (sx, sy) = (d.logical.width / f64::from(frame.width), d.logical.height / f64::from(frame.height));
                let now = now_ms();
                let meta = CaptureMeta {
                    capture: random_id("cap", 8), display: d.id.clone(), pixel_width: r.width, pixel_height: r.height,
                    logical: Rect { x: d.logical.x + f64::from(r.x) * sx, y: d.logical.y + f64::from(r.y) * sy, width: f64::from(r.width) * sx, height: f64::from(r.height) * sy },
                    layout_generation: layout.generation, taken_at_ms: now, expires_at_ms: now + self.cfg.capture_ttl_ms,
                };
                self.keep_capture_space(&meta);
                out.png_base64 = Some(base64::engine::general_purpose::STANDARD.encode(encode_png(frame, r)?));
                out.meta = Some(meta);
            }
            Ok(out)
        };
        let whole = |f: &Frame| Region { x: 0, y: 0, width: f.width, height: f.height };

        let Some(mut view) = old else {
            // First look: the whole display, which becomes the baseline.
            let (frame, seq, stream) = self.live_open(&req.display)?;
            if let Err(e) = self.still_valid(gen0) {
                if stream {
                    self.frame_stream_release();
                }
                return Err(e);
            }
            let out = if req.mark { result(&frame, false, false, true, 0, None, None, stream, 1) } else { result(&frame, true, true, true, 0, Some(whole(&frame)), None, stream, 1) };
            keep(View { display: req.display.clone(), frame, seq, stream, last_look: Instant::now(), last_look_ms: now_ms() });
            self.audit.log("watch", Some(&p.agent), None, "allowed", "completed", json!({"display": req.display, "keyframe": !req.mark}));
            return out;
        };

        let since = Some(now_ms().saturating_sub(view.last_look_ms));
        let tick = Duration::from_millis(if view.stream { STREAM_TICK_MS } else { SHOT_TICK_MS });
        if req.mark {
            if let Ok(Some((f, seq))) = self.live_sample(&req.display, view.stream, view.seq) {
                view.frame = f;
                view.seq = seq.or(view.seq);
            }
            view.last_look = Instant::now();
            view.last_look_ms = now_ms();
            let out = result(&view.frame, false, false, true, 0, None, since, view.stream, 1);
            keep(view);
            return out;
        }

        // The newest frame seen, when it differs from the baseline; and when it last changed.
        let mut latest: Option<Frame> = None;
        let mut seq = view.seq;
        let mut last_change = Instant::now();
        let mut frames = 0u32;
        let mut settled = false;
        let mut failure = None;
        loop {
            if let Err(e) = self.still_valid(gen0) {
                failure = Some(e);
                break;
            }
            match self.live_sample(&req.display, view.stream, seq) {
                Ok(Some((f, s))) => {
                    frames += 1;
                    seq = s.or(seq);
                    let prev = latest.as_ref().unwrap_or(&view.frame);
                    if (f.width, f.height) != (prev.width, prev.height) || diff(prev, &f).0 > 0 {
                        last_change = Instant::now();
                    }
                    latest = Some(f);
                }
                Ok(None) => {}
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
            let enough = latest.as_ref().is_some_and(|f| (f.width, f.height) != (view.frame.width, view.frame.height) || diff(&view.frame, f).0 >= min_pixels);
            if enough && last_change.elapsed() >= Duration::from_millis(settle) {
                settled = true;
                break;
            }
            if t0.elapsed() >= Duration::from_millis(timeout) {
                break;
            }
            std::thread::sleep(tick);
        }
        if let Some(e) = failure {
            keep(view);
            return Err(e);
        }
        let stream = view.stream;
        let out = match latest {
            Some(f) if (f.width, f.height) != (view.frame.width, view.frame.height) => {
                let out = result(&f, true, true, settled, 0, Some(whole(&f)), since, stream, frames);
                view.frame = f;
                out
            }
            Some(f) => match diff(&view.frame, &f) {
                (n, Some(r)) if n >= min_pixels => {
                    let r = pad(r, f.width, f.height);
                    // A change over most of the display reads better whole.
                    let key = u64::from(r.width) * u64::from(r.height) * 2 >= u64::from(f.width) * u64::from(f.height);
                    let out = result(&f, true, key, settled, n, Some(if key { whole(&f) } else { r }), since, stream, frames);
                    view.frame = f;
                    out
                }
                // Too small to report: keep the old baseline so small changes add up.
                (n, _) => result(&view.frame, false, false, false, n, None, since, stream, frames),
            },
            None => result(&view.frame, false, false, false, 0, None, since, stream, frames),
        };
        view.seq = seq;
        view.last_look = Instant::now();
        view.last_look_ms = now_ms();
        keep(view);
        if let Ok(o) = &out {
            self.audit.log("watch", Some(&p.agent), None, "allowed", "completed", json!({"display": req.display, "changed": o.changed, "waited_ms": o.waited_ms}));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32, v: u8) -> Frame {
        Frame { width: w, height: h, rgba: vec![v; (w * h * 4) as usize] }
    }

    #[test]
    fn diff_finds_the_box_and_ignores_alpha() {
        let a = frame(40, 30, 10);
        let mut b = a.clone();
        assert_eq!(diff(&a, &b), (0, None));
        b.rgba[(5 * 40 + 7) * 4 + 3] = 99; // alpha only
        assert_eq!(diff(&a, &b), (0, None));
        b.rgba[(5 * 40 + 7) * 4] = 99;
        b.rgba[(9 * 40 + 20) * 4 + 1] = 99;
        assert_eq!(diff(&a, &b), (2, Some(Region { x: 7, y: 5, width: 14, height: 5 })));
    }

    #[test]
    fn pad_stays_inside_and_png_round_trips() {
        let r = pad(Region { x: 2, y: 3, width: 10, height: 10 }, 30, 20);
        assert_eq!(r, Region { x: 0, y: 0, width: 30, height: 20 });
        let f = frame(30, 20, 77);
        let back = decode_png(&encode_png(&f, Region { x: 4, y: 4, width: 8, height: 6 }).unwrap()).unwrap();
        assert_eq!((back.width, back.height), (8, 6));
        assert!(back.rgba.as_chunks::<4>().0.iter().all(|p| *p == [77, 77, 77, 255]));
    }
}
