//! X11 adapter: XFCE and any other EWMH desktop running on an X server.
//!
//! X11 has no portal for input, and needs none: everything here is the core protocol plus five
//! extensions, spoken over one pure Rust connection (`x11rb`'s `RustConnection`, so nothing links
//! libxcb or libX11 and static musl builds stay static).
//! - Input: XTEST. Absolute motion in root coordinates (which are the desktop logical
//!   coordinates: scale is always 1 on X11), buttons 1-3, wheel buttons 4-7, back/forward 8/9,
//!   and key presses by keycode.
//! - Text: a character on the first two levels of the active layout is typed with its own key.
//!   Anything else ("é", "€", "日") is bound to a keycode the keymap leaves empty with
//!   ChangeKeyboardMapping and typed from there, so it lands exactly on any layout. Those
//!   bindings stay for the session and are removed when agent access ends: rebinding a keycode
//!   while applications still have its key events queued is how such typing goes wrong.
//! - Layout: RandR CRTCs, one display per CRTC. `LayoutChanged` on RandR notify.
//! - Windows: EWMH. `_NET_CLIENT_LIST_STACKING` for the list and the stacking order,
//!   `_NET_ACTIVE_WINDOW` for focus, `_NET_WM_NAME` and `WM_CLASS`, and the frame box from the
//!   client's root position plus `_NET_FRAME_EXTENTS`.
//! - Capture: GetImage of the display's rectangle of the root window. The pointer is a sprite the
//!   server draws on top, so it is never in the picture.
//! - Frame stream: a DAMAGE object on the root window. The sequence number of a display moves
//!   when damage touched it; pixels are read with GetImage for the crop that is asked for.
//!
//! Safety:
//! - Physical input: XInput2 raw events on the root window. Only the id of the device an event
//!   came from is read, never the key or button, so this is not a keylogger. Events from the
//!   XTEST devices are our own injection (or another automation tool's) and do not count.
//!   A pointer that is no longer where this adapter left it counts too, which also catches a
//!   pointer warp, which raises no raw event at all.
//! - Emergency stop: a passive grab of the shortcut (`W3BS_DESKTOP_EMERGENCY_SHORTCUT`, default
//!   `LOGO+ALT+Escape`) on the root window while agent access is enabled.
//! - Interlocks: input is refused while a screen locker's window is mapped or an authentication
//!   dialog (polkit agent, pinentry, GCR prompter, ssh-askpass) is open. Lock and suspend events
//!   come from logind and the desktop's ScreenSaver service.

use crate::keymap;
use adl_broker::{Adapter, InputEvent, PixelRect, SessionEvent, StreamPixels};
use adl_schema::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::damage::ConnectionExt as _;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xinput::ConnectionExt as _;
use x11rb::protocol::xkb::ConnectionExt as _;
use x11rb::protocol::xproto::{self, ConnectionExt as _, Window};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::{Event, damage, randr, xfixes, xinput, xkb, xtest};
use x11rb::rust_connection::RustConnection;

const BACKEND: &str = "linux-x11";

// ---------------------------------------------------------------- keysyms and the core keymap

const SHIFT_L: u32 = 0xffe1;
const META_L: u32 = 0xffe7;
const ALT_L: u32 = 0xffe9;
const ALT_R: u32 = 0xffea;
const SUPER_L: u32 = 0xffeb;
const SUPER_R: u32 = 0xffec;
const NUM_LOCK: u32 = 0xff7f;

/// (lower, upper) keysyms of a cased Latin-1 or Unicode keysym.
pub fn case_pair(sym: u32) -> Option<(u32, u32)> {
    let c = match sym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(sym)?,
        s if s & 0xff00_0000 == 0x0100_0000 => char::from_u32(s & 0x00ff_ffff)?,
        _ => return None,
    };
    fn one(mut it: impl Iterator<Item = char>) -> Option<char> {
        let a = it.next()?;
        it.next().is_none().then_some(a)
    }
    let (l, u) = (one(c.to_lowercase())?, one(c.to_uppercase())?);
    (l != u).then(|| (keymap::char_keysym(l), keymap::char_keysym(u)))
}

/// The keyboard mapping as the core protocol shows it: `per` keysyms for each keycode from `min`.
/// Columns 0 and 1 are the first layout's plain and shifted levels.
#[derive(Clone, Debug, PartialEq)]
pub struct CoreKeymap {
    pub min: u8,
    pub per: usize,
    pub syms: Vec<u32>,
}

/// A key of the layout that produces a wanted keysym.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyHit {
    pub code: u8,
    pub shift: bool,
    /// A lower/upper pair, which Caps Lock swaps.
    pub alphabetic: bool,
}

impl CoreKeymap {
    pub fn codes(&self) -> impl Iterator<Item = u8> + '_ {
        let n = self.syms.len().checked_div(self.per).unwrap_or(0);
        (0..n).filter_map(|i| u8::try_from(usize::from(self.min) + i).ok())
    }

    pub fn row(&self, code: u8) -> &[u32] {
        let i = usize::from(code.wrapping_sub(self.min)) * self.per;
        if code < self.min || i + self.per > self.syms.len() { &[] } else { &self.syms[i..i + self.per] }
    }

    /// The key that types `sym` on the first layout, plain before shifted, lowest keycode first.
    pub fn find(&self, sym: u32) -> Option<KeyHit> {
        if sym == 0 {
            return None;
        }
        let mut shifted = None;
        for code in self.codes() {
            let r = self.row(code);
            let (a, b) = (r.first().copied().unwrap_or(0), r.get(1).copied().unwrap_or(0));
            let alphabetic = b != 0 && a != b && case_pair(a) == Some((a, b));
            if a == sym {
                return Some(KeyHit { code, shift: false, alphabetic });
            }
            if b == sym && shifted.is_none() {
                shifted = Some(KeyHit { code, shift: true, alphabetic });
            }
        }
        shifted
    }

    /// The first keycode carrying `sym` on any level (modifier keys).
    pub fn code_of(&self, sym: u32) -> Option<u8> {
        self.codes().find(|c| self.row(*c).first() == Some(&sym)).or_else(|| self.codes().find(|c| self.row(*c).contains(&sym)))
    }

    /// Keycodes with no keysym at all, highest first, leaving out `reserved` (modifier keys).
    pub fn free(&self, reserved: &BTreeSet<u8>) -> Vec<u8> {
        let mut v: Vec<u8> = self.codes().filter(|c| !reserved.contains(c) && self.row(*c).iter().all(|s| *s == 0)).collect();
        v.reverse();
        v
    }
}

/// How one keysym gets typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stroke {
    /// A key of the layout, with or without Shift.
    Layout { code: u8, shift: bool },
    /// A spare keycode bound to the keysym on every level.
    Spare { sym: u32 },
}

/// Decide how to type `sym` exactly, given the active layout group and Caps Lock.
///
/// Only the first group is read from the core keymap; with another group active every character
/// goes through a spare key, whose single group applies whatever the group is. With Caps Lock on,
/// a letter is typed only from a lower/upper key of the layout, with Shift inverted; other keys'
/// reaction to the lock depends on key types the core keymap does not show, so characters without
/// case go through a spare key and other letters are refused.
pub fn plan(km: &CoreKeymap, group: u8, caps: bool, sym: u32) -> std::result::Result<Stroke, String> {
    let hit = if group == 0 { km.find(sym) } else { None };
    if caps {
        if case_pair(sym).is_some() {
            return match hit {
                Some(h) if h.alphabetic => Ok(Stroke::Layout { code: h.code, shift: !h.shift }),
                _ => Err("Caps Lock is on and the text has a letter that is not on the active keyboard layout; turn Caps Lock off".into()),
            };
        }
        return Ok(Stroke::Spare { sym });
    }
    Ok(hit.map_or(Stroke::Spare { sym }, |h| Stroke::Layout { code: h.code, shift: h.shift }))
}

/// The keysym of one character of text, or why it cannot be typed.
pub fn text_keysym(c: char) -> std::result::Result<u32, String> {
    if c.is_control() && c != '\n' && c != '\t' {
        return Err(format!("control character U+{:04X} cannot be typed as text", c as u32));
    }
    Ok(keymap::char_keysym(c))
}

/// At most this many keycodes are borrowed for characters the layout does not have.
const MAX_SPARES: usize = 32;
/// How long applications get to read queued key events before a borrowed keycode is given
/// another keysym.
const REBIND_SETTLE: Duration = Duration::from_millis(150);

/// The keycodes borrowed from the keymap's empty ones, oldest use first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spares {
    free: Vec<u8>,
    bound: Vec<(u8, u32)>,
}

impl Spares {
    /// Take the live keymap's word for what is free and which of our bindings still stand (a
    /// layout change by the person wipes them).
    pub fn sync(&mut self, km: &CoreKeymap, reserved: &BTreeSet<u8>) {
        self.bound.retain(|(code, sym)| {
            let r = km.row(*code);
            r.first() == Some(sym) && r.iter().skip(1).all(|s| *s == *sym || *s == 0)
        });
        let mut free = km.free(reserved);
        free.truncate(MAX_SPARES.saturating_sub(self.bound.len()));
        self.free = free;
    }

    pub fn capacity(&self) -> usize {
        self.free.len() + self.bound.len()
    }

    pub fn lookup(&self, sym: u32) -> Option<u8> {
        self.bound.iter().find(|(_, s)| *s == sym).map(|(c, _)| *c)
    }

    /// Give every keysym of `want` (at most `capacity()` distinct ones) a keycode. Returns the
    /// (keycode, keysym) pairs to send to the server and whether a keycode that was typing
    /// something else is among them.
    pub fn assign(&mut self, want: &[u32]) -> (Vec<(u8, u32)>, bool) {
        let (mut binds, mut evicted) = (vec![], false);
        for sym in want {
            if let Some(i) = self.bound.iter().position(|(_, s)| s == sym) {
                let b = self.bound.remove(i);
                self.bound.push(b);
                continue;
            }
            let code = if let Some(code) = self.free.pop() {
                code
            } else if let Some(i) = self.bound.iter().position(|(_, s)| !want.contains(s)) {
                evicted = true;
                self.bound.remove(i).0
            } else {
                continue;
            };
            self.bound.push((code, *sym));
            binds.push((code, *sym));
        }
        (binds, evicted)
    }

    fn take(&mut self) -> Vec<u8> {
        self.free.clear();
        std::mem::take(&mut self.bound).into_iter().map(|(c, _)| c).collect()
    }
}

/// Split planned strokes into runs that need at most `cap` distinct spare keysyms each.
pub fn parts(strokes: &[Stroke], cap: usize) -> Vec<(usize, usize, Vec<u32>)> {
    let (mut out, mut i) = (vec![], 0);
    while i < strokes.len() {
        let (mut extras, mut j): (Vec<u32>, usize) = (vec![], i);
        while j < strokes.len() {
            if let Stroke::Spare { sym } = strokes[j]
                && !extras.contains(&sym)
            {
                if extras.len() >= cap {
                    break;
                }
                extras.push(sym);
            }
            j += 1;
        }
        if j == i {
            break; // no room for even one spare keysym
        }
        out.push((i, j, extras));
        i = j;
    }
    out
}

// ---------------------------------------------------------------- modifiers and the hot key

/// Which modifier bits Alt, Super and Num Lock are on this server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModMasks {
    pub alt: u16,
    pub super_: u16,
    pub num_lock: u16,
}

/// Read them from the modifier map (8 rows of `per_mod` keycodes: Shift, Lock, Control, Mod1-5).
pub fn mod_masks(km: &CoreKeymap, modmap: &[u8], per_mod: usize) -> ModMasks {
    let mut m = ModMasks { alt: 0, super_: 0, num_lock: 0 };
    for (i, row) in modmap.chunks(per_mod.max(1)).take(8).enumerate() {
        for code in row.iter().filter(|c| **c != 0) {
            let syms = km.row(*code);
            let has = |want: &[u32]| syms.iter().any(|s| want.contains(s));
            if has(&[ALT_L, ALT_R, META_L]) {
                m.alt |= 1 << i;
            }
            if has(&[SUPER_L, SUPER_R]) {
                m.super_ |= 1 << i;
            }
            if has(&[NUM_LOCK]) {
                m.num_lock |= 1 << i;
            }
        }
    }
    // The usual assignment, when the map does not say.
    ModMasks { alt: if m.alt == 0 { 8 } else { m.alt }, super_: if m.super_ == 0 { 64 } else { m.super_ }, num_lock: if m.num_lock == 0 { 16 } else { m.num_lock } }
}

/// The emergency-stop shortcut, in XDG shortcut syntax (`LOGO+ALT+Escape`).
#[derive(Clone, Debug, PartialEq)]
pub struct Hotkey {
    pub mods: Vec<Modifier>,
    pub keysym: u32,
    pub description: String,
}

pub const DEFAULT_HOTKEY: &str = "LOGO+ALT+Escape";

pub fn parse_hotkey(spec: &str) -> Option<Hotkey> {
    let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
    let (last, mods) = parts.split_last()?;
    let mut out = vec![];
    for m in mods {
        let m = match m.to_ascii_uppercase().as_str() {
            "LOGO" | "SUPER" | "META" | "WIN" => Modifier::Super,
            "ALT" => Modifier::Alt,
            "CTRL" | "CONTROL" => Modifier::Ctrl,
            "SHIFT" => Modifier::Shift,
            _ => return None,
        };
        if !out.contains(&m) {
            out.push(m);
        }
    }
    let key: Key = last.parse().ok()?;
    if out.is_empty() || matches!(key, Key::Modifier(_)) {
        return None; // a bare key would take that key away from every application
    }
    let name = |m: &Modifier| match m {
        Modifier::Super => "Super",
        Modifier::Alt => "Alt",
        Modifier::Shift => "Shift",
        _ => "Ctrl",
    };
    let description = out.iter().map(name).chain(std::iter::once(key.to_string().as_str())).collect::<Vec<_>>().join("+");
    Some(Hotkey { mods: out, keysym: keymap::keysym(&key)?, description })
}

impl Hotkey {
    fn mask(&self, m: ModMasks) -> u16 {
        self.mods.iter().fold(0, |acc, k| {
            acc | match k {
                Modifier::Shift => 1,
                Modifier::Alt => m.alt,
                Modifier::Super => m.super_,
                _ => 4,
            }
        })
    }
}

// ---------------------------------------------------------------- displays

/// One active RandR CRTC, in root coordinates (its box is already rotated).
#[derive(Clone, Debug, PartialEq)]
pub struct Crtc {
    pub name: String,
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    /// RandR rotation bits: 1, 2, 4, 8 for 0, 90, 180, 270 degrees.
    pub rotation: u16,
    pub primary: bool,
}

/// Displays for the CRTCs; a server without RandR is one display covering the root window.
pub fn displays(crtcs: &[Crtc], root: (u16, u16)) -> Vec<DisplayInfo> {
    let mut v: Vec<DisplayInfo> = crtcs
        .iter()
        .filter(|c| c.width > 0 && c.height > 0)
        .map(|c| DisplayInfo {
            id: c.name.clone(),
            name: c.name.clone(),
            logical: Rect { x: f64::from(c.x), y: f64::from(c.y), width: f64::from(c.width), height: f64::from(c.height) },
            scale: 1.0,
            rotation: match c.rotation & 0xf {
                2 => Rotation::Rotate90,
                4 => Rotation::Rotate180,
                8 => Rotation::Rotate270,
                _ => Rotation::Normal,
            },
            primary: c.primary,
        })
        .collect();
    if v.is_empty() {
        v.push(DisplayInfo { id: "screen".into(), name: "screen".into(), logical: Rect { x: 0.0, y: 0.0, width: f64::from(root.0), height: f64::from(root.1) }, scale: 1.0, rotation: Rotation::Normal, primary: true });
    }
    if !v.iter().any(|d| d.primary) {
        v[0].primary = true;
    }
    v
}

fn intersects(a: &Rect, b: &Rect) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

// ---------------------------------------------------------------- windows

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Normal,
    Dialog,
    Utility,
    Dock,
    Desktop,
    Other,
}

/// One managed client window, as EWMH describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct XWindow {
    pub id: u32,
    /// `WM_CLASS` class, lower case (the instance name when the class is empty).
    pub class: String,
    pub title: String,
    /// The frame's box in root coordinates.
    pub bounds: Rect,
    /// `_NET_WM_DESKTOP`; `u32::MAX` is every desktop.
    pub desktop: Option<u32>,
    /// `_NET_WM_STATE_HIDDEN`: minimized.
    pub hidden: bool,
    /// Mapped with every ancestor mapped.
    pub viewable: bool,
    pub kind: Kind,
}

/// The frame's box: the client's box in root coordinates grown by the window manager's
/// decorations (`_NET_FRAME_EXTENTS`), or shrunk by a client-side decorated window's invisible
/// shadow margin (`_GTK_FRAME_EXTENTS`). Extents are left, right, top, bottom.
pub fn frame_rect(origin: (i16, i16), size: (u16, u16), frame: Option<[u32; 4]>, gtk: Option<[u32; 4]>) -> Rect {
    let (x, y, w, h) = (f64::from(origin.0), f64::from(origin.1), f64::from(size.0), f64::from(size.1));
    let e = |v: [u32; 4]| [f64::from(v[0].min(4096)), f64::from(v[1].min(4096)), f64::from(v[2].min(4096)), f64::from(v[3].min(4096))];
    if let Some([l, r, t, b]) = gtk.filter(|g| g.iter().any(|v| *v != 0)).map(e) {
        return Rect { x: x + l, y: y + t, width: (w - l - r).max(0.0), height: (h - t - b).max(0.0) };
    }
    let [l, r, t, b] = frame.map(e).unwrap_or_default();
    Rect { x: x - l, y: y - t, width: w + l + r, height: h + t + b }
}

/// `WM_CLASS` is "instance\0class\0".
pub fn parse_wm_class(v: &[u8]) -> String {
    let mut it = v.split(|b| *b == 0).map(|s| String::from_utf8_lossy(s).to_string());
    let (instance, class) = (it.next().unwrap_or_default(), it.next().unwrap_or_default());
    if class.is_empty() { instance } else { class }.to_lowercase()
}

/// The window list in stacking order (bottom-most first) with what is focused.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub windows: Vec<XWindow>,
    pub active: Option<u32>,
    pub current_desktop: Option<u32>,
}

/// Window classes of authentication dialogs: synthetic input must never reach them.
const AUTH_CLASSES: &[&str] = &["polkit", "pinentry", "gcr-prompter", "ssh-askpass", "askpass", "keyring"];
/// Window classes of screen lockers (their windows are override-redirect, not managed).
const LOCKER_CLASSES: &[&str] = &["xfce4-screensaver", "xscreensaver", "light-locker", "i3lock", "xsecurelock", "slock", "xlock", "xlockmore", "gnome-screensaver", "mate-screensaver", "cinnamon-screensaver", "betterlockscreen", "xtrlock"];

pub fn window_id(id: u32) -> String {
    format!("0x{id:x}")
}

impl Snapshot {
    /// Drawn on screen right now (it may still be covered by something above it).
    pub fn on_screen(&self, w: &XWindow) -> bool {
        let here = match (w.desktop, self.current_desktop) {
            (Some(d), Some(cur)) => d == u32::MAX || d == cur,
            _ => true,
        };
        w.viewable && !w.hidden && here && w.bounds.width > 0.0 && w.bounds.height > 0.0
    }

    fn info(&self, w: &XWindow, displays: &[DisplayInfo]) -> WindowInfo {
        let on = self.on_screen(w);
        let (cx, cy) = (w.bounds.x + w.bounds.width / 2.0, w.bounds.y + w.bounds.height / 2.0);
        WindowInfo {
            id: window_id(w.id),
            app_id: w.class.clone(),
            title: w.title.clone(),
            // Minimized windows and windows on another workspace have no on-screen box.
            bounds: on.then_some(w.bounds),
            display: on.then(|| displays.iter().find(|d| d.logical.contains(cx, cy)).map(|d| d.id.clone())).flatten(),
            focused: self.active == Some(w.id),
        }
    }

    /// Windows a person works in (not panels or the desktop), topmost first.
    pub fn windows(&self, displays: &[DisplayInfo]) -> Vec<WindowInfo> {
        self.windows.iter().rev().filter(|w| matches!(w.kind, Kind::Normal | Kind::Dialog | Kind::Utility)).map(|w| self.info(w, displays)).collect()
    }

    pub fn focused(&self, displays: &[DisplayInfo]) -> Option<WindowInfo> {
        let id = self.active?;
        self.windows.iter().find(|w| w.id == id).map(|w| self.info(w, displays))
    }

    /// The topmost surface drawn at a point, of any kind (a panel covers what is under it).
    pub fn window_at(&self, x: f64, y: f64, displays: &[DisplayInfo]) -> Option<WindowInfo> {
        self.windows.iter().rev().find(|w| self.on_screen(w) && w.bounds.contains(x, y)).map(|w| self.info(w, displays))
    }

    pub fn auth_dialog(&self) -> Option<&XWindow> {
        self.windows.iter().find(|w| w.viewable && AUTH_CLASSES.iter().any(|a| w.class.contains(a)))
    }
}

// ---------------------------------------------------------------- pixels

/// How the server lays out a ZPixmap of the root window's depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelFormat {
    pub bits_per_pixel: u8,
    pub scanline_pad: u8,
    pub lsb_first: bool,
    pub red: u32,
    pub green: u32,
    pub blue: u32,
}

impl PixelFormat {
    fn stride(&self, width: u32) -> usize {
        let pad = usize::from(self.scanline_pad.max(8));
        (width as usize * usize::from(self.bits_per_pixel)).div_ceil(pad) * pad / 8
    }
}

fn channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let (shift, max) = (mask.trailing_zeros(), mask >> mask.trailing_zeros());
    let v = (pixel & mask) >> shift;
    if max == 255 { v as u8 } else { (u64::from(v) * 255 / u64::from(max)) as u8 }
}

/// ZPixmap rows to tightly packed RGB (`alpha` false) or RGBA with opaque alpha.
pub fn to_rgb(data: &[u8], width: u32, height: u32, f: &PixelFormat, alpha: bool) -> Option<Vec<u8>> {
    let bytes = usize::from(f.bits_per_pixel) / 8;
    if !matches!(bytes, 2..=4) {
        return None;
    }
    let (stride, w, h) = (f.stride(width), width as usize, height as usize);
    if data.len() < stride * h {
        return None;
    }
    let out_px = if alpha { 4 } else { 3 };
    let mut out = Vec::with_capacity(w * h * out_px);
    let bgrx = bytes == 4 && f.lsb_first && (f.red, f.green, f.blue) == (0xff0000, 0xff00, 0xff);
    for row in data.chunks(stride).take(h) {
        for px in row[..w * bytes].chunks_exact(bytes) {
            if bgrx {
                out.extend_from_slice(&[px[2], px[1], px[0]]);
            } else {
                let p = if f.lsb_first { px.iter().rev().fold(0u32, |a, b| a << 8 | u32::from(*b)) } else { px.iter().fold(0u32, |a, b| a << 8 | u32::from(*b)) };
                out.extend_from_slice(&[channel(p, f.red), channel(p, f.green), channel(p, f.blue)]);
            }
            if alpha {
                out.push(255);
            }
        }
    }
    Some(out)
}

fn encode_png(rgb: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut out = vec![];
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut wr = enc.write_header().map_err(|e| AdlError::internal(e.to_string()))?;
        wr.write_image_data(rgb).map_err(|e| AdlError::internal(e.to_string()))?;
    }
    Ok(out)
}

/// A crop clamped to a frame of `width` x `height`, or None when nothing is left.
pub fn clamp_crop(c: PixelRect, width: u32, height: u32) -> Option<PixelRect> {
    let (x, y) = (c.x.min(width), c.y.min(height));
    let (w, h) = (c.width.min(width - x), c.height.min(height - y));
    (w > 0 && h > 0).then_some(PixelRect { x, y, width: w, height: h })
}

// ---------------------------------------------------------------- adapter

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_SUPPORTED,
        _NET_SUPPORTING_WM_CHECK,
        _NET_CLIENT_LIST,
        _NET_CLIENT_LIST_STACKING,
        _NET_ACTIVE_WINDOW,
        _NET_CURRENT_DESKTOP,
        _NET_WM_NAME,
        _NET_WM_DESKTOP,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_WINDOW_TYPE_UTILITY,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_FRAME_EXTENTS,
        _GTK_FRAME_EXTENTS,
        _NET_CLOSE_WINDOW,
        _NET_MOVERESIZE_WINDOW,
        WM_CHANGE_STATE,
        UTF8_STRING,
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Ext {
    xtest: bool,
    randr: bool,
    /// XInput 2.1 or later: raw events carry the device they came from.
    xi: bool,
    xkb: bool,
    damage: bool,
    xfixes: bool,
}

#[derive(Default)]
struct Shared {
    enabled: bool,
    /// Where this adapter last put the pointer; anything else means a person moved it.
    expected: Option<(f64, f64)>,
    pending: Vec<SessionEvent>,
    /// A raw event from a device that is not an XTEST device arrived.
    physical: bool,
    generation: u64,
    displays: Option<Vec<DisplayInfo>>,
    xtest_devices: BTreeSet<u16>,
    hotkey_code: Option<u8>,
    hotkey_grabs: Vec<u16>,
    hotkey_note: String,
    damage: Option<u32>,
    /// The damage object reports again only after it is emptied; false: it has to be.
    armed: bool,
    seq_all: u64,
    seq: BTreeMap<String, u64>,
}

impl Shared {
    fn raw(&mut self, source: u16) {
        if self.enabled && !self.xtest_devices.contains(&source) {
            self.physical = true;
        }
    }

    /// Damage touched this rectangle of the root window.
    fn damaged(&mut self, r: &Rect) {
        match &self.displays {
            Some(ds) => {
                for d in ds.iter().filter(|d| intersects(&d.logical, r)) {
                    *self.seq.entry(d.id.clone()).or_insert(0) += 1;
                }
            }
            None => self.seq_all += 1,
        }
    }

    fn seq_of(&self, display: &str) -> u64 {
        1 + self.seq_all + self.seq.get(display).copied().unwrap_or(0)
    }
}

#[derive(Default)]
struct Keys {
    spares: Spares,
    /// Keys the agent holds: keysym to the keycode that went down.
    down: BTreeMap<u32, u8>,
    buttons: BTreeSet<u8>,
    shift_held: bool,
}

pub struct X11Adapter {
    conn: Arc<RustConnection>,
    root: Window,
    format: Option<PixelFormat>,
    atoms: Atoms,
    ext: Ext,
    hotkey: Option<Hotkey>,
    s: Arc<Mutex<Shared>>,
    keys: Mutex<Keys>,
    #[cfg(feature = "dbus")]
    logind: Option<crate::logind::LogindWatcher>,
    #[cfg(feature = "dbus")]
    screensaver: Option<crate::screensaver::ScreenSaverWatcher>,
}

fn xerr(what: &str, e: impl std::fmt::Display) -> AdlError {
    AdlError::internal(format!("X11 {what}: {e}"))
}

/// A request that failed after input may have been sent.
fn unknown(e: impl std::fmt::Display) -> AdlError {
    AdlError::new(ErrorCode::OutcomeUnknown, format!("X11 input: {e}"))
}

fn rect_of(r: &xproto::Rectangle) -> Rect {
    Rect { x: f64::from(r.x), y: f64::from(r.y), width: f64::from(r.width), height: f64::from(r.height) }
}

impl X11Adapter {
    /// An X11 session: `XDG_SESSION_TYPE=x11`, or a `DISPLAY` with no Wayland compositor (a
    /// `DISPLAY` next to `WAYLAND_DISPLAY` is Xwayland, which only shows X clients).
    pub fn detect() -> bool {
        let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        set("DISPLAY") && (std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "x11") || !set("WAYLAND_DISPLAY"))
    }

    pub fn from_env() -> Result<Self> {
        let blocked = |e: String| AdlError::new(ErrorCode::Blocked, format!("cannot use the X server at DISPLAY={}: {e}", std::env::var("DISPLAY").unwrap_or_default()));
        let (conn, screen) = RustConnection::connect(None).map_err(|e| blocked(e.to_string()))?;
        let setup = conn.setup();
        let scr = setup.roots.get(screen).ok_or_else(|| blocked("no such screen".into()))?;
        let root = scr.root;
        let visual = scr.allowed_depths.iter().flat_map(|d| d.visuals.iter()).find(|v| v.visual_id == scr.root_visual);
        let pixmap = setup.pixmap_formats.iter().find(|f| f.depth == scr.root_depth);
        let format = visual.zip(pixmap).map(|(v, p)| PixelFormat {
            bits_per_pixel: p.bits_per_pixel,
            scanline_pad: p.scanline_pad,
            lsb_first: setup.image_byte_order == xproto::ImageOrder::LSB_FIRST,
            red: v.red_mask,
            green: v.green_mask,
            blue: v.blue_mask,
        });
        let atoms = Atoms::new(&conn).map_err(|e| blocked(e.to_string()))?.reply().map_err(|e| blocked(e.to_string()))?;
        let has = |name: &'static str| conn.extension_information(name).ok().flatten().is_some();
        let mut ext = Ext { xtest: has(xtest::X11_EXTENSION_NAME), ..Default::default() };
        if has(randr::X11_EXTENSION_NAME) {
            ext.randr = conn.randr_query_version(1, 5).ok().and_then(|c| c.reply().ok()).is_some_and(|v| (v.major_version, v.minor_version) >= (1, 3));
        }
        if has(xinput::X11_EXTENSION_NAME) {
            ext.xi = conn.xinput_xi_query_version(2, 2).ok().and_then(|c| c.reply().ok()).is_some_and(|v| (v.major_version, v.minor_version) >= (2, 1));
        }
        if has(xkb::X11_EXTENSION_NAME) {
            ext.xkb = conn.xkb_use_extension(1, 0).ok().and_then(|c| c.reply().ok()).is_some_and(|r| r.supported);
        }
        if has(xfixes::X11_EXTENSION_NAME) {
            ext.xfixes = conn.xfixes_query_version(5, 0).ok().and_then(|c| c.reply().ok()).is_some_and(|v| v.major_version >= 2);
        }
        if has(damage::X11_EXTENSION_NAME) {
            ext.damage = conn.damage_query_version(1, 1).ok().and_then(|c| c.reply().ok()).is_some();
        }
        if ext.randr {
            let mask = randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE | randr::NotifyMask::OUTPUT_CHANGE;
            let _ = conn.randr_select_input(root, mask);
        }
        let _ = conn.flush();
        let spec = std::env::var("W3BS_DESKTOP_EMERGENCY_SHORTCUT").ok().filter(|s| !s.trim().is_empty());
        let hotkey = parse_hotkey(spec.as_deref().unwrap_or(DEFAULT_HOTKEY));
        let mut shared = Shared { generation: 1, ..Default::default() };
        if hotkey.is_none() {
            shared.hotkey_note = format!("W3BS_DESKTOP_EMERGENCY_SHORTCUT={} is not a shortcut (write it like {DEFAULT_HOTKEY})", spec.unwrap_or_default());
            eprintln!("w3bs-desktop: {}", shared.hotkey_note);
        }
        let conn = Arc::new(conn);
        let s = Arc::new(Mutex::new(shared));
        Self::watch(conn.clone(), s.clone());
        Ok(Self {
            conn,
            root,
            format,
            atoms,
            ext,
            hotkey,
            s,
            keys: Mutex::new(Keys::default()),
            #[cfg(feature = "dbus")]
            logind: crate::logind::LogindWatcher::start().map_err(|e| eprintln!("w3bs-desktop: logind unavailable ({e}); lock/suspend rely on the screen saver service and the native control")).ok(),
            #[cfg(feature = "dbus")]
            screensaver: crate::screensaver::ScreenSaverWatcher::start().map_err(|e| eprintln!("w3bs-desktop: screen saver signals unavailable ({e})")).ok(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.s.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn keys(&self) -> MutexGuard<'_, Keys> {
        self.keys.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Everything the server sends unasked arrives here: raw input, RandR and damage notifies,
    /// and the grabbed emergency key. Requests from other threads share the connection.
    fn watch(conn: Arc<RustConnection>, s: Arc<Mutex<Shared>>) {
        std::thread::spawn(move || {
            loop {
                let ev = match conn.wait_for_event() {
                    Ok(ev) => ev,
                    Err(e) => {
                        s.lock().unwrap_or_else(|e| e.into_inner()).pending.push(SessionEvent::AdapterFailed(format!("the X server connection ended: {e}")));
                        return;
                    }
                };
                let mut g = s.lock().unwrap_or_else(|e| e.into_inner());
                match ev {
                    Event::XinputRawKeyPress(e) | Event::XinputRawKeyRelease(e) => g.raw(e.sourceid),
                    Event::XinputRawButtonPress(e) | Event::XinputRawButtonRelease(e) | Event::XinputRawMotion(e) => g.raw(e.sourceid),
                    Event::XinputRawTouchBegin(e) | Event::XinputRawTouchUpdate(e) | Event::XinputRawTouchEnd(e) => g.raw(e.sourceid),
                    Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                        g.generation += 1;
                        g.displays = None;
                        g.seq_all += 1;
                        if g.pending.last() != Some(&SessionEvent::LayoutChanged) {
                            g.pending.push(SessionEvent::LayoutChanged);
                        }
                    }
                    // What was damaged is read when the damage object is emptied (`rearm`), which
                    // is also what makes the server report again.
                    Event::DamageNotify(_) => g.armed = false,
                    Event::KeyPress(e) if g.hotkey_code == Some(e.detail) => g.pending.push(SessionEvent::EmergencyStop),
                    _ => {}
                }
            }
        });
    }

    /// Send what is buffered and wait until the server has processed it.
    fn sync(&self) -> std::result::Result<(), String> {
        self.conn.get_input_focus().map_err(|e| e.to_string())?.reply().map(|_| ()).map_err(|e| e.to_string())
    }

    // ------------------------------------------------------------ layout

    fn query_displays(&self) -> Result<Vec<DisplayInfo>> {
        let c = &*self.conn;
        let geo = c.get_geometry(self.root).map_err(|e| xerr("root geometry", e))?.reply().map_err(|e| xerr("root geometry", e))?;
        let mut crtcs = vec![];
        if self.ext.randr {
            let res = c.randr_get_screen_resources_current(self.root).map_err(|e| xerr("RandR", e))?.reply().map_err(|e| xerr("RandR resources", e))?;
            let primary = c.randr_get_output_primary(self.root).ok().and_then(|k| k.reply().ok()).map_or(0, |r| r.output);
            let cookies: Vec<_> = res.crtcs.iter().filter_map(|id| c.randr_get_crtc_info(*id, res.config_timestamp).ok()).collect();
            for info in cookies.into_iter().filter_map(|k| k.reply().ok()) {
                if info.mode == 0 || info.outputs.is_empty() {
                    continue;
                }
                let name = c
                    .randr_get_output_info(info.outputs[0], res.config_timestamp)
                    .ok()
                    .and_then(|k| k.reply().ok())
                    .map(|o| String::from_utf8_lossy(&o.name).to_string())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| format!("crtc-{}", crtcs.len()));
                crtcs.push(Crtc { name, x: info.x, y: info.y, width: info.width, height: info.height, rotation: u16::from(info.rotation), primary: primary != 0 && info.outputs.contains(&primary) });
            }
        }
        Ok(displays(&crtcs, (geo.width, geo.height)))
    }

    fn displays(&self) -> Result<Vec<DisplayInfo>> {
        if let Some(d) = self.lock().displays.clone() {
            return Ok(d);
        }
        let generation = self.lock().generation;
        let d = self.query_displays()?;
        let mut g = self.lock();
        if g.generation == generation {
            g.displays = Some(d.clone());
        }
        Ok(d)
    }

    // ------------------------------------------------------------ windows

    fn cardinals(&self, w: Window, prop: xproto::Atom, max: u32) -> Option<Vec<u32>> {
        let r = self.conn.get_property(false, w, prop, xproto::AtomEnum::ANY, 0, max).ok()?.reply().ok()?;
        r.value32().map(Iterator::collect)
    }

    fn snapshot(&self) -> Result<Snapshot> {
        let (c, a) = (&*self.conn, &self.atoms);
        let any = xproto::AtomEnum::ANY;
        let prop = |w: Window, p: xproto::Atom, max: u32| c.get_property(false, w, p, any, 0, max).map_err(|e| xerr("property", e));
        let stacking = prop(self.root, a._NET_CLIENT_LIST_STACKING, 8192)?;
        let plain = prop(self.root, a._NET_CLIENT_LIST, 8192)?;
        let active = prop(self.root, a._NET_ACTIVE_WINDOW, 1)?;
        let desktop = prop(self.root, a._NET_CURRENT_DESKTOP, 1)?;
        let list = |k: x11rb::cookie::Cookie<'_, RustConnection, xproto::GetPropertyReply>| k.reply().ok().and_then(|r| r.value32().map(Iterator::collect::<Vec<u32>>));
        let (stacking, plain) = (list(stacking), list(plain));
        let ids = stacking.filter(|v| !v.is_empty()).or(plain).unwrap_or_default();
        let active = list(active).and_then(|v| v.first().copied()).filter(|w| *w != 0);
        let current_desktop = list(desktop).and_then(|v| v.first().copied());
        // Ask for everything about every window first, then read the answers: two round trips
        // whatever the number of windows. A window that closes meanwhile just fails its replies.
        let mut asked = vec![];
        for id in &ids {
            let q = (
                prop(*id, a._NET_WM_NAME, 1024)?,
                prop(*id, xproto::AtomEnum::WM_NAME.into(), 1024)?,
                prop(*id, xproto::AtomEnum::WM_CLASS.into(), 256)?,
                prop(*id, a._NET_WM_STATE, 64)?,
                prop(*id, a._NET_WM_DESKTOP, 1)?,
                prop(*id, a._NET_WM_WINDOW_TYPE, 16)?,
                prop(*id, a._NET_FRAME_EXTENTS, 4)?,
                prop(*id, a._GTK_FRAME_EXTENTS, 4)?,
                c.get_geometry(*id).map_err(|e| xerr("geometry", e))?,
                c.translate_coordinates(*id, self.root, 0, 0).map_err(|e| xerr("coordinates", e))?,
                c.get_window_attributes(*id).map_err(|e| xerr("attributes", e))?,
            );
            asked.push((*id, q));
        }
        let mut windows = vec![];
        for (id, (name, wm_name, class, state, desk, kind, frame, gtk, geo, at, attrs)) in asked {
            let four = |v: Option<Vec<u32>>| v.filter(|v| v.len() >= 4).map(|v| [v[0], v[1], v[2], v[3]]);
            let (name, wm_name, class) = (name.reply().ok(), wm_name.reply().ok(), class.reply().ok());
            let (state, desk, kind, frame, gtk) = (list(state), list(desk), list(kind), four(list(frame)), four(list(gtk)));
            let (Ok(geo), Ok(at), Ok(attrs)) = (geo.reply(), at.reply(), attrs.reply()) else { continue };
            let title = match (name.filter(|r| !r.value.is_empty()), wm_name) {
                (Some(r), _) => String::from_utf8_lossy(&r.value).to_string(),
                (None, Some(r)) if r.type_ == a.UTF8_STRING => String::from_utf8_lossy(&r.value).to_string(),
                (None, Some(r)) => r.value.iter().map(|b| char::from(*b)).collect(), // STRING is Latin-1
                _ => String::new(),
            };
            let kind = match kind.unwrap_or_default().first() {
                None => Kind::Normal,
                Some(t) if *t == a._NET_WM_WINDOW_TYPE_NORMAL => Kind::Normal,
                Some(t) if *t == a._NET_WM_WINDOW_TYPE_DIALOG => Kind::Dialog,
                Some(t) if *t == a._NET_WM_WINDOW_TYPE_UTILITY => Kind::Utility,
                Some(t) if *t == a._NET_WM_WINDOW_TYPE_DOCK => Kind::Dock,
                Some(t) if *t == a._NET_WM_WINDOW_TYPE_DESKTOP => Kind::Desktop,
                Some(_) => Kind::Other,
            };
            windows.push(XWindow {
                id,
                class: class.map(|r| parse_wm_class(&r.value)).unwrap_or_default(),
                title: title.trim_end_matches('\0').to_string(),
                bounds: frame_rect((at.dst_x, at.dst_y), (geo.width, geo.height), frame, gtk),
                desktop: desk.and_then(|v| v.first().copied()),
                hidden: state.unwrap_or_default().contains(&a._NET_WM_STATE_HIDDEN),
                viewable: attrs.map_state == xproto::MapState::VIEWABLE,
                kind,
            });
        }
        Ok(Snapshot { windows, active, current_desktop })
    }

    /// The window manager's name window, when an EWMH window manager runs.
    fn window_manager(&self) -> Option<Vec<u32>> {
        self.cardinals(self.root, self.atoms._NET_SUPPORTING_WM_CHECK, 1).filter(|v| v.first().is_some_and(|w| *w != 0))?;
        self.cardinals(self.root, self.atoms._NET_SUPPORTED, 1024)
    }

    /// A mapped override-redirect window of a screen locker, directly on the root window.
    fn locker(&self) -> Option<String> {
        let c = &*self.conn;
        let tree = c.query_tree(self.root).ok()?.reply().ok()?;
        let attrs: Vec<_> = tree.children.iter().filter_map(|w| c.get_window_attributes(*w).ok().map(|k| (*w, k))).collect();
        let up: Vec<Window> = attrs.into_iter().filter_map(|(w, k)| k.reply().ok().filter(|r| r.override_redirect && r.map_state == xproto::MapState::VIEWABLE).map(|_| w)).collect();
        let classes: Vec<_> = up.iter().filter_map(|w| c.get_property(false, *w, xproto::AtomEnum::WM_CLASS, xproto::AtomEnum::ANY, 0, 256).ok()).collect();
        classes.into_iter().filter_map(|k| k.reply().ok()).map(|r| parse_wm_class(&r.value)).find(|class| LOCKER_CLASSES.iter().any(|l| class == l))
    }

    fn client_message(&self, window: Window, kind: xproto::Atom, data: [u32; 5]) -> Result<()> {
        let ev = xproto::ClientMessageEvent::new(32, window, kind, data);
        let mask = xproto::EventMask::SUBSTRUCTURE_NOTIFY | xproto::EventMask::SUBSTRUCTURE_REDIRECT;
        self.conn.send_event(false, self.root, mask, ev).map_err(|e| xerr("client message", e))?;
        self.sync().map_err(|e| xerr("client message", e))
    }

    // ------------------------------------------------------------ keyboard

    fn core_keymap(&self) -> std::result::Result<CoreKeymap, String> {
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let r = self.conn.get_keyboard_mapping(min, max - min + 1).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        Ok(CoreKeymap { min, per: usize::from(r.keysyms_per_keycode), syms: r.keysyms })
    }

    /// (keycodes of modifier keys, modifier bits of Alt, Super and Num Lock)
    fn modifiers(&self, km: &CoreKeymap) -> std::result::Result<(BTreeSet<u8>, ModMasks), String> {
        let r = self.conn.get_modifier_mapping().map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        let per = usize::from(r.keycodes_per_modifier());
        Ok((r.keycodes.iter().copied().filter(|c| *c != 0).collect(), mod_masks(km, &r.keycodes, per)))
    }

    /// (active layout group, Caps Lock on)
    fn keyboard_state(&self) -> std::result::Result<(u8, bool), String> {
        if self.ext.xkb {
            let st = self.conn.xkb_get_state(u16::from(xkb::ID::USE_CORE_KBD)).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
            return Ok((u8::from(st.group), u16::from(st.locked_mods) & 2 != 0));
        }
        let p = self.conn.query_pointer(self.root).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        Ok((0, u16::from(p.mask) & 2 != 0))
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> std::result::Result<(), String> {
        let root = if kind == xproto::MOTION_NOTIFY_EVENT && detail == 0 { self.root } else { x11rb::NONE };
        self.conn.xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, root, x, y, 0).map(|_| ()).map_err(|e| e.to_string())
    }

    fn fake_key(&self, code: u8, pressed: bool) -> std::result::Result<(), String> {
        self.fake(if pressed { xproto::KEY_PRESS_EVENT } else { xproto::KEY_RELEASE_EVENT }, code, 0, 0)
    }

    fn bind(&self, binds: &[(u8, u32)]) -> std::result::Result<(), String> {
        for (code, sym) in binds {
            // The same keysym on both levels of the key's only group: Shift and the layout group
            // cannot change what it types.
            self.conn.change_keyboard_mapping(1, *code, 2, &[*sym, *sym]).map_err(|e| e.to_string())?;
        }
        if binds.is_empty() { Ok(()) } else { self.sync() }
    }

    /// Give borrowed keycodes back (no keysym), after applications have read what was typed.
    fn unbind(&self, codes: &[u8]) {
        if codes.is_empty() {
            return;
        }
        let _ = self.sync();
        std::thread::sleep(REBIND_SETTLE);
        for code in codes {
            let _ = self.conn.change_keyboard_mapping(1, *code, 1, &[0]);
        }
        let _ = self.sync();
    }

    /// What typing `text` takes right now, without sending anything.
    fn plan_text(&self, text: &str, keys: &mut Keys) -> Result<(CoreKeymap, Vec<Stroke>)> {
        let km = self.core_keymap().map_err(|e| xerr("keyboard mapping", e))?;
        let (reserved, _) = self.modifiers(&km).map_err(|e| xerr("modifier mapping", e))?;
        let (group, caps) = self.keyboard_state().map_err(|e| xerr("keyboard state", e))?;
        keys.spares.sync(&km, &reserved);
        let mut strokes = Vec::with_capacity(text.chars().count());
        for c in text.chars() {
            let sym = text_keysym(c).map_err(AdlError::unsupported)?;
            strokes.push(plan(&km, group, caps, sym).map_err(AdlError::unsupported)?);
        }
        if keys.spares.capacity() == 0 && strokes.iter().any(|s| matches!(s, Stroke::Spare { .. })) {
            return Err(AdlError::unsupported("the text has characters that are not on the active keyboard layout, and the keymap has no empty keycode to borrow for them"));
        }
        if strokes.iter().any(|s| matches!(s, Stroke::Layout { shift: true, .. })) && km.code_of(SHIFT_L).is_none() {
            return Err(AdlError::unsupported("the keymap has no Shift key"));
        }
        Ok((km, strokes))
    }

    fn type_text(&self, text: &str) -> Result<()> {
        let mut keys = self.keys();
        let (km, strokes) = self.plan_text(text, &mut keys)?;
        let shift = km.code_of(SHIFT_L);
        let run = |keys: &mut Keys| -> std::result::Result<(), String> {
            for (i, j, extras) in parts(&strokes, keys.spares.capacity()) {
                let (binds, evicted) = keys.spares.assign(&extras);
                if evicted {
                    self.sync()?;
                    std::thread::sleep(REBIND_SETTLE);
                }
                self.bind(&binds)?;
                for s in &strokes[i..j] {
                    let (code, with_shift) = match *s {
                        Stroke::Layout { code, shift } => (code, shift),
                        Stroke::Spare { sym } => (keys.spares.lookup(sym).ok_or_else(|| format!("no keycode left for keysym 0x{sym:x}"))?, false),
                    };
                    // Shift for this key only, unless the agent already holds it.
                    let add = shift.filter(|_| with_shift && !keys.shift_held);
                    if let Some(sc) = add {
                        self.fake_key(sc, true)?;
                    }
                    self.fake_key(code, true)?;
                    self.fake_key(code, false)?;
                    if let Some(sc) = add {
                        self.fake_key(sc, false)?;
                    }
                }
            }
            self.sync()
        };
        run(&mut keys).map_err(unknown)
    }

    fn key(&self, key: &Key, pressed: bool) -> Result<()> {
        let sym = keymap::keysym(key).ok_or_else(|| AdlError::unsupported(format!("no keysym for {key}")))?;
        let mut keys = self.keys();
        if !pressed {
            if let Some(code) = keys.down.remove(&sym) {
                if sym == SHIFT_L {
                    keys.shift_held = false;
                }
                self.fake_key(code, false).and_then(|_| self.sync()).map_err(unknown)?;
            }
            return Ok(());
        }
        let km = self.core_keymap().map_err(|e| xerr("keyboard mapping", e))?;
        if matches!(key, Key::Modifier(_)) {
            let code = km.code_of(sym).ok_or_else(|| AdlError::unsupported(format!("the keymap has no {key} key")))?;
            self.fake_key(code, true).and_then(|_| self.sync()).map_err(unknown)?;
            keys.down.insert(sym, code);
            keys.shift_held |= sym == SHIFT_L;
            return Ok(());
        }
        // A shortcut names the key by what it types on the first layout, whichever is active.
        let (code, with_shift) = match km.find(sym) {
            Some(h) => (h.code, h.shift),
            None => {
                let (reserved, _) = self.modifiers(&km).map_err(|e| xerr("modifier mapping", e))?;
                keys.spares.sync(&km, &reserved);
                if keys.spares.capacity() == 0 {
                    return Err(AdlError::unsupported(format!("{key} is not on the keyboard layout and the keymap has no empty keycode to borrow")));
                }
                let (binds, evicted) = keys.spares.assign(&[sym]);
                if evicted {
                    std::thread::sleep(REBIND_SETTLE);
                }
                self.bind(&binds).map_err(|e| xerr("keyboard mapping", e))?;
                (keys.spares.lookup(sym).ok_or_else(|| AdlError::internal("no keycode was bound"))?, false)
            }
        };
        let add = km.code_of(SHIFT_L).filter(|_| with_shift && !keys.shift_held);
        let send = || -> std::result::Result<(), String> {
            if let Some(sc) = add {
                self.fake_key(sc, true)?;
            }
            self.fake_key(code, true)?;
            if let Some(sc) = add {
                self.fake_key(sc, false)?;
            }
            self.sync()
        };
        send().map_err(unknown)?;
        keys.down.insert(sym, code);
        Ok(())
    }

    // ------------------------------------------------------------ safety

    fn refresh_xtest_devices(&self) {
        if !self.ext.xi {
            return;
        }
        let Some(r) = self.conn.xinput_xi_query_device(xinput::Device::ALL).ok().and_then(|k| k.reply().ok()) else { return };
        let ids = r.infos.iter().filter(|d| matches!(d.type_, xinput::DeviceType::SLAVE_POINTER | xinput::DeviceType::SLAVE_KEYBOARD) && String::from_utf8_lossy(&d.name).contains("XTEST")).map(|d| d.deviceid).collect();
        self.lock().xtest_devices = ids;
    }

    fn select_raw(&self, on: bool) {
        if !self.ext.xi {
            return;
        }
        use xinput::XIEventMask as M;
        let mask = if on { M::RAW_KEY_PRESS | M::RAW_BUTTON_PRESS | M::RAW_MOTION | M::RAW_TOUCH_BEGIN } else { M::from(0u32) };
        let _ = self.conn.xinput_xi_select_events(self.root, &[xinput::EventMask { deviceid: u16::from(xinput::Device::ALL_MASTER), mask: vec![mask] }]);
        let _ = self.conn.flush();
    }

    /// Passive grab of the emergency shortcut, with and without Caps Lock and Num Lock.
    fn grab_hotkey(&self) {
        let Some(hk) = &self.hotkey else { return };
        let note = |g: &mut Shared, why: String| {
            eprintln!("w3bs-desktop: emergency-stop shortcut {} unavailable ({why}); use the tray or `w3bs desktop disable`", hk.description);
            g.hotkey_note = why;
        };
        let km = match self.core_keymap() {
            Ok(km) => km,
            Err(e) => return note(&mut self.lock(), e),
        };
        let Some(code) = km.code_of(hk.keysym) else { return note(&mut self.lock(), "its key is not on the keyboard".into()) };
        let masks = self.modifiers(&km).map(|(_, m)| m).unwrap_or(ModMasks { alt: 8, super_: 64, num_lock: 16 });
        let base = hk.mask(masks);
        let combos: BTreeSet<u16> = [0, 2, masks.num_lock, masks.num_lock | 2].into_iter().map(|l| base | l).collect();
        let cookies: Vec<_> = combos.iter().map(|m| (*m, self.conn.grab_key(false, self.root, xproto::ModMask::from(*m), code, xproto::GrabMode::ASYNC, xproto::GrabMode::ASYNC))).collect();
        let mut failed = None;
        let mut grabs = vec![];
        for (m, k) in cookies {
            match k.map_err(|e| e.to_string()).and_then(|k| k.check().map_err(|e| e.to_string())) {
                Ok(()) => grabs.push(m),
                Err(e) => failed = Some(e),
            }
        }
        let mut g = self.lock();
        g.hotkey_code = (!grabs.is_empty()).then_some(code);
        g.hotkey_grabs = grabs;
        g.hotkey_note = String::new();
        if let Some(e) = failed {
            // Another program holds the same key combination.
            let why = format!("another program has grabbed it: {e}");
            if g.hotkey_grabs.is_empty() { note(&mut g, why) } else { g.hotkey_note = why }
        }
    }

    fn ungrab_hotkey(&self) {
        let (code, grabs) = {
            let mut g = self.lock();
            (g.hotkey_code.take(), std::mem::take(&mut g.hotkey_grabs))
        };
        if let Some(code) = code {
            for m in grabs {
                let _ = self.conn.ungrab_key(code, self.root, xproto::ModMask::from(m));
            }
            let _ = self.conn.flush();
        }
    }

    /// Let go of everything the agent holds and give borrowed keycodes back.
    fn release_all(&self) {
        let mut keys = self.keys();
        for code in std::mem::take(&mut keys.down).into_values() {
            let _ = self.fake_key(code, false);
        }
        for b in std::mem::take(&mut keys.buttons) {
            let _ = self.fake(xproto::BUTTON_RELEASE_EVENT, b, 0, 0);
        }
        keys.shift_held = false;
        let codes = keys.spares.take();
        self.unbind(&codes);
    }

    // ------------------------------------------------------------ pixels

    fn image(&self, x: f64, y: f64, width: u32, height: u32, alpha: bool) -> Result<Vec<u8>> {
        let f = self.format.ok_or_else(|| AdlError::unsupported("the root window's pixel format is not one this backend reads"))?;
        let (w, h) = (u16::try_from(width).map_err(|_| AdlError::invalid("image too wide"))?, u16::try_from(height).map_err(|_| AdlError::invalid("image too tall"))?);
        let r = self
            .conn
            .get_image(xproto::ImageFormat::Z_PIXMAP, self.root, x as i16, y as i16, w, h, !0)
            .map_err(|e| xerr("GetImage", e))?
            .reply()
            .map_err(|e| xerr("GetImage", e))?;
        to_rgb(&r.data, width, height, &f, alpha).ok_or_else(|| AdlError::unsupported(format!("cannot read {}-bit pixels", f.bits_per_pixel)))
    }

    /// Empty the damage object so it reports again, and count what it had gathered.
    fn rearm(&self, damage: u32) {
        let c = &*self.conn;
        let rects = if self.ext.xfixes {
            c.generate_id().ok().and_then(|region| {
                let _ = c.xfixes_create_region(region, &[]);
                let _ = c.damage_subtract(damage, x11rb::NONE, region);
                let got = c.xfixes_fetch_region(region).ok().and_then(|k| k.reply().ok());
                let _ = c.xfixes_destroy_region(region);
                got.map(|r| r.rectangles)
            })
        } else {
            let _ = c.damage_subtract(damage, x11rb::NONE, x11rb::NONE);
            let _ = c.flush();
            None
        };
        let mut g = self.lock();
        match rects {
            Some(rects) => rects.iter().for_each(|r| g.damaged(&rect_of(r))),
            None => g.seq_all += 1,
        }
    }
}

impl Drop for X11Adapter {
    fn drop(&mut self) {
        self.release_all();
    }
}

impl Adapter for X11Adapter {
    #[cfg(feature = "dbus")]
    fn ui(&self) -> Option<&dyn adl_broker::UiBackend> {
        Some(crate::atspi::shared())
    }

    #[cfg(feature = "dbus")]
    fn apps(&self) -> Result<Vec<AppInfo>> {
        crate::session::apps()
    }

    #[cfg(feature = "dbus")]
    fn launch(&self, app: &AppInfo) -> Result<()> {
        crate::session::launch(app)
    }

    #[cfg(feature = "dbus")]
    fn clipboard_read(&self) -> Result<String> {
        crate::session::clipboard_read()
    }

    #[cfg(feature = "dbus")]
    fn clipboard_write(&self, text: &str) -> Result<()> {
        crate::session::clipboard_write(text)
    }

    fn name(&self) -> String {
        BACKEND.into()
    }

    fn capabilities(&self) -> Vec<CapabilityReport> {
        let rep = |c, a, reason: String, f: Vec<String>| CapabilityReport { capability: c, availability: a, backend: BACKEND.into(), reason, features: f.into_iter().collect::<BTreeSet<_>>() };
        let strs = |f: &[&str]| f.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (hotkey, hotkey_note) = {
            let g = self.lock();
            (self.hotkey.as_ref().filter(|_| g.hotkey_note.is_empty() || g.hotkey_code.is_some()).map(|h| h.description.clone()), g.hotkey_note.clone())
        };
        let mut pointer = strs(&["absolute_motion", "relative_motion", "pointer_position", "button.back", "button.forward", "scroll.horizontal"]);
        let mut keyboard = strs(&["unicode_text"]);
        let mut notes = vec![];
        if self.ext.xi {
            pointer.push("physical_input_detection".into());
            keyboard.push("physical_input_detection".into());
        } else {
            notes.push("XInput 2.1 is missing: only a moved pointer is seen as the person taking over, not their keyboard".to_string());
        }
        match &hotkey {
            Some(h) => {
                pointer.push(format!("emergency_hotkey:{h}"));
                keyboard.push(format!("emergency_hotkey:{h}"));
            }
            None => notes.push(format!("no emergency-stop shortcut ({hotkey_note})")),
        }
        let input = |c, features: Vec<String>, extra: Option<String>| {
            if !self.ext.xtest {
                return rep(c, Availability::Unsupported, "the X server has no XTEST extension, so input cannot be injected".into(), vec![]);
            }
            let reasons: Vec<String> = notes.iter().cloned().chain(extra).collect();
            rep(c, if reasons.is_empty() { Availability::Available } else { Availability::Degraded }, reasons.join("; "), features)
        };
        let spare = self.core_keymap().ok().and_then(|km| self.modifiers(&km).ok().map(|(r, _)| km.free(&r).len()));
        let kb_note = match spare {
            Some(0) => Some("the keymap has no empty keycode, so only characters on the active layout can be typed".to_string()),
            None => Some("the keyboard mapping cannot be read".to_string()),
            _ => None,
        };
        let capture = match self.format {
            Some(f) if matches!(f.bits_per_pixel, 16 | 24 | 32) => {
                let mut feats = strs(&["get_image"]);
                if self.ext.damage {
                    feats.push("frame_stream".into());
                }
                rep(Capability::ScreenCapture, Availability::Available, String::new(), feats)
            }
            _ => rep(Capability::ScreenCapture, Availability::Unsupported, "the root window's pixel format is not one this backend reads".into(), vec![]),
        };
        let windows = match self.window_manager() {
            None => rep(Capability::Windows, Availability::Unsupported, "no EWMH window manager is running; without a window list targeted input is refused".into(), vec![]),
            Some(s) if !s.contains(&self.atoms._NET_CLIENT_LIST_STACKING) || !s.contains(&self.atoms._NET_ACTIVE_WINDOW) => {
                rep(Capability::Windows, Availability::Degraded, "the window manager does not publish stacking order or the active window; occlusion and focus checks are unreliable".into(), strs(&["geometry"]))
            }
            Some(_) => rep(Capability::Windows, Availability::Available, String::new(), strs(&["window_at", "focus", "geometry", "window_ops"])),
        };
        vec![input(Capability::Pointer, pointer, None), input(Capability::Keyboard, keyboard, kb_note), capture, windows].into_iter().chain(crate::shared_capabilities()).collect()
    }

    fn begin(&self) -> Result<()> {
        if !self.ext.xtest {
            return Err(AdlError::new(ErrorCode::Blocked, "the X server has no XTEST extension, so input cannot be injected"));
        }
        self.sync().map_err(|e| AdlError::new(ErrorCode::Blocked, format!("the X server is not answering: {e}")))?;
        self.refresh_xtest_devices();
        {
            let mut g = self.lock();
            g.enabled = true;
            g.expected = None;
            g.physical = false;
        }
        self.select_raw(true);
        self.grab_hotkey();
        Ok(())
    }

    fn end(&self) {
        {
            let mut g = self.lock();
            g.enabled = false;
            g.expected = None;
            g.physical = false;
        }
        self.select_raw(false);
        self.ungrab_hotkey();
        self.release_all();
    }

    fn close_streams(&self) -> usize {
        let open = self.lock().damage.is_some();
        self.stop_frame_stream();
        usize::from(open)
    }

    fn layout(&self) -> Result<Layout> {
        let displays = self.displays()?;
        Ok(Layout { generation: self.lock().generation, displays })
    }

    fn windows(&self) -> Result<Vec<WindowInfo>> {
        Ok(self.snapshot()?.windows(&self.displays()?))
    }

    fn focused_window(&self) -> Result<Option<WindowInfo>> {
        Ok(self.snapshot()?.focused(&self.displays()?))
    }

    fn window_at(&self, x: f64, y: f64) -> Result<Option<WindowInfo>> {
        Ok(self.snapshot()?.window_at(x, y, &self.displays()?))
    }

    fn window_op(&self, window: &WindowInfo, op: &WindowOp) -> Result<()> {
        let id = u32::from_str_radix(window.id.trim_start_matches("0x"), 16).map_err(|_| AdlError::not_found(format!("no window {}", window.id)))?;
        let a = &self.atoms;
        // Source indication 2: a pager acting for the person, which window managers obey.
        match op {
            WindowOp::Focus => self.client_message(id, a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]),
            WindowOp::Close => self.client_message(id, a._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]),
            WindowOp::Minimize => self.client_message(id, a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]),
            WindowOp::Maximize => self.client_message(id, a._NET_WM_STATE, [1, a._NET_WM_STATE_MAXIMIZED_VERT, a._NET_WM_STATE_MAXIMIZED_HORZ, 2, 0]),
            WindowOp::Restore => {
                self.client_message(id, a._NET_WM_STATE, [0, a._NET_WM_STATE_MAXIMIZED_VERT, a._NET_WM_STATE_MAXIMIZED_HORZ, 2, 0])?;
                if window.bounds.is_none() {
                    self.client_message(id, a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0])?;
                }
                Ok(())
            }
            // NorthWest gravity (1): x and y place the frame's corner. Bits 8 to 11 say which of
            // x, y, width and height are given; bits 12 and up are the source indication.
            WindowOp::Move { x, y } => self.client_message(id, a._NET_MOVERESIZE_WINDOW, [1 | 1 << 8 | 1 << 9 | 2 << 12, x.round() as i32 as u32, y.round() as i32 as u32, 0, 0]),
            WindowOp::Resize { width, height } => {
                // The message sizes the client; the caller means the frame.
                let e = self.cardinals(id, a._NET_FRAME_EXTENTS, 4).filter(|v| v.len() >= 4).unwrap_or_else(|| vec![0; 4]);
                let (w, h) = ((width.round() as i64 - i64::from(e[0]) - i64::from(e[1])).max(1), (height.round() as i64 - i64::from(e[2]) - i64::from(e[3])).max(1));
                self.client_message(id, a._NET_MOVERESIZE_WINDOW, [1 | 1 << 10 | 1 << 11 | 2 << 12, 0, 0, w as u32, h as u32])
            }
        }
    }

    fn inspect(&self, _window: &str) -> Result<AccessNode> {
        Err(AdlError::unsupported("this backend has no window tree of its own; use the accessibility tools (AT-SPI) to read inside a window"))
    }

    fn capture(&self, display: &str) -> Result<(Vec<u8>, u32, u32)> {
        let d = self.displays()?.into_iter().find(|d| d.id == display).ok_or_else(|| AdlError::not_found(format!("no display {display}")))?;
        let (w, h) = d.pixel_size();
        let rgb = self.image(d.logical.x, d.logical.y, w, h, false)?;
        Ok((encode_png(&rgb, w, h)?, w, h))
    }

    fn start_frame_stream(&self) -> bool {
        if !self.ext.damage || self.format.is_none() {
            return false;
        }
        if self.lock().damage.is_some() {
            return true;
        }
        let Ok(id) = self.conn.generate_id() else { return false };
        let made = self.conn.damage_create(id, self.root, damage::ReportLevel::NON_EMPTY).map_err(|e| e.to_string()).and_then(|k| k.check().map_err(|e| e.to_string()));
        if let Err(e) = made {
            eprintln!("w3bs-desktop: DAMAGE on the root window failed ({e}); recordings use screenshots");
            return false;
        }
        let mut g = self.lock();
        g.damage = Some(id);
        // Something may have drawn already, and its notify may have come and gone before this
        // line: start as if it had, so the first read empties the damage object.
        g.armed = false;
        g.seq_all += 1; // whatever was seen before the stream is stale
        true
    }

    fn stop_frame_stream(&self) {
        if let Some(id) = self.lock().damage.take() {
            let _ = self.conn.damage_destroy(id);
            let _ = self.conn.flush();
        }
    }

    fn stream_pixels(&self, display: &str, crop: Option<PixelRect>) -> Option<StreamPixels> {
        let d = self.displays().ok()?.into_iter().find(|d| d.id == display)?;
        let (damage, rearm) = {
            let mut g = self.lock();
            let id = g.damage?;
            (id, !std::mem::replace(&mut g.armed, true))
        };
        // Emptied before the pixels are read: a change after this point reports again, and a
        // change before it is in the pixels read below.
        if rearm {
            self.rearm(damage);
        }
        let seq = self.lock().seq_of(display);
        let (width, height) = d.pixel_size();
        let Some(c) = crop.and_then(|c| clamp_crop(c, width, height)) else {
            return Some(StreamPixels { seq, width, height, rgba: vec![], crop: None });
        };
        let rgba = self.image(d.logical.x + f64::from(c.x), d.logical.y + f64::from(c.y), c.width, c.height, true).ok()?;
        Some(StreamPixels { seq, width, height, rgba, crop: Some(c) })
    }

    fn pointer_position(&self) -> Result<Option<(f64, f64)>> {
        let p = self.conn.query_pointer(self.root).map_err(|e| xerr("pointer", e))?.reply().map_err(|e| xerr("pointer", e))?;
        Ok(p.same_screen.then_some((f64::from(p.root_x), f64::from(p.root_y))))
    }

    fn emit(&self, event: &InputEvent) -> Result<()> {
        if !self.lock().enabled {
            return Err(AdlError::new(ErrorCode::Disabled, "input is not open; enable agent access first"));
        }
        let send = |r: std::result::Result<(), String>| r.and_then(|_| self.sync()).map_err(unknown);
        match event {
            // `expected` is cleared while the pointer is on its way, so the supervisor's check
            // never compares the new position with the old expectation.
            InputEvent::MotionAbsolute { x, y } => {
                let (xi, yi) = (x.round().clamp(-32768.0, 32767.0) as i16, y.round().clamp(-32768.0, 32767.0) as i16);
                self.lock().expected = None;
                send(self.fake(xproto::MOTION_NOTIFY_EVENT, 0, xi, yi))?;
                self.lock().expected = Some((f64::from(xi), f64::from(yi)));
            }
            InputEvent::MotionRelative { dx, dy } => {
                self.lock().expected = None;
                send(self.fake(xproto::MOTION_NOTIFY_EVENT, 1, dx.round() as i16, dy.round() as i16))?;
                // The server clamps at the screen edge; read where it landed.
                let at = self.pointer_position().ok().flatten();
                self.lock().expected = at;
            }
            InputEvent::Button { button, pressed } => {
                let b = match button {
                    Button::Left => 1,
                    Button::Middle => 2,
                    Button::Right => 3,
                    Button::Back => 8,
                    Button::Forward => 9,
                };
                send(self.fake(if *pressed { xproto::BUTTON_PRESS_EVENT } else { xproto::BUTTON_RELEASE_EVENT }, b, 0, 0))?;
                let mut keys = self.keys();
                if *pressed { keys.buttons.insert(b) } else { keys.buttons.remove(&b) };
            }
            InputEvent::Scroll { axis, steps } => {
                // The wheel is buttons on X11: 4 up, 5 down, 6 left, 7 right, one click a step.
                let b = match (axis, *steps > 0) {
                    (Axis::Vertical, false) => 4,
                    (Axis::Vertical, true) => 5,
                    (Axis::Horizontal, false) => 6,
                    (Axis::Horizontal, true) => 7,
                };
                let clicks = || -> std::result::Result<(), String> {
                    for _ in 0..steps.unsigned_abs() {
                        self.fake(xproto::BUTTON_PRESS_EVENT, b, 0, 0)?;
                        self.fake(xproto::BUTTON_RELEASE_EVENT, b, 0, 0)?;
                    }
                    Ok(())
                };
                send(clicks())?;
            }
            InputEvent::Key { key, pressed } => self.key(key, *pressed)?,
            InputEvent::Text { text } => self.type_text(text)?,
        }
        Ok(())
    }

    fn preflight(&self, action: &Action) -> Result<()> {
        match action {
            Action::KeyPress { key } | Action::KeyDown { key } | Action::KeyUp { key } if matches!(key, Key::Modifier(Modifier::Command | Modifier::Option)) => {
                Err(AdlError::unsupported("Command and Option are macOS keys; use primary, ctrl or alt"))
            }
            Action::Type { text } => {
                // A copy of the borrowed keycodes: checking must not change what is bound.
                let mut probe = Keys { spares: self.keys().spares.clone(), ..Default::default() };
                self.plan_text(text, &mut probe).map(|_| ())
            }
            _ => Ok(()),
        }
    }

    fn safety_interlock(&self) -> Option<String> {
        if let Some(l) = self.locker() {
            return Some(format!("the session is locked ({l})"));
        }
        match self.snapshot() {
            Ok(s) => s.auth_dialog().map(|d| format!("an authentication dialog ({}) is on screen; the person must answer it", d.class)),
            Err(e) => Some(format!("cannot read the X11 window list: {}", e.message)),
        }
    }

    fn poll_events(&self) -> Vec<SessionEvent> {
        let (enabled, expected) = {
            let g = self.lock();
            (g.enabled, g.expected)
        };
        // A pointer warp raises no raw event; the pointer not being where we left it does.
        if enabled
            && let Some((ex, ey)) = expected
            && let Ok(Some((x, y))) = self.pointer_position()
            && ((x - ex).abs() > 4.0 || (y - ey).abs() > 4.0)
        {
            let mut g = self.lock();
            if g.expected == expected {
                g.expected = None;
                g.physical = true;
            }
        }
        let mut out = {
            let mut g = self.lock();
            let mut out = std::mem::take(&mut g.pending);
            if std::mem::take(&mut g.physical) && g.enabled {
                out.push(SessionEvent::PhysicalInput);
            }
            out
        };
        #[cfg(feature = "dbus")]
        {
            if let Some(l) = &self.logind {
                out.extend(l.drain());
            }
            if let Some(s) = &self.screensaver {
                out.extend(s.drain());
            }
        }
        out.dedup();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slice of a US keymap as the core protocol shows it (4 keysyms a key), keycodes 8..=68.
    fn us() -> CoreKeymap {
        let mut syms = vec![0u32; 61 * 4];
        let mut set = |code: usize, a: u32, b: u32| {
            syms[(code - 8) * 4] = a;
            syms[(code - 8) * 4 + 1] = b;
        };
        set(9, 0xff1b, 0); // Escape
        set(10, '1' as u32, '!' as u32);
        set(11, '2' as u32, '@' as u32);
        set(24, 'q' as u32, 'Q' as u32);
        set(26, 'e' as u32, 'E' as u32);
        set(36, 0xff0d, 0); // Return
        set(38, 'a' as u32, 'A' as u32);
        set(50, SHIFT_L, 0);
        set(59, ',' as u32, '<' as u32);
        set(64, ALT_L, META_L);
        set(65, ' ' as u32, 0);
        set(66, 0xffe5, 0); // Caps_Lock
        CoreKeymap { min: 8, per: 4, syms }
    }

    #[test]
    fn layout_characters_use_their_own_key() {
        let km = us();
        assert_eq!(km.find('e' as u32), Some(KeyHit { code: 26, shift: false, alphabetic: true }));
        assert_eq!(km.find('E' as u32), Some(KeyHit { code: 26, shift: true, alphabetic: true }));
        assert_eq!(km.find('!' as u32), Some(KeyHit { code: 10, shift: true, alphabetic: false }));
        assert_eq!(km.find(0xff0d), Some(KeyHit { code: 36, shift: false, alphabetic: false }));
        assert_eq!(km.find(keymap::char_keysym('é')), None);
        assert_eq!(km.find(0), None, "NoSymbol is not a key");
        assert_eq!(km.code_of(SHIFT_L), Some(50));
        assert_eq!(km.code_of(META_L), Some(64), "found on a later level");
        assert_eq!(plan(&km, 0, false, 'Q' as u32), Ok(Stroke::Layout { code: 24, shift: true }));
        assert_eq!(plan(&km, 0, false, ' ' as u32), Ok(Stroke::Layout { code: 65, shift: false }));
    }

    #[test]
    fn other_characters_borrow_a_spare_key() {
        let km = us();
        for c in ['é', 'ü', 'ß', '€', '日', '✓'] {
            let sym = keymap::char_keysym(c);
            assert_eq!(plan(&km, 0, false, sym), Ok(Stroke::Spare { sym }), "{c}");
        }
        assert_eq!(keymap::char_keysym('€'), 0x0100_20ac);
        // A second layout group is active: the core keymap's first group no longer says what a
        // key types, so even ASCII goes through a spare key.
        assert_eq!(plan(&km, 1, false, 'a' as u32), Ok(Stroke::Spare { sym: 'a' as u32 }));
    }

    #[test]
    fn caps_lock_inverts_shift_or_refuses() {
        let km = us();
        assert_eq!(plan(&km, 0, true, 'a' as u32), Ok(Stroke::Layout { code: 38, shift: true }));
        assert_eq!(plan(&km, 0, true, 'A' as u32), Ok(Stroke::Layout { code: 38, shift: false }));
        assert_eq!(plan(&km, 0, true, '1' as u32), Ok(Stroke::Spare { sym: '1' as u32 }), "no case: a spare key ignores the lock");
        assert!(plan(&km, 0, true, keymap::char_keysym('é')).unwrap_err().contains("Caps Lock"));
        assert!(plan(&km, 1, true, 'a' as u32).is_err());
    }

    #[test]
    fn case_pairs() {
        assert_eq!(case_pair('a' as u32), Some(('a' as u32, 'A' as u32)));
        assert_eq!(case_pair(0xc9), Some((0xe9, 0xc9)), "É");
        assert_eq!(case_pair(0x0100_0436), Some((0x0100_0436, 0x0100_0416)), "Cyrillic zhe");
        assert_eq!(case_pair('1' as u32), None);
        assert_eq!(case_pair(0xdf), None, "ß has no single upper case character");
        assert_eq!(case_pair(0x0100_65e5), None);
        assert_eq!(case_pair(0xff0d), None, "function keysyms have no case");
    }

    #[test]
    fn text_keysyms_refuse_control_characters() {
        assert_eq!(text_keysym('\n'), Ok(0xff0d));
        assert_eq!(text_keysym('\t'), Ok(0xff09));
        assert_eq!(text_keysym('ß'), Ok(0xdf));
        assert!(text_keysym('\u{1b}').is_err());
        assert!(text_keysym('\r').is_err());
    }

    #[test]
    fn spares_are_assigned_kept_and_evicted_oldest_first() {
        let km = us();
        let reserved: BTreeSet<u8> = [50, 64].into();
        let free = km.free(&reserved);
        assert_eq!(free[..3], [68, 67, 63], "highest empty keycodes first");
        assert!(!free.contains(&50) && !free.contains(&26));
        let mut s = Spares::default();
        s.sync(&km, &reserved);
        assert_eq!(s.capacity(), MAX_SPARES.min(free.len()));
        // Three free keycodes only.
        s.free = vec![68, 67, 63];
        let (binds, evicted) = s.assign(&[0xe9, 0xfc, 0xe9]);
        assert_eq!((binds.len(), evicted), (2, false));
        let e_code = s.lookup(0xe9).unwrap();
        assert_eq!(s.assign(&[0xe9]), (vec![], false), "already bound");
        let (binds, evicted) = s.assign(&[0xdf, 0x0100_20ac]);
        assert!(evicted, "the fourth keysym takes over the least recently used keycode");
        assert_eq!(binds.len(), 2);
        assert_eq!(s.lookup(0xfc), None);
        assert_eq!(s.lookup(0xe9), Some(e_code), "used more recently, so kept");
        // The person changed the layout: bindings the live keymap no longer shows are forgotten.
        let mut live = us();
        let i = (usize::from(e_code) - 8) * 4;
        live.syms[i] = 0xe9;
        live.syms[i + 1] = 0xe9;
        s.sync(&live, &reserved);
        assert_eq!(s.bound, vec![(e_code, 0xe9)]);
        assert!(!s.free.contains(&e_code));
    }

    #[test]
    fn long_texts_are_typed_in_parts() {
        let strokes: Vec<Stroke> = [1u32, 2, 1, 3, 4].iter().map(|s| Stroke::Spare { sym: *s }).chain([Stroke::Layout { code: 38, shift: false }]).collect();
        assert_eq!(parts(&strokes, 2), vec![(0, 3, vec![1, 2]), (3, 6, vec![3, 4])]);
        assert_eq!(parts(&strokes, 8), vec![(0, 6, vec![1, 2, 3, 4])]);
        assert_eq!(parts(&strokes[5..], 0), vec![(0, 1, vec![])], "layout keys need no spare");
        assert!(parts(&strokes, 0).is_empty());
    }

    #[test]
    fn modifier_masks_come_from_the_modifier_map() {
        let mut km = us();
        km.syms[(67 - 8) * 4] = SUPER_L;
        km.syms[(68 - 8) * 4] = NUM_LOCK;
        // Shift, Lock, Control, Mod1 (Alt), Mod2 (Super here), Mod3 (Num Lock here), Mod4, Mod5.
        let modmap = [50, 0, 66, 0, 0, 0, 64, 0, 67, 0, 68, 0, 0, 0, 0, 0];
        let m = mod_masks(&km, &modmap, 2);
        assert_eq!(m, ModMasks { alt: 8, super_: 16, num_lock: 32 });
        assert_eq!(mod_masks(&us(), &[0; 16], 2), ModMasks { alt: 8, super_: 64, num_lock: 16 }, "the usual bits when the map is silent");
        let hk = parse_hotkey(DEFAULT_HOTKEY).unwrap();
        assert_eq!(hk.mask(m), 8 | 16);
    }

    #[test]
    fn hotkeys_parse_from_xdg_syntax() {
        let hk = parse_hotkey("LOGO+ALT+Escape").unwrap();
        assert_eq!((hk.mods.clone(), hk.keysym, hk.description.as_str()), (vec![Modifier::Super, Modifier::Alt], 0xff1b, "Super+Alt+Escape"));
        let hk = parse_hotkey("ctrl+shift+F12").unwrap();
        assert_eq!((hk.keysym, hk.description.as_str()), (0xffc9, "Ctrl+Shift+F12"));
        assert_eq!(hk.mask(ModMasks { alt: 8, super_: 64, num_lock: 16 }), 1 | 4);
        assert!(parse_hotkey("Escape").is_none(), "a bare key is refused");
        assert!(parse_hotkey("HYPER+x").is_none());
        assert!(parse_hotkey("ALT+nosuchkey").is_none());
        assert!(parse_hotkey("").is_none());
    }

    #[test]
    fn crtcs_map_to_displays() {
        let crtcs = [
            Crtc { name: "DP-1".into(), x: 0, y: 0, width: 2560, height: 1440, rotation: 1, primary: false },
            Crtc { name: "HDMI-1".into(), x: 2560, y: -200, width: 1080, height: 1920, rotation: 2, primary: true },
            Crtc { name: "off".into(), x: 0, y: 0, width: 0, height: 0, rotation: 1, primary: false },
        ];
        let d = displays(&crtcs, (3640, 1920));
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].logical, Rect { x: 0.0, y: 0.0, width: 2560.0, height: 1440.0 });
        assert_eq!((d[0].scale, d[0].pixel_size(), d[0].primary), (1.0, (2560, 1440), false));
        assert_eq!((d[1].rotation, d[1].primary), (Rotation::Rotate90, true));
        assert_eq!(d[1].logical, Rect { x: 2560.0, y: -200.0, width: 1080.0, height: 1920.0 }, "a CRTC's box is already rotated");
        let one = displays(&[], (1280, 800));
        assert_eq!((one[0].id.as_str(), one[0].logical.width, one[0].primary), ("screen", 1280.0, true), "no RandR: the root window");
        assert!(displays(&crtcs[..1], (1, 1))[0].primary, "some display is always primary");
    }

    fn win(id: u32, class: &str, at: (f64, f64), size: (f64, f64)) -> XWindow {
        XWindow { id, class: class.into(), title: class.into(), bounds: Rect { x: at.0, y: at.1, width: size.0, height: size.1 }, desktop: Some(0), hidden: false, viewable: true, kind: Kind::Normal }
    }

    fn desk() -> Vec<DisplayInfo> {
        displays(&[Crtc { name: "screen".into(), x: 0, y: 0, width: 1280, height: 800, rotation: 1, primary: true }, Crtc { name: "right".into(), x: 1280, y: 0, width: 1280, height: 800, rotation: 1, primary: false }], (2560, 800))
    }

    #[test]
    fn stacking_decides_window_at() {
        let mut desktop = win(1, "xfdesktop", (0.0, 0.0), (1280.0, 800.0));
        desktop.kind = Kind::Desktop;
        desktop.desktop = Some(u32::MAX);
        let mut panel = win(5, "xfce4-panel", (0.0, 0.0), (1280.0, 26.0));
        panel.kind = Kind::Dock;
        panel.desktop = Some(u32::MAX);
        let mut minimized = win(3, "mousepad", (100.0, 100.0), (900.0, 600.0));
        minimized.hidden = true;
        minimized.viewable = false;
        let mut elsewhere = win(4, "firefox", (0.0, 0.0), (1280.0, 800.0));
        elsewhere.desktop = Some(1);
        elsewhere.viewable = false;
        // Bottom to top: desktop, T1, minimized, other workspace, T2 over T1, the panel.
        let s = Snapshot { windows: vec![desktop, win(2, "t1", (100.0, 100.0), (600.0, 400.0)), minimized, elsewhere, win(6, "t2", (400.0, 300.0), (600.0, 400.0)), panel], active: Some(6), current_desktop: Some(0) };
        let d = desk();
        let at = |x, y| s.window_at(x, y, &d).map(|w| w.app_id);
        assert_eq!(at(500.0, 350.0).as_deref(), Some("t2"), "T2 covers T1 where they overlap");
        assert_eq!(at(150.0, 150.0).as_deref(), Some("t1"));
        assert_eq!(at(900.0, 650.0).as_deref(), Some("t2"), "a minimized window covers nothing");
        assert_eq!(at(1200.0, 750.0).as_deref(), Some("xfdesktop"), "a window on another workspace covers nothing");
        assert_eq!(at(640.0, 10.0).as_deref(), Some("xfce4-panel"), "a panel covers what is under it");
        assert_eq!(at(2000.0, 400.0), None);
        let list = s.windows(&d);
        assert_eq!(list.iter().map(|w| w.app_id.as_str()).collect::<Vec<_>>(), ["t2", "firefox", "mousepad", "t1"], "topmost first, no panel or desktop");
        assert_eq!(list.iter().filter(|w| w.focused).count(), 1);
        assert_eq!((list[0].id.as_str(), list[0].display.as_deref()), ("0x6", Some("screen")));
        assert!(list[1].bounds.is_none() && list[2].bounds.is_none(), "off-screen windows have no box");
        assert_eq!(s.focused(&d).unwrap().app_id, "t2");
        // A window on every workspace is on this one; with no workspace property, so is any.
        let mut sticky = win(7, "sticky", (0.0, 0.0), (10.0, 10.0));
        sticky.desktop = Some(u32::MAX);
        assert!(s.on_screen(&sticky));
        sticky.desktop = None;
        assert!(s.on_screen(&sticky));
        sticky.bounds.x = 1300.0;
        assert_eq!(s.info(&sticky, &d).display.as_deref(), Some("right"));
    }

    #[test]
    fn authentication_dialogs_are_found() {
        let s = Snapshot { windows: vec![win(1, "xfce4-terminal", (0.0, 0.0), (1.0, 1.0)), win(2, "polkit-gnome-authentication-agent-1", (0.0, 0.0), (1.0, 1.0))], active: None, current_desktop: None };
        assert_eq!(s.auth_dialog().unwrap().id, 2);
        let mut gone = s.clone();
        gone.windows[1].viewable = false;
        assert!(gone.auth_dialog().is_none());
        assert_eq!(parse_wm_class(b"xfce4-terminal\0Xfce4-terminal\0"), "xfce4-terminal");
        assert_eq!(parse_wm_class(b"Navigator\0firefox\0"), "firefox");
        assert_eq!(parse_wm_class(b"only\0"), "only");
        assert_eq!(parse_wm_class(b""), "");
    }

    #[test]
    fn frame_geometry() {
        // xfwm4: a 600x400 client at (104, 127) inside a frame with a 23 px title and 4 px sides.
        assert_eq!(frame_rect((104, 127), (600, 400), Some([4, 4, 23, 4]), None), Rect { x: 100.0, y: 104.0, width: 608.0, height: 427.0 });
        assert_eq!(frame_rect((10, 20), (300, 200), None, None), Rect { x: 10.0, y: 20.0, width: 300.0, height: 200.0 });
        // GTK client-side decorations: the window includes a 26 px invisible shadow margin.
        assert_eq!(frame_rect((74, 74), (652, 452), Some([0, 0, 0, 0]), Some([26, 26, 23, 29])), Rect { x: 100.0, y: 97.0, width: 600.0, height: 400.0 });
        assert_eq!(frame_rect((0, 0), (10, 10), None, Some([26, 26, 23, 29])).width, 0.0, "never negative");
        assert_eq!(frame_rect((5, 5), (10, 10), Some([1, 1, 1, 1]), Some([0, 0, 0, 0])), Rect { x: 4.0, y: 4.0, width: 12.0, height: 12.0 }, "empty GTK extents are no extents");
        assert!(intersects(&Rect { x: 0.0, y: 0.0, width: 10.0, height: 10.0 }, &Rect { x: 9.0, y: 9.0, width: 5.0, height: 5.0 }));
        assert!(!intersects(&Rect { x: 0.0, y: 0.0, width: 10.0, height: 10.0 }, &Rect { x: 10.0, y: 0.0, width: 5.0, height: 5.0 }));
    }

    #[test]
    fn pixels_convert_to_rgb() {
        let bgrx = PixelFormat { bits_per_pixel: 32, scanline_pad: 32, lsb_first: true, red: 0xff0000, green: 0xff00, blue: 0xff };
        let data = [3, 2, 1, 0, 30, 20, 10, 0];
        assert_eq!(to_rgb(&data, 2, 1, &bgrx, false).unwrap(), [1, 2, 3, 10, 20, 30]);
        assert_eq!(to_rgb(&data, 2, 1, &bgrx, true).unwrap(), [1, 2, 3, 255, 10, 20, 30, 255]);
        assert!(to_rgb(&data[..4], 2, 1, &bgrx, false).is_none(), "short data is refused, not read past");
        // Big-endian server, same masks: the bytes are X, R, G, B.
        let xrgb = PixelFormat { lsb_first: false, ..bgrx };
        assert_eq!(to_rgb(&[0, 1, 2, 3], 1, 1, &xrgb, false).unwrap(), [1, 2, 3]);
        // 24 bits a pixel with rows padded to 32 bits: one pixel is three bytes and a pad byte.
        let packed = PixelFormat { bits_per_pixel: 24, scanline_pad: 32, ..bgrx };
        assert_eq!(packed.stride(1), 4);
        assert_eq!(to_rgb(&[3, 2, 1, 99, 6, 5, 4, 99], 1, 2, &packed, false).unwrap(), [1, 2, 3, 4, 5, 6]);
        // RGB565: white, then pure red.
        let rgb565 = PixelFormat { bits_per_pixel: 16, scanline_pad: 32, lsb_first: true, red: 0xf800, green: 0x07e0, blue: 0x001f };
        assert_eq!(to_rgb(&[0xff, 0xff, 0x00, 0xf8], 2, 1, &rgb565, false).unwrap(), [255, 255, 255, 255, 0, 0]);
        assert!(to_rgb(&[0], 1, 1, &PixelFormat { bits_per_pixel: 8, ..bgrx }, false).is_none());
        let png = encode_png(&[1, 2, 3, 10, 20, 30], 2, 1).unwrap();
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 2);
    }

    #[test]
    fn crops_are_clamped_and_damage_moves_only_the_touched_display() {
        assert_eq!(clamp_crop(PixelRect { x: 100, y: 700, width: 600, height: 400 }, 1280, 800), Some(PixelRect { x: 100, y: 700, width: 600, height: 100 }));
        assert_eq!(clamp_crop(PixelRect { x: 1280, y: 0, width: 10, height: 10 }, 1280, 800), None);
        assert_eq!(clamp_crop(PixelRect { x: 0, y: 0, width: 0, height: 10 }, 1280, 800), None);
        let mut s = Shared { displays: Some(desk()), ..Default::default() };
        let (a, b) = (s.seq_of("screen"), s.seq_of("right"));
        s.damaged(&Rect { x: 10.0, y: 10.0, width: 50.0, height: 50.0 });
        assert_eq!((s.seq_of("screen"), s.seq_of("right")), (a + 1, b), "damage on the left display only");
        s.damaged(&Rect { x: 1270.0, y: 0.0, width: 20.0, height: 20.0 });
        assert_eq!((s.seq_of("screen"), s.seq_of("right")), (a + 2, b + 1), "damage across the seam");
        s.displays = None;
        s.damaged(&Rect { x: 0.0, y: 0.0, width: 1.0, height: 1.0 });
        assert_eq!((s.seq_of("screen"), s.seq_of("right")), (a + 3, b + 2), "layout unknown: every display");
    }

    #[test]
    fn only_devices_that_are_not_xtest_count_as_the_person() {
        let mut s = Shared { enabled: true, xtest_devices: [4, 5].into(), ..Default::default() };
        s.raw(4);
        s.raw(5);
        assert!(!s.physical, "our own XTEST injection");
        s.raw(11);
        assert!(s.physical, "a real keyboard or mouse");
        let mut off = Shared { xtest_devices: [4, 5].into(), ..Default::default() };
        off.raw(11);
        assert!(!off.physical, "nothing is watched while agent access is off");
    }
}
