//! The interface every desktop backend implements (PRD sections 9 and 13).
//!
//! Adapters are deliberately dumb: they report what exists and emit primitive events. All
//! authorization, leases, coordinate validation, chunking and cancellation live in the broker,
//! so a new platform cannot accidentally weaken the safety model.

use adl_schema::{AppInfo, UiLimits, UiOp, WindowOp, AdlError, AccessNode, Action, Axis, Button, CapabilityReport, Key, Layout, Result, WindowInfo};

/// One primitive input event, in desktop logical coordinates.
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    MotionAbsolute { x: f64, y: f64 },
    MotionRelative { dx: f64, dy: f64 },
    Button { button: Button, pressed: bool },
    Scroll { axis: Axis, steps: i32 },
    Key { key: Key, pressed: bool },
    /// Text insertion of a short chunk (at most `limits::TEXT_CHUNK_CHARS` characters).
    Text { text: String },
}

/// A rectangle in one display's pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// What `Adapter::stream_pixels` returns.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamPixels {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA of the requested crop (clamped to the frame).
    pub rgba: Vec<u8>,
    pub crop: Option<PixelRect>,
}

/// Something that happened to the session that the broker must react to.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionEvent {
    Locked,
    Unlocked,
    Suspending,
    Resumed,
    LoggingOut,
    /// The human used a physical pointer or keyboard (only where reliably distinguishable).
    PhysicalInput,
    /// The emergency-stop shortcut fired.
    EmergencyStop,
    /// The OS revoked a permission the adapter depended on.
    PermissionLost(String),
    /// Display configuration changed; captures and display-space points are now stale.
    LayoutChanged,
    /// The adapter process or backend failed.
    AdapterFailed(String),
}

/// A window's accessibility tree, read and driven element by element. Handles are the adapter's
/// own; the broker re-reads the element behind one before every use, so an adapter only has to
/// fail (`target_stale`) when the handle no longer leads to an element of that window.
pub trait UiBackend: Send + Sync {
    /// The tree under `root` (a handle), or the whole window, and whether all of it was read.
    fn tree(&self, window: &WindowInfo, root: Option<&str>, limits: &UiLimits) -> Result<(AccessNode, bool)>;
    /// One element, without its children.
    fn node(&self, window: &WindowInfo, handle: &str) -> Result<AccessNode>;
    /// Do one thing to one element. Must not synthesize pointer or keyboard input.
    fn act(&self, window: &WindowInfo, handle: &str, op: &UiOp) -> Result<()>;
}

pub trait Adapter: Send + Sync {
    /// The element-level backend, when this platform has one.
    fn ui(&self) -> Option<&dyn UiBackend> {
        None
    }
    fn window_op(&self, _window: &WindowInfo, op: &WindowOp) -> Result<()> {
        Err(AdlError::unsupported(format!("this backend cannot {} windows", op.name())))
    }
    fn apps(&self) -> Result<Vec<AppInfo>> {
        Err(AdlError::unsupported("this backend cannot list applications"))
    }
    fn launch(&self, _app: &AppInfo) -> Result<()> {
        Err(AdlError::unsupported("this backend cannot start applications"))
    }
    fn clipboard_read(&self) -> Result<String> {
        Err(AdlError::unsupported("this backend cannot read the clipboard"))
    }
    fn clipboard_write(&self, _text: &str) -> Result<()> {
        Err(AdlError::unsupported("this backend cannot write the clipboard"))
    }
    /// Stable backend identity, e.g. `mock`, `linux-portal`, `windows-uia`.
    fn name(&self) -> String;
    fn capabilities(&self) -> Vec<CapabilityReport>;
    /// Prepare backend sessions (portal sessions, permission prompts) when the human enables.
    fn begin(&self) -> Result<()>;
    /// Tear down every backend session and stream. Must not block on a hung application.
    fn end(&self);
    /// Close any open observation streams; returns how many were closed.
    fn close_streams(&self) -> usize {
        0
    }
    fn layout(&self) -> Result<Layout>;
    fn windows(&self) -> Result<Vec<WindowInfo>>;
    fn focused_window(&self) -> Result<Option<WindowInfo>> {
        Ok(self.windows()?.into_iter().find(|w| w.focused))
    }
    /// Topmost window at a desktop logical point, used to detect occlusion before clicking.
    fn window_at(&self, x: f64, y: f64) -> Result<Option<WindowInfo>>;
    fn inspect(&self, window: &str) -> Result<AccessNode>;
    /// PNG of one display, already rotated as displayed. Returns (png, pixel width, pixel height).
    fn capture(&self, display: &str) -> Result<(Vec<u8>, u32, u32)>;
    /// Start reading displays from a live stream (a portal ScreenCast) for a recording. Returns
    /// whether `stream_pixels` will serve frames; when false the recorder uses `capture`.
    fn start_frame_stream(&self) -> bool {
        false
    }
    /// Stop the stream `start_frame_stream` started. Must not block on the compositor.
    fn stop_frame_stream(&self) {}
    /// The newest streamed frame of `display`: its sequence number (changes only when the
    /// compositor sent new pixels), its pixel size, and the RGBA pixels of `crop` (empty when
    /// `crop` is None). None: no stream frame for this display yet.
    fn stream_pixels(&self, _display: &str, _crop: Option<PixelRect>) -> Option<StreamPixels> {
        None
    }
    fn pointer_position(&self) -> Result<Option<(f64, f64)>> {
        Ok(None)
    }
    fn emit(&self, event: &InputEvent) -> Result<()>;
    /// Refuse an action this backend cannot deliver exactly (e.g. text with characters the
    /// compositor would silently drop). Called for every action of a batch before any of its
    /// events is sent, so a refused batch types nothing at all.
    fn preflight(&self, _action: &Action) -> Result<()> {
        Ok(())
    }
    /// Reason input must not be delivered right now (lock screen, an OS authentication prompt,
    /// a pointer lock). Checked before every action; `None` means clear.
    fn safety_interlock(&self) -> Option<String> {
        None
    }
    /// Drain session events. Called by the broker's supervisor loop.
    fn poll_events(&self) -> Vec<SessionEvent> {
        Vec::new()
    }
}
