//! Applications' accessibility trees over AT-SPI, the desktop's own assistive-technology bus.
//!
//! Every Linux backend shares this one: the compositor says which windows there are (KWin, GNOME
//! Shell, Hyprland), AT-SPI says what is inside them. The two know nothing of each other, so a
//! window is matched to an accessible frame by its title, then by application and size; when
//! several frames would fit, the call is refused rather than guessed.
//!
//! The bus speaks plain D-Bus (`org.a11y.atspi.*`), so there is no library to link. A handle is
//! `<bus name>|<object path>`. Toolkits may reuse a path for a new element, so using a handle
//! always walks its parents up to the window first; the broker then compares role and name.
//!
//! [`AccessibilityAdapter`] is the same thing as a whole desktop: windows come from the bus too,
//! and there is no pointer, keyboard or capture. It suits containers and CI under Xvfb.

use adl_broker::{Adapter, InputEvent, UiBackend};
use adl_schema::*;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use zbus::blocking::{connection::Builder, Connection};
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type, Value};

const ACC: &str = "org.a11y.atspi.Accessible";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const CALL_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_TEXT: i32 = 4096;
const MAX_CHILDREN: usize = 300;
const MAX_PARENTS: usize = 80;
const WORKERS: usize = 8;
/// Extents relative to the window; screen positions mean nothing on Wayland.
const COORD_WINDOW: u32 = 1;

type Wire = (String, OwnedObjectPath);

/// One accessible object.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Obj {
    bus: String,
    path: String,
}

impl Obj {
    fn from(w: Wire) -> Option<Self> {
        let path = w.1.as_str().to_string();
        (!w.0.is_empty() && path != "/org/a11y/atspi/null").then_some(Self { bus: w.0, path })
    }
    fn handle(&self) -> String {
        format!("{}|{}", self.bus, self.path)
    }
    fn parse(h: &str) -> Result<Self> {
        let (bus, path) = h.split_once('|').ok_or_else(|| AdlError::stale("not an accessible element"))?;
        Ok(Self { bus: bus.into(), path: path.into() })
    }
}

fn is_timeout(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut) || matches!(e, zbus::Error::MethodError(n, ..) if n.as_str() == "org.freedesktop.DBus.Error.NoReply")
}

/// A failed read of an element: gone, or its application is not answering.
fn gone(e: zbus::Error) -> AdlError {
    if is_timeout(&e) {
        return AdlError::new(ErrorCode::Busy, "the application is not answering accessibility requests; wait and look again");
    }
    AdlError::stale("the element is gone")
}

/// AT-SPI state numbers (public enum, stable since 2.0).
mod st {
    pub const ACTIVE: u32 = 1;
    pub const BUSY: u32 = 3;
    pub const CHECKED: u32 = 4;
    pub const COLLAPSED: u32 = 5;
    pub const EDITABLE: u32 = 7;
    pub const ENABLED: u32 = 8;
    pub const EXPANDABLE: u32 = 9;
    pub const EXPANDED: u32 = 10;
    pub const FOCUSED: u32 = 12;
    pub const MODAL: u32 = 16;
    pub const PRESSED: u32 = 20;
    pub const SELECTED: u32 = 23;
    pub const SENSITIVE: u32 = 24;
    pub const SHOWING: u32 = 25;
    pub const VISIBLE: u32 = 30;
    pub const INDETERMINATE: u32 = 32;
    pub const REQUIRED: u32 = 33;
    pub const INVALID_ENTRY: u32 = 36;
    pub const DEFAULT: u32 = 39;
    pub const READ_ONLY: u32 = 43;
}

/// Is this direct child of an application a window? Toolkits disagree on what to call one (Qt says
/// "filler" for a plain `QWidget` and has its own word for a message box), so go by what is not:
/// the menus and tips that also float at the top.
fn is_window(role: &str) -> bool {
    !role.is_empty() && !["menu", "popup", "tool tip", "tooltip", "notification", "list", "combo", "unknown", "invalid"].iter().any(|w| role.contains(w))
}

/// AT-SPI's role number for a password field.
const PASSWORD_TEXT: u32 = 40;

/// Qt 6.4 and older do not say a field is a password: it reads back empty, or as mask characters,
/// while admitting to a length. Anything else that hides its text that way deserves the same care.
fn masked(text: &str, length: i32) -> bool {
    length > 0 && (text.is_empty() || text.chars().all(|c| matches!(c, '*' | '\u{2022}' | '\u{25cf}' | '\u{2b24}')))
}

/// The states worth telling an agent.
fn states(bits: u64, role: &str) -> Vec<String> {
    let on = |n: u32| bits >> n & 1 == 1;
    let mut v = vec![];
    for (n, name) in [
        (st::ACTIVE, "active"), (st::BUSY, "busy"), (st::CHECKED, "checked"), (st::EXPANDED, "expanded"), (st::FOCUSED, "focused"), (st::MODAL, "modal"), (st::PRESSED, "pressed"), (st::SELECTED, "selected"),
        (st::INDETERMINATE, "mixed"), (st::REQUIRED, "required"), (st::INVALID_ENTRY, "invalid"), (st::DEFAULT, "default"), (st::EDITABLE, "editable"), (st::READ_ONLY, "readonly"),
    ] {
        if on(n) {
            v.push(name.to_string());
        }
    }
    if on(st::COLLAPSED) || (on(st::EXPANDABLE) && !on(st::EXPANDED)) {
        v.push("collapsed".into());
    }
    // Plain text is often neither enabled nor sensitive; that says nothing.
    if !on(st::ENABLED) && !on(st::SENSITIVE) && interactive_role(&portable_role(role)) {
        v.push("disabled".into());
    }
    if !on(st::SHOWING) {
        v.push("offscreen".into());
    }
    if role == "password text" {
        v.push("protected".into());
    }
    v
}

struct Raw {
    node: AccessNode,
    children: Vec<Obj>,
    /// Some children were left out.
    cut: bool,
    visible: bool,
}

/// Where a window's frame is, to turn window-relative extents into desktop ones.
#[derive(Clone, Copy)]
struct Origin {
    x: f64,
    y: f64,
}

#[derive(Default)]
pub struct AtSpi {
    conn: Mutex<Option<Connection>>,
}

/// The process-wide client.
pub fn shared() -> &'static AtSpi {
    static S: OnceLock<AtSpi> = OnceLock::new();
    S.get_or_init(AtSpi::default)
}

impl AtSpi {
    fn conn(&self) -> Result<Connection> {
        let mut g = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = &*g {
            // A restarted bus leaves a dead connection behind.
            if c.call_method(Some("org.freedesktop.DBus"), "/", Some("org.freedesktop.DBus.Peer"), "Ping", &()).is_ok() {
                return Ok(c.clone());
            }
            *g = None;
        }
        let no = |e: zbus::Error| AdlError::unsupported(format!("no accessibility bus in this session ({e}); install at-spi2-core"));
        let session = Connection::session().map_err(no)?;
        let m = session.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.a11y.Bus"), "GetAddress", &()).map_err(no)?;
        let addr: String = m.body().deserialize().map_err(no)?;
        // Qt and GTK applications only publish their trees while something asks for them.
        let _ = session.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.freedesktop.DBus.Properties"), "Set", &("org.a11y.Status", "IsEnabled", Value::from(true)));
        let c = Builder::address(addr.as_str()).and_then(|b| b.method_timeout(CALL_TIMEOUT).build()).map_err(no)?;
        *g = Some(c.clone());
        Ok(c)
    }

    /// Is there an accessibility bus at all? Also switches applications' trees on.
    pub fn available(&self) -> Result<()> {
        self.conn().map(|_| ())
    }

    pub fn capability(&self) -> CapabilityReport {
        let (availability, reason) = match self.available() {
            Ok(()) => (Availability::Available, "AT-SPI; what an application publishes depends on its toolkit (Chromium and Electron need --force-renderer-accessibility)".to_string()),
            Err(e) => (Availability::Unsupported, e.message),
        };
        CapabilityReport { capability: Capability::Accessibility, availability, backend: "linux-atspi".into(), reason, features: ["ui_snapshot", "ui_act"].iter().map(|s| s.to_string()).collect() }
    }

    fn call<B: serde::Serialize + DynamicType>(c: &Connection, o: &Obj, iface: &str, method: &str, body: &B) -> zbus::Result<zbus::Message> {
        c.call_method(Some(o.bus.as_str()), o.path.as_str(), Some(iface), method, body)
    }

    fn get<T: serde::de::DeserializeOwned + Type, B: serde::Serialize + DynamicType>(c: &Connection, o: &Obj, iface: &str, method: &str, body: &B) -> zbus::Result<T> {
        Self::call(c, o, iface, method, body)?.body().deserialize::<T>()
    }

    fn prop<T: TryFrom<OwnedValue>>(c: &Connection, o: &Obj, iface: &str, name: &str) -> zbus::Result<T> {
        let v: OwnedValue = Self::get(c, o, "org.freedesktop.DBus.Properties", "Get", &(iface, name))?;
        T::try_from(v).map_err(|_| zbus::Error::Failure(format!("{name} has another type")))
    }

    fn name(c: &Connection, o: &Obj) -> String {
        Self::prop::<String>(c, o, ACC, "Name").unwrap_or_default()
    }

    fn role(c: &Connection, o: &Obj) -> zbus::Result<String> {
        Self::get(c, o, ACC, "GetRoleName", &())
    }

    fn children(c: &Connection, o: &Obj) -> Vec<Obj> {
        Self::get::<Vec<Wire>, _>(c, o, ACC, "GetChildren", &()).unwrap_or_default().into_iter().filter_map(Obj::from).collect()
    }

    fn extents(c: &Connection, o: &Obj, coord: u32) -> Option<Rect> {
        let (x, y, w, h): (i32, i32, i32, i32) = Self::get(c, o, "org.a11y.atspi.Component", "GetExtents", &(coord,)).ok()?;
        (w > 0 && h > 0 && x > i32::MIN && y > i32::MIN).then(|| Rect { x: x as f64, y: y as f64, width: w as f64, height: h as f64 })
    }

    fn actions(c: &Connection, o: &Obj) -> Vec<String> {
        Self::get::<Vec<(String, String, String)>, _>(c, o, "org.a11y.atspi.Action", "GetActions", &()).unwrap_or_default().into_iter().map(|a| a.0).collect()
    }

    /// Everything about one object but its children's contents.
    fn read(c: &Connection, o: &Obj, origin: Option<Origin>, with_children: bool) -> zbus::Result<Raw> {
        let mut role = Self::role(c, o)?;
        let name = Self::name(c, o);
        let bits: Vec<u32> = Self::get(c, o, ACC, "GetState", &())?;
        let bits = bits.first().copied().unwrap_or(0) as u64 | (bits.get(1).copied().unwrap_or(0) as u64) << 32;
        let ifaces: Vec<String> = Self::get(c, o, ACC, "GetInterfaces", &()).unwrap_or_default();
        let has = |i: &str| ifaces.iter().any(|x| x.rsplit('.').next() == Some(i));
        let editable = bits >> st::EDITABLE & 1 == 1;
        if editable && has("Text") && role != "password text" {
            let length = Self::prop::<i32>(c, o, "org.a11y.atspi.Text", "CharacterCount").unwrap_or(0);
            let text = Self::get::<String, _>(c, o, "org.a11y.atspi.Text", "GetText", &(0i32, -1i32)).unwrap_or_default();
            // Qt's name for a password field is "text"; its role number is the honest one.
            let secret = Self::get::<u32, _>(c, o, ACC, "GetRole", &()).is_ok_and(|n| n == PASSWORD_TEXT);
            if secret || masked(&text, length) {
                role = "password text".into();
            } else if role == "text" {
                // GTK 3 and Qt call a field you can type in just "text".
                role = "entry".into();
            }
        }
        let states = states(bits, &role);
        let mut value = None;
        let kind = portable_role(&role);
        if role != "password text" {
            if has("Value") && matches!(kind.as_str(), "slider" | "spinbutton" | "progressbar" | "scrollbar") {
                value = Self::prop::<f64>(c, o, "org.a11y.atspi.Value", "CurrentValue").ok().map(|v| v.to_string());
            } else if has("Text") && kind != "button" {
                value = Self::get::<String, _>(c, o, "org.a11y.atspi.Text", "GetText", &(0i32, -1i32)).ok().map(|t| t.chars().take(MAX_TEXT as usize).collect::<String>()).filter(|t| !t.is_empty() && *t != name);
                // An emptied field reads as empty, not as unknown.
                if value.is_none() && states.iter().any(|s| s == "editable") && name.is_empty() {
                    value = Some(String::new());
                }
            }
        }
        let bounds = if has("Component") { origin.and_then(|p| Self::extents(c, o, COORD_WINDOW).map(|r| Rect { x: r.x + p.x, y: r.y + p.y, ..r })) } else { None };
        let actions = if has("Action") { Self::actions(c, o) } else { vec![] };
        let visible = bits >> st::VISIBLE & 1 == 1 || bits >> st::SHOWING & 1 == 1;
        let mut children = if with_children { Self::children(c, o) } else { vec![] };
        let cut = children.len() > MAX_CHILDREN;
        children.truncate(MAX_CHILDREN);
        Ok(Raw { node: AccessNode { handle: o.handle(), role, name, value, bounds, actions, states, children: vec![], native_id: None }, children, cut, visible })
    }

    /// Run `f` over `items` on a few threads, keeping order. Each call is a round trip to some
    /// application, so waiting in parallel is most of the speed there is.
    fn par<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
        if items.len() < 2 {
            return items.iter().map(f).collect();
        }
        let size = items.len().div_ceil(WORKERS);
        std::thread::scope(|s| {
            let hs: Vec<_> = items.chunks(size).map(|c| s.spawn(|| c.iter().map(&f).collect::<Vec<_>>())).collect();
            hs.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
        })
    }

    /// Every top-level object of every application: (object, role, name, application name).
    fn toplevels(c: &Connection) -> Vec<(Obj, String, String, String)> {
        let registry = Obj { bus: "org.a11y.atspi.Registry".into(), path: ROOT.into() };
        let apps = Self::children(c, &registry);
        Self::par(&apps, |a| {
            let app = Self::name(c, a);
            Self::children(c, a).into_iter().map(|o| (Self::role(c, &o).unwrap_or_default(), Self::name(c, &o), o)).map(|(r, n, o)| (o, r, n, app.clone())).collect::<Vec<_>>()
        })
        .into_iter()
        .flatten()
        .collect()
    }

    /// The accessible frame of a window.
    fn frame(c: &Connection, w: &WindowInfo) -> Result<Obj> {
        if let Some(h) = w.id.strip_prefix("atspi:") {
            return Obj::parse(h);
        }
        let mut hits: Vec<_> = Self::toplevels(c).into_iter().filter(|(_, role, ..)| is_window(role)).collect();
        // KWin numbers windows that share a title: "Untitled <2>".
        let title = w.title.rsplit_once(" <").filter(|(_, n)| n.ends_with('>') && n[..n.len() - 1].parse::<u32>().is_ok()).map_or(w.title.as_str(), |(t, _)| t);
        let last = w.app_id.rsplit('.').next().unwrap_or("").to_lowercase();
        let same_app = |app: &str| {
            let a = app.to_lowercase();
            !a.is_empty() && !last.is_empty() && (a.contains(&last) || last.contains(a.rsplit('.').next().unwrap_or(&a)))
        };
        if hits.iter().any(|h| h.2 == title) {
            hits.retain(|h| h.2 == title);
        } else {
            hits.retain(|h| same_app(&h.3));
        }
        if hits.len() > 1 && hits.iter().any(|h| same_app(&h.3)) {
            hits.retain(|h| same_app(&h.3));
        }
        if hits.len() > 1 && let Some(b) = w.bounds {
            let fits = |o: &Obj| Self::extents(c, o, COORD_WINDOW).is_some_and(|r| (r.width - b.width).abs() < 4.0 && (r.height - b.height).abs() < 64.0);
            let keep: Vec<bool> = hits.iter().map(|h| fits(&h.0)).collect();
            if keep.iter().any(|k| *k) {
                let mut k = keep.into_iter();
                hits.retain(|_| k.next().unwrap_or(false));
            }
        }
        match hits.len() {
            1 => Ok(hits.remove(0).0),
            0 => Err(AdlError::unsupported(format!("{} publishes no accessibility tree for this window; use desktop_screenshot and the mouse and keyboard tools", w.app_id))),
            n => Err(AdlError::unsupported(format!("{n} windows of {} look the same to the accessibility bus; close or rename one, or use desktop_screenshot", w.app_id))),
        }
    }

    /// Window-relative extents start at the frame the toolkit drew; the compositor's box may add
    /// a title bar on top (then the two bottoms line up) or leave out a shadow (then the centres do).
    fn origin(c: &Connection, frame: &Obj, w: &WindowInfo) -> Option<Origin> {
        let (b, f) = (w.bounds?, Self::extents(c, frame, COORD_WINDOW)?);
        let dy = if b.height > f.height { b.height - f.height } else { (b.height - f.height) / 2.0 };
        Some(Origin { x: b.x + (b.width - f.width) / 2.0 - f.x, y: b.y + dy - f.y })
    }

    /// Open menus and pop-ups of the window's application. They are top-level objects of their
    /// own, but to a person they are part of the window.
    fn popups(c: &Connection, frame: &Obj) -> Vec<Obj> {
        let app = Obj { bus: frame.bus.clone(), path: ROOT.into() };
        Self::children(c, &app).into_iter().filter(|o| o != frame && Self::is_popup(c, o)).collect()
    }

    fn is_popup(c: &Connection, o: &Obj) -> bool {
        Self::role(c, o).is_ok_and(|r| matches!(r.as_str(), "window" | "popup menu" | "menu" | "tool tip" | "list" | "list box"))
    }

    /// `o` is inside `frame`, or inside a pop-up of the same application.
    fn belongs(c: &Connection, o: &Obj, frame: &Obj) -> Result<()> {
        let mut at = o.clone();
        for _ in 0..MAX_PARENTS {
            if at == *frame {
                return Ok(());
            }
            let parent: (String, OwnedObjectPath) = Self::prop::<OwnedValue>(c, &at, ACC, "Parent").and_then(|v| <(String, OwnedObjectPath)>::try_from(v).map_err(|e| zbus::Error::Variant(e.into()))).map_err(gone)?;
            match Obj::from(parent) {
                Some(p) if p.path != ROOT && p != at => at = p,
                _ if at.bus == frame.bus && Self::is_popup(c, &at) => return Ok(()),
                _ => break,
            }
        }
        Err(AdlError::stale("the element is not in that window any more"))
    }

    fn assemble(o: &Obj, raws: &mut HashMap<Obj, Raw>) -> Option<AccessNode> {
        let r = raws.remove(o)?;
        let mut n = r.node;
        n.children = r.children.iter().filter_map(|k| Self::assemble(k, raws)).collect();
        Some(n)
    }

    fn resolve(&self, w: &WindowInfo, handle: &str) -> Result<(Connection, Obj, Obj)> {
        let c = self.conn()?;
        let o = Obj::parse(handle)?;
        let f = Self::frame(&c, w)?;
        if o.bus != f.bus {
            return Err(AdlError::stale("the element is not in that window any more"));
        }
        Self::belongs(&c, &o, &f)?;
        Ok((c, o, f))
    }

    /// Do the first action whose name is in `wanted` (or the only one there is).
    fn do_action(c: &Connection, o: &Obj, wanted: &[&str]) -> Result<bool> {
        let names: Vec<String> = Self::actions(c, o).iter().map(|a| a.to_lowercase()).collect();
        let Some(i) = wanted.iter().find_map(|w| names.iter().position(|n| n == w)).or((names.len() == 1 && names[0] != "setfocus" && names[0] != "showmenu").then_some(0)) else { return Ok(false) };
        Self::said(Self::get::<bool, _>(c, o, "org.a11y.atspi.Action", "DoAction", &(i as i32,)))
    }

    fn said(r: zbus::Result<bool>) -> Result<bool> {
        match r {
            Ok(true) => Ok(true),
            Ok(false) => Err(AdlError::unsupported("the application refused to do that to this element")),
            Err(e) if is_timeout(&e) => Err(AdlError::new(ErrorCode::OutcomeUnknown, "the application took the request but did not answer; look before repeating it")),
            Err(zbus::Error::MethodError(n, ..)) if n.as_str().ends_with("UnknownObject") => Err(AdlError::stale("the element is gone")),
            Err(e) => Err(AdlError::unsupported(format!("the application cannot do that to this element ({e})"))),
        }
    }
}

impl UiBackend for AtSpi {
    fn tree(&self, w: &WindowInfo, root: Option<&str>, lim: &UiLimits) -> Result<(AccessNode, bool)> {
        let end = Instant::now() + Duration::from_millis(lim.timeout_ms);
        let (c, start, frame) = match root {
            Some(h) => self.resolve(w, h)?,
            None => {
                let c = self.conn()?;
                let f = Self::frame(&c, w)?;
                (c, f.clone(), f)
            }
        };
        let origin = Self::origin(&c, &frame, w);
        let mut raws: HashMap<Obj, Raw> = HashMap::new();
        let mut level = vec![start.clone()];
        let mut complete = true;
        for depth in 0.. {
            if level.is_empty() {
                break;
            }
            if depth >= lim.max_depth || Instant::now() > end || raws.len() >= lim.max_nodes {
                complete = false;
                break;
            }
            if raws.len() + level.len() > lim.max_nodes {
                level.truncate(lim.max_nodes - raws.len());
                complete = false;
            }
            let read = Self::par(&level, |o| (Instant::now() < end).then(|| Self::read(&c, o, origin, true)));
            let mut next = vec![];
            for (o, r) in level.drain(..).zip(read) {
                match r {
                    None => complete = false,
                    Some(Err(e)) if o == start => return Err(gone(e)),
                    // It went away between being listed and being read.
                    Some(Err(e)) => complete &= !is_timeout(&e),
                    Some(Ok(mut r)) => {
                        if !r.visible && o != start {
                            continue;
                        }
                        if o == start && root.is_none() {
                            r.children.extend(Self::popups(&c, &frame));
                        }
                        complete &= !r.cut;
                        r.children.retain(|k| !raws.contains_key(k) && *k != o);
                        next.extend(r.children.iter().cloned());
                        raws.insert(o, r);
                    }
                }
            }
            level = next;
        }
        let t = Self::assemble(&start, &mut raws).ok_or_else(|| AdlError::stale("the window is gone"))?;
        Ok((t, complete))
    }

    fn node(&self, w: &WindowInfo, handle: &str) -> Result<AccessNode> {
        let (c, o, f) = self.resolve(w, handle)?;
        Ok(Self::read(&c, &o, Self::origin(&c, &f, w), false).map_err(gone)?.node)
    }

    fn act(&self, w: &WindowInfo, handle: &str, op: &UiOp) -> Result<()> {
        let (c, o, _) = self.resolve(w, handle)?;
        let cannot = |hint: &str| Err(AdlError::unsupported(format!("this element offers no way to {} it through accessibility{hint}", op.name().replace('_', " "))));
        let pointer = "; ui_act pointer_click uses the real mouse instead";
        let acted = |names: &[&str], hint: &str| match Self::do_action(&c, &o, names) {
            Ok(true) => Ok(()),
            Ok(false) => cannot(hint),
            Err(e) => Err(e),
        };
        match op {
            UiOp::Press => acted(&["click", "press", "activate", "invoke", "jump", "open", "toggle", "check", "uncheck", "showmenu"], pointer),
            UiOp::Toggle => acted(&["toggle", "check", "uncheck", "click", "press", "activate"], pointer),
            UiOp::Expand | UiOp::Collapse => acted(&[if *op == UiOp::Expand { "expand" } else { "collapse" }, "expand or contract", "toggle", "showmenu", "press", "click", "activate", "menu"], pointer),
            UiOp::Focus => match Self::get::<bool, _>(&c, &o, "org.a11y.atspi.Component", "GrabFocus", &()) {
                Ok(true) => Ok(()),
                _ => acted(&["setfocus", "focus"], pointer),
            },
            UiOp::SetText { text } => {
                let ifaces: Vec<String> = Self::get(&c, &o, ACC, "GetInterfaces", &()).map_err(gone)?;
                if !ifaces.iter().any(|i| i.ends_with(".EditableText")) {
                    return cannot("; ui_act type uses the real keyboard instead");
                }
                Self::said(Self::get(&c, &o, "org.a11y.atspi.EditableText", "SetTextContents", &(text.as_str(),))).map(|_| ())
            }
            UiOp::SetValue { value } => Self::call(&c, &o, "org.freedesktop.DBus.Properties", "Set", &("org.a11y.atspi.Value", "CurrentValue", Value::from(*value))).map(|_| ()).or_else(|_| cannot("")),
            UiOp::Select => {
                let parent = Self::prop::<OwnedValue>(&c, &o, ACC, "Parent").ok().and_then(|v| <(String, OwnedObjectPath)>::try_from(v).ok()).and_then(Obj::from);
                let i: i32 = Self::get(&c, &o, ACC, "GetIndexInParent", &()).map_err(gone)?;
                if let Some(p) = parent
                    && Self::get::<bool, _>(&c, &p, "org.a11y.atspi.Selection", "SelectChild", &(i,)).is_ok_and(|ok| ok)
                {
                    return Ok(());
                }
                acted(&["select", "toggle", "click", "press", "activate"], pointer)
            }
            UiOp::ScrollTo => Self::said(Self::get(&c, &o, "org.a11y.atspi.Component", "ScrollTo", &(6u32,))).map(|_| ()),
        }
    }
}

/// A desktop that is only its accessibility bus: read and act on elements, start applications,
/// nothing else. No pointer, no keys, no capture, no window manager needed.
pub struct AccessibilityAdapter;

impl AccessibilityAdapter {
    pub fn new() -> Result<Self> {
        shared().available()?;
        Ok(Self)
    }
}

const BACKEND: &str = "linux-accessibility";

impl Adapter for AccessibilityAdapter {
    fn ui(&self) -> Option<&dyn UiBackend> {
        Some(shared())
    }

    fn name(&self) -> String {
        BACKEND.into()
    }

    fn capabilities(&self) -> Vec<CapabilityReport> {
        let rep = |capability, availability, reason: &str| CapabilityReport { capability, availability, backend: BACKEND.into(), reason: reason.into(), features: BTreeSet::new() };
        let no = "the accessibility-only backend does not do this";
        let mut v = vec![rep(Capability::Windows, Availability::Available, "from the accessibility bus; windows cannot be moved or stacked"), shared().capability()];
        for c in [Capability::Pointer, Capability::Keyboard, Capability::ScreenCapture, Capability::Browser, Capability::Files, Capability::Email, Capability::Calendar] {
            v.push(rep(c, Availability::Unsupported, no));
        }
        v.extend(crate::session::clipboard_capabilities());
        v
    }

    fn begin(&self) -> Result<()> {
        shared().available()
    }

    fn end(&self) {}

    fn layout(&self) -> Result<Layout> {
        let logical = Rect { x: 0.0, y: 0.0, width: 1920.0, height: 1080.0 };
        Ok(Layout { generation: 1, displays: vec![DisplayInfo { id: "accessibility".into(), name: "Accessibility only".into(), logical, scale: 1.0, rotation: Rotation::Normal, primary: true }] })
    }

    fn windows(&self) -> Result<Vec<WindowInfo>> {
        let c = shared().conn()?;
        let tops: Vec<_> = AtSpi::toplevels(&c).into_iter().filter(|(_, role, ..)| is_window(role)).collect();
        Ok(AtSpi::par(&tops, |(o, _, name, app)| {
            let bits: Vec<u32> = AtSpi::get(&c, o, ACC, "GetState", &()).unwrap_or_default();
            let on = |n: u32| bits.get(n as usize / 32).is_some_and(|b| b >> (n % 32) & 1 == 1);
            (on(st::SHOWING) || on(st::VISIBLE)).then(|| WindowInfo { id: format!("atspi:{}", o.handle()), app_id: app.clone(), title: name.clone(), bounds: AtSpi::extents(&c, o, 0), display: Some("accessibility".into()), focused: on(st::ACTIVE) })
        })
        .into_iter()
        .flatten()
        .collect())
    }

    fn window_at(&self, _x: f64, _y: f64) -> Result<Option<WindowInfo>> {
        Ok(None)
    }

    fn inspect(&self, window: &str) -> Result<AccessNode> {
        let w = self.windows()?.into_iter().find(|w| w.id == window).ok_or_else(|| AdlError::not_found(format!("no window {window}")))?;
        Ok(shared().tree(&w, None, &UiLimits::default())?.0)
    }

    fn capture(&self, _display: &str) -> Result<(Vec<u8>, u32, u32)> {
        Err(AdlError::unsupported("the accessibility-only backend takes no screenshots"))
    }

    fn emit(&self, _event: &InputEvent) -> Result<()> {
        Err(AdlError::unsupported("the accessibility-only backend has no pointer or keyboard; use ui_click, ui_fill and ui_act"))
    }

    fn preflight(&self, _action: &Action) -> Result<()> {
        self.emit(&InputEvent::MotionRelative { dx: 0.0, dy: 0.0 })
    }

    fn apps(&self) -> Result<Vec<AppInfo>> {
        crate::session::apps()
    }

    fn launch(&self, app: &AppInfo) -> Result<()> {
        crate::session::launch(app)
    }

    fn clipboard_read(&self) -> Result<String> {
        crate::session::clipboard_read()
    }

    fn clipboard_write(&self, text: &str) -> Result<()> {
        crate::session::clipboard_write(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_say_what_an_agent_needs() {
        let bits = |v: &[u32]| v.iter().fold(0u64, |a, n| a | 1 << n);
        let on = bits(&[st::ENABLED, st::SENSITIVE, st::SHOWING, st::VISIBLE]);
        assert_eq!(states(on, "push button"), Vec::<String>::new());
        assert_eq!(states(on | bits(&[st::CHECKED]), "check box"), ["checked"]);
        assert_eq!(states(bits(&[st::SHOWING]), "push button"), ["disabled"]);
        assert_eq!(states(bits(&[st::SHOWING]), "label"), Vec::<String>::new());
        assert_eq!(states(on | bits(&[st::EXPANDABLE]), "tree item"), ["collapsed"]);
        assert_eq!(states(on | bits(&[st::EDITABLE]), "password text"), ["editable", "protected"]);
        assert_eq!(states(0, "panel"), ["offscreen"]);
    }

    #[test]
    fn a_plain_qt_widget_window_is_a_window() {
        assert!(["frame", "dialog", "filler", "panel", "alert", "message box"].into_iter().all(is_window));
        assert!(!["menu", "popup menu", "tool tip", "unknown", "list box", ""].into_iter().any(is_window));
    }

    #[test]
    fn a_field_that_hides_its_text_is_a_password() {
        assert!(masked("", 7) && masked("*******", 7) && masked("\u{25cf}\u{25cf}", 2));
        assert!(!masked("", 0) && !masked("hello", 5) && !masked("2 * 3", 5));
    }

    #[test]
    fn handles_round_trip() {
        let o = Obj { bus: ":1.42".into(), path: "/org/a11y/atspi/accessible/7".into() };
        assert_eq!(Obj::parse(&o.handle()).unwrap(), o);
        assert_eq!(Obj::parse("w-1/0.2").unwrap_err().code, ErrorCode::TargetStale);
    }

    #[test]
    fn parallel_reads_keep_their_order() {
        let v: Vec<usize> = (0..100).collect();
        assert_eq!(AtSpi::par(&v, |n| n * 2), v.iter().map(|n| n * 2).collect::<Vec<_>>());
    }
}
