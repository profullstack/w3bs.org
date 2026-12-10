//! Native applications by element, window and clipboard: what the browser channel is for web
//! pages, for everything else on the desktop.
//!
//! An agent reads a window as an outline whose lines carry short references (`@e12`), then acts
//! on a reference through the platform's accessibility API. No pixels, no coordinates, and the
//! window need not be on top.
//!
//! References belong to one agent and live in this broker until access is stopped. The same
//! element keeps its number from one look to the next, and a number is never given to another
//! element. A reference is only a claim: before anything is done with it the element behind it is
//! read again, and unless it is still that element (same window, platform identity, role and
//! name) the call fails with `target_stale`.
//!
//! Safety: looking needs the `accessibility` grant. Acting also needs `pointer` (or `keyboard`
//! for text), the task's input lease (so the drive prompt, human steps, recordings, emergency
//! stop and takeover all apply), passes the OS interlock, approvals and the action limit, and is
//! serialized with other input. Password fields are never read or filled, and the windows that
//! guard the desktop itself (permission portals, polkit, key rings, this layer's control app) are
//! neither read nor driven. Nothing falls back to the pointer by itself: pointer and key
//! operations on a reference have their own names and go through the ordinary input engine.
//! Audit keeps operations and application ids, never names, values or text.

use crate::broker::{Broker, Principal};
use adl_schema::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

const MAX_LINES: usize = 400;
const MAX_LABEL: usize = 120;
const MAX_REFS: usize = 20_000;
const MAX_CLIPBOARD_CHARS: usize = 60_000;
/// How long an application gets to react before the element is read back.
const SETTLE: Duration = Duration::from_millis(150);

/// Windows that ask the person something on behalf of the system.
const GUARDED_APPS: &[&str] = &[
    "polkit", "xdg-desktop-portal", "org.freedesktop.impl.portal", "kscreenlocker", "hyprlock", "swaylock", "gcr-prompter", "org.gnome.keyring", "pinentry",
    "ksecretd", "kwalletd", "org.kde.kwalletd", "ssh-askpass", "ksshaskpass", "w3bs-desktop", "securityagent", "coreauth", "useraccountcontrol", "consent.exe", "credentialuibroker",
];
/// The control app's window title (it runs in an ordinary browser).
const CONTROL_TITLE: &str = "Desktop Control";

type Identity = (String, String, Option<String>, String, String);

#[derive(Clone)]
struct Known {
    window: String,
    handle: String,
    native_id: Option<String>,
    role: String,
    name: String,
}

#[derive(Default)]
struct AgentRefs {
    next: u32,
    ids: HashMap<Identity, u32>,
    known: BTreeMap<u32, Known>,
}

impl AgentRefs {
    fn give(&mut self, window: &str, n: &AccessNode, role: &str) -> u32 {
        let key = (window.to_string(), n.handle.clone(), n.native_id.clone(), role.to_string(), n.name.clone());
        if let Some(id) = self.ids.get(&key) {
            return *id;
        }
        if self.known.len() >= MAX_REFS {
            // Oldest half out; their numbers stay retired.
            let cut = *self.known.keys().nth(MAX_REFS / 2).unwrap();
            self.known = self.known.split_off(&cut);
            self.ids.retain(|_, id| *id >= cut);
        }
        self.next += 1;
        self.known.insert(self.next, Known { window: window.into(), handle: n.handle.clone(), native_id: n.native_id.clone(), role: role.into(), name: n.name.clone() });
        self.ids.insert(key, self.next);
        self.next
    }
}

#[derive(Default)]
pub(crate) struct UiInner {
    agents: HashMap<String, AgentRefs>,
}

impl UiInner {
    /// Access was stopped: nothing seen before it may be acted on after it. Numbers stay retired.
    pub(crate) fn forget(&mut self) {
        for a in self.agents.values_mut() {
            a.ids.clear();
            a.known.clear();
        }
    }
}

fn has(n: &AccessNode, state: &str) -> bool {
    n.states.iter().any(|s| s == state)
}

/// Whatever an adapter reports, a password's value goes no further than this.
pub(crate) fn redact(n: &mut AccessNode) {
    if has(n, "protected") {
        n.value = None;
        n.children.clear();
    }
    n.children.iter_mut().for_each(redact);
}

fn clean(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max { s } else { format!("{}…", s.chars().take(max).collect::<String>()) }
}

/// Something an agent could act on.
fn actionable(n: &AccessNode, role: &str) -> bool {
    interactive_role(role) || has(n, "editable") || (role != "window" && n.actions.iter().any(|a| matches!(a.to_lowercase().as_str(), "press" | "click" | "invoke" | "activate" | "toggle" | "open" | "jump")))
}

/// Containers worth a reference, so an agent can read just that part.
fn drillable(role: &str) -> bool {
    matches!(role, "window" | "dialog" | "menu" | "menubar" | "table" | "tree" | "list" | "tablist" | "toolbar" | "document" | "scrollarea")
}

fn plain(n: &AccessNode, role: &str) -> bool {
    matches!(role, "group" | "scrollarea" | "separator" | "label" | "image") && n.name.trim().is_empty() && n.value.as_deref().unwrap_or("").trim().is_empty()
}

fn guarded(w: &WindowInfo) -> bool {
    let id = w.app_id.to_lowercase();
    GUARDED_APPS.iter().any(|g| id.contains(g)) || w.title == CONTROL_TITLE || w.title.starts_with(&format!("{CONTROL_TITLE} "))
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct UiScope {
    /// A window id.
    pub window: Option<String>,
    /// Or an application id or window title, when that leaves one window.
    pub app: Option<String>,
    /// Or just the part under this reference.
    pub root: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct UiLook {
    #[serde(flatten)]
    pub scope: UiScope,
    /// Only what can be acted on.
    pub interactive: bool,
    pub depth: Option<usize>,
    pub max_lines: Option<usize>,
    pub bounds: bool,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct UiFind {
    #[serde(flatten)]
    pub scope: UiScope,
    #[serde(flatten)]
    pub selector: Selector,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct UiWait {
    #[serde(flatten)]
    pub scope: UiScope,
    #[serde(flatten)]
    pub selector: Selector,
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    /// Wait until it is no longer there (or no longer so).
    pub gone: bool,
    /// Wait for a window whose title contains this.
    pub window_title: Option<String>,
    pub timeout_ms: Option<u64>,
}

struct Line<'a> {
    depth: usize,
    node: &'a AccessNode,
    role: String,
    actionable: bool,
}

/// The tree as the lines an agent reads, in document order.
fn lines<'a>(root: &'a AccessNode, look: &UiLook) -> Vec<Line<'a>> {
    let mut out = vec![];
    let max_depth = look.depth.unwrap_or(usize::MAX);
    let mut stack: Vec<(&AccessNode, usize, &str)> = vec![(root, 0, "")];
    while let Some((n, depth, parent)) = stack.pop() {
        let role = portable_role(&n.role);
        let act = actionable(n, &role);
        let echo = role == "label" && n.name == parent;
        let fold = !std::ptr::eq(n, root) && ((plain(n, &role) && !act) || echo || (look.interactive && !act && !(drillable(&role) && !n.name.is_empty())));
        let mut below = depth;
        if !fold {
            out.push(Line { depth, node: n, role, actionable: act });
            below += 1;
        }
        if below <= max_depth {
            for c in n.children.iter().rev() {
                stack.push((c, below, if fold { parent } else { &n.name }));
            }
        }
    }
    out
}

fn line_text(l: &Line, reference: Option<u32>, bounds: bool) -> String {
    let n = l.node;
    let mut s = "  ".repeat(l.depth.min(30));
    if let Some(r) = reference {
        s += &format!("@e{r} ");
    }
    s += &l.role;
    let name = clean(&n.name, MAX_LABEL);
    if !name.is_empty() {
        s += &format!(" {name:?}");
    }
    let value = n.value.as_deref().map(|v| clean(v, MAX_LABEL)).unwrap_or_default();
    if !value.is_empty() && value != name {
        s += &format!(" value={value:?}");
    }
    for st in &n.states {
        s += &format!(" {st}");
    }
    if bounds && let Some(b) = n.bounds {
        s += &format!(" [{:.0},{:.0} {:.0}x{:.0}]", b.x, b.y, b.width, b.height);
    }
    s
}

impl Broker {
    fn ui_backend(&self) -> Result<&dyn crate::adapter::UiBackend> {
        self.adapter.ui().ok_or_else(|| AdlError::unsupported("this backend cannot act on elements; use the mouse and keyboard tools"))
    }

    fn ui_refs<T>(&self, agent: &str, f: impl FnOnce(&mut AgentRefs) -> T) -> T {
        let mut g = self.ui.lock().unwrap_or_else(|e| e.into_inner());
        f(g.agents.entry(agent.to_string()).or_default())
    }

    /// May this agent see or drive this window?
    fn ui_allowed(&self, pol: &Policy, w: &WindowInfo) -> Result<()> {
        if !pol.allows_app(&w.app_id) {
            return Err(AdlError::denied(format!("{} is not in this agent's application grant", w.app_id)));
        }
        if guarded(w) {
            return Err(AdlError::denied("that window asks the person something on the system's behalf; agents neither read nor drive it. Call human_step instead"));
        }
        Ok(())
    }

    /// The one window a call is about.
    pub(crate) fn ui_window(&self, pol: &Policy, scope: &UiScope) -> Result<WindowInfo> {
        let all = self.adapter.windows()?;
        let w = if let Some(id) = &scope.window {
            all.into_iter().find(|w| &w.id == id).ok_or_else(|| AdlError::not_found(format!("no window {id}; list them with desktop_windows")))?
        } else if let Some(q) = &scope.app {
            let q = q.to_lowercase();
            let mine: Vec<_> = all.into_iter().filter(|w| pol.allows_app(&w.app_id)).collect();
            let mut hits: Vec<_> = mine.iter().filter(|w| w.app_id.to_lowercase() == q || w.title.to_lowercase() == q).cloned().collect();
            if hits.is_empty() {
                hits = mine.into_iter().filter(|w| w.app_id.to_lowercase().contains(&q) || w.title.to_lowercase().contains(&q)).collect();
            }
            if hits.len() > 1 && let Some(i) = hits.iter().position(|w| w.focused) {
                hits = vec![hits.swap_remove(i)];
            }
            match hits.len() {
                0 => return Err(AdlError::not_found(format!("no window of {q:?}; list them with desktop_windows"))),
                1 => hits.remove(0),
                n => {
                    let c: Vec<_> = hits.iter().take(10).map(|w| json!({"window": w.id, "app": w.app_id, "title": w.title})).collect();
                    return Err(AdlError::invalid(format!("{n} windows match {q:?}; pass one window id")).with_details(json!({"kind": "several_windows", "candidates": c})));
                }
            }
        } else {
            self.adapter.focused_window()?.ok_or_else(|| AdlError::not_found("no window has the focus; pass window or app"))?
        };
        self.ui_allowed(pol, &w)?;
        Ok(w)
    }

    fn ui_tree(&self, w: &WindowInfo, root: Option<&str>) -> Result<(AccessNode, bool)> {
        let (mut t, complete) = match (self.adapter.ui(), root) {
            (Some(ui), _) => ui.tree(w, root, &UiLimits::default())?,
            (None, None) => (self.adapter.inspect(&w.id)?, true),
            (None, Some(_)) => return self.ui_backend().map(|_| unreachable!()),
        };
        redact(&mut t);
        Ok((t, complete))
    }

    /// Read what a scope covers: the window, its tree, and whether all of it was read.
    fn ui_read(&self, p: &Principal, pol: &Policy, scope: &UiScope) -> Result<(WindowInfo, AccessNode, bool)> {
        if let Some(r) = &scope.root {
            let (w, k, _) = self.ui_resolve(p, pol, r)?;
            let (t, c) = self.ui_tree(&w, Some(&k.handle))?;
            return Ok((w, t, c));
        }
        let w = self.ui_window(pol, scope)?;
        let (t, c) = self.ui_tree(&w, None)?;
        Ok((w, t, c))
    }

    /// The live element behind a reference, or `target_stale`.
    fn ui_resolve(&self, p: &Principal, pol: &Policy, reference: &str) -> Result<(WindowInfo, Known, AccessNode)> {
        let id = parse_ref(reference)?;
        let stale = |why: String| AdlError::stale(format!("@e{id}: {why}; take a new ui_snapshot and use its references")).with_details(json!({"kind": "ref_stale", "ref": format!("@e{id}")}));
        let k = self.ui_refs(&p.agent, |r| r.known.get(&id).cloned()).ok_or_else(|| stale("no such reference (they are cleared whenever access is stopped)".into()))?;
        let w = self.adapter.windows()?.into_iter().find(|w| w.id == k.window).ok_or_else(|| stale("its window is gone".into()))?;
        self.ui_allowed(pol, &w)?;
        let mut n = self.ui_backend()?.node(&w, &k.handle).map_err(|e| if matches!(e.code, ErrorCode::TargetStale | ErrorCode::NotFound) { stale(e.message) } else { e })?;
        redact(&mut n);
        let role = portable_role(&n.role);
        if role != k.role || n.name != k.name || n.native_id != k.native_id {
            return Err(stale(format!("it was {} {:?} and that place now holds something else", k.role, clean(&k.name, 40))));
        }
        Ok((w, k, n))
    }

    fn ui_element(&self, p: &Principal, w: &WindowInfo, n: &AccessNode) -> UiElement {
        let role = portable_role(&n.role);
        let id = self.ui_refs(&p.agent, |r| r.give(&w.id, n, &role));
        UiElement { reference: format!("@e{id}"), window: w.id.clone(), role, name: n.name.clone(), value: n.value.clone(), states: n.states.clone(), actions: n.actions.clone(), bounds: n.bounds }
    }

    fn ui_gate(&self, p: &Principal) -> Result<(u64, Policy)> {
        let gen0 = self.require_enabled()?;
        Ok((gen0, self.require_cap(p, Capability::Accessibility)?))
    }

    pub fn ui_snapshot(&self, p: &Principal, look: &UiLook) -> Result<Value> {
        let (gen0, pol) = self.ui_gate(p)?;
        let (w, tree, read_all) = self.ui_read(p, &pol, &look.scope)?;
        self.still_valid(gen0)?;
        let ls = lines(&tree, look);
        let max = look.max_lines.unwrap_or(MAX_LINES).clamp(20, 4000);
        let mut text = String::new();
        let mut refs = 0;
        self.ui_refs(&p.agent, |known| {
            for l in ls.iter().take(max) {
                let id = (l.actionable || drillable(&l.role)).then(|| known.give(&w.id, l.node, &l.role));
                refs += id.is_some() as usize;
                text += &line_text(l, id, look.bounds);
                text.push('\n');
            }
        });
        if ls.len() > max {
            text += &format!("… {} more element(s); read one part with root, or use interactive, depth or ui_find\n", ls.len() - max);
        }
        self.audit.log("ui.snapshot", Some(&p.agent), None, "allowed", "completed", json!({"app": w.app_id, "elements": ls.len()}));
        Ok(json!({"window": w.id, "app": w.app_id, "title": w.title, "focused": w.focused, "complete": read_all && ls.len() <= max, "elements": ls.len(), "refs": refs, "snapshot": text}))
    }

    fn ui_matches(&self, p: &Principal, w: &WindowInfo, tree: &AccessNode, s: &Selector, limit: usize) -> (Vec<UiElement>, usize) {
        let mut found = vec![];
        let mut total = 0;
        let mut stack = vec![tree];
        while let Some(n) = stack.pop() {
            let value = n.value.as_deref();
            if s.matches(&portable_role(&n.role), &n.name, value, &n.states) {
                total += 1;
                if found.len() < limit {
                    found.push(self.ui_element(p, w, n));
                }
            }
            stack.extend(n.children.iter().rev());
        }
        (found, total)
    }

    pub fn ui_find(&self, p: &Principal, f: &UiFind) -> Result<Value> {
        if f.selector.is_empty() {
            return Err(AdlError::invalid("say what to find: role, name, text or state"));
        }
        let (gen0, pol) = self.ui_gate(p)?;
        let (w, tree, complete) = self.ui_read(p, &pol, &f.scope)?;
        self.still_valid(gen0)?;
        let (els, total) = self.ui_matches(p, &w, &tree, &f.selector, f.limit.unwrap_or(20).clamp(1, 200));
        self.audit.log("ui.find", Some(&p.agent), None, "allowed", "completed", json!({"app": w.app_id, "found": total}));
        Ok(json!({"window": w.id, "total": total, "complete": complete, "elements": els}))
    }

    pub fn ui_get(&self, p: &Principal, reference: &str) -> Result<UiElement> {
        let (gen0, pol) = self.ui_gate(p)?;
        let (w, _, n) = self.ui_resolve(p, &pol, reference)?;
        self.still_valid(gen0)?;
        Ok(self.ui_element(p, &w, &n))
    }

    /// Poll until something is so. Holds no lock while it waits, and ends the moment access does.
    pub fn ui_wait(&self, p: &Principal, q: &UiWait) -> Result<Value> {
        let (gen0, pol) = self.ui_gate(p)?;
        if q.window_title.is_none() && q.reference.is_none() && q.selector.is_empty() {
            return Err(AdlError::invalid("say what to wait for: role, name, text or state, a ref with a state, or window_title"));
        }
        if q.window_title.is_some() {
            self.require_cap(p, Capability::Windows)?;
        }
        let t0 = Instant::now();
        let limit = Duration::from_millis(q.timeout_ms.unwrap_or(10_000).min(60_000));
        loop {
            self.still_valid(gen0)?;
            let (there, what) = if let Some(t) = &q.window_title {
                let t = t.to_lowercase();
                let w = self.adapter.windows()?.into_iter().find(|w| pol.allows_app(&w.app_id) && w.title.to_lowercase().contains(&t));
                (w.is_some(), json!(w))
            } else if let Some(r) = &q.reference {
                match self.ui_resolve(p, &pol, r) {
                    Ok((w, _, n)) => {
                        let value = n.value.as_deref();
                        (q.selector.matches(&portable_role(&n.role), &n.name, value, &n.states), json!(self.ui_element(p, &w, &n)))
                    }
                    Err(e) if e.code == ErrorCode::TargetStale && q.gone => (false, Value::Null),
                    Err(e) => return Err(e),
                }
            } else {
                match self.ui_read(p, &pol, &q.scope) {
                    Ok((w, tree, complete)) => {
                        let (els, _) = self.ui_matches(p, &w, &tree, &q.selector, 1);
                        // An unfinished read cannot prove that something is gone.
                        (!els.is_empty() || (q.gone && !complete), json!(els.into_iter().next()))
                    }
                    // The window may be the thing that appears or goes.
                    Err(e) if matches!(e.code, ErrorCode::NotFound | ErrorCode::TargetStale) => (false, Value::Null),
                    Err(e) => return Err(e),
                }
            };
            self.still_valid(gen0)?;
            if there != q.gone {
                return Ok(json!({"met": true, "elapsed_ms": t0.elapsed().as_millis() as u64, "found": what}));
            }
            if t0.elapsed() >= limit {
                return Ok(json!({"met": false, "elapsed_ms": t0.elapsed().as_millis() as u64}));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Everything an act needs before it touches anything. `names` are what a policy may list in
    /// `approval_required_for` to have a person approve this first.
    #[allow(clippy::too_many_arguments)]
    fn ui_act_gate(&self, p: &Principal, pol: &Policy, task: &str, gen0: u64, names: &[&str], target: &str, canonical: Value, summary: String) -> Result<()> {
        self.checkpoint(p, task, gen0)?;
        if let Some(why) = self.adapter.safety_interlock() {
            return Err(AdlError::new(ErrorCode::Blocked, format!("input paused: {why}")));
        }
        if names.iter().any(|n| pol.approval_required_for.contains(*n)) {
            self.require_approval(p, task, names[0], target, canonical, summary)?;
        }
        Ok(())
    }

    /// Do one thing to one element. `args` are the tool's arguments: ref, op and what the op needs.
    pub fn ui_act(&self, p: &Principal, task: &str, args: &Value) -> Result<Value> {
        let op = args["op"].as_str().unwrap_or("press").to_string();
        let reference = args["ref"].as_str().ok_or_else(|| AdlError::invalid("ref is required (from ui_snapshot or ui_find)"))?;
        let text = || args["text"].as_str().map(str::to_string).ok_or_else(|| AdlError::invalid("text is required"));
        enum Do {
            Access(UiOp),
            Input(Vec<Action>),
        }
        let key_op = matches!(op.as_str(), "set_text" | "clear" | "type" | "press_key");
        let wanted = match op.as_str() {
            "press" => Do::Access(UiOp::Press),
            "focus" => Do::Access(UiOp::Focus),
            "set_text" => {
                let text = text()?;
                if text.chars().count() > 60_000 {
                    return Err(AdlError::invalid("text is too long (60000 characters at most)"));
                }
                Do::Access(UiOp::SetText { text })
            }
            "clear" => Do::Access(UiOp::SetText { text: String::new() }),
            "set_value" => Do::Access(UiOp::SetValue { value: args["value"].as_f64().ok_or_else(|| AdlError::invalid("value (a number) is required"))? }),
            "toggle" | "check" | "uncheck" => Do::Access(UiOp::Toggle),
            "select" => Do::Access(UiOp::Select),
            "expand" => Do::Access(UiOp::Expand),
            "collapse" => Do::Access(UiOp::Collapse),
            "scroll_to" => Do::Access(UiOp::ScrollTo),
            "type" => Do::Input(vec![Action::Type { text: text()? }]),
            "press_key" => {
                let k = args["key"].as_str().ok_or_else(|| AdlError::invalid("key is required, e.g. Enter or Ctrl+A"))?;
                let a = if k.len() > 1 && k.contains('+') { json!({"type": "shortcut", "keys": k}) } else { json!({"type": "key_press", "key": k}) };
                Do::Input(vec![serde_json::from_value(a).map_err(|e| AdlError::invalid(e.to_string()))?])
            }
            "pointer_click" | "double_click" | "right_click" | "hover" | "scroll" => Do::Input(vec![]),
            other => return Err(AdlError::invalid(format!("unknown element operation {other:?}"))),
        };
        let (gen0, pol) = self.ui_gate(p)?;
        self.require_cap(p, if key_op { Capability::Keyboard } else { Capability::Pointer })?;
        self.checkpoint(p, task, gen0)?;
        let (w, k, n) = self.ui_resolve(p, &pol, reference)?;
        if has(&n, "protected") && key_op {
            return Err(AdlError::denied("agents do not fill password fields; call human_step (kind login) and let the person type it"));
        }
        if has(&n, "disabled") && !matches!(op.as_str(), "focus" | "scroll_to" | "hover") {
            return Err(AdlError::invalid(format!("{reference} is disabled")).with_details(json!({"kind": "element_disabled"})));
        }
        let ui_name = format!("ui_{op}");
        let class = if key_op { "type" } else { "click" };
        let summary = format!("{op} a {} in {}", k.role, w.app_id);
        let canonical = json!({"agent": p.agent, "task": task, "window": w.id, "handle": k.handle, "args": args});

        let result = match wanted {
            Do::Access(uop) => {
                self.ui_act_gate(p, &pol, task, gen0, &["ui", &ui_name, "input", class], &w.app_id, canonical, summary)?;
                let already = match op.as_str() {
                    "check" => has(&n, "checked"),
                    "uncheck" => !has(&n, "checked") && !has(&n, "mixed"),
                    "select" => has(&n, "selected"),
                    "expand" => has(&n, "expanded"),
                    "collapse" => has(&n, "collapsed"),
                    "focus" => has(&n, "focused"),
                    _ => false,
                };
                let before: Vec<String> = self.adapter.windows().unwrap_or_default().into_iter().map(|w| w.id).collect();
                if !already {
                    self.check_rate(p, &pol, 1)?;
                    let _dispatch = self.try_dispatch()?;
                    self.checkpoint(p, task, gen0)?;
                    let r = self.ui_backend()?.act(&w, &k.handle, &uop);
                    if let Err(e) = r {
                        self.ui_done(p, task, &op, &w, &Err::<(), _>(e.clone()));
                        return Err(e);
                    }
                    std::thread::sleep(SETTLE);
                }
                self.still_valid(gen0)?;
                // Read it back: what is it now, and did the thing asked for happen?
                let after = self.ui_backend()?.node(&w, &k.handle).ok().map(|mut a| {
                    redact(&mut a);
                    a
                });
                let verified = after.as_ref().and_then(|a| match &uop {
                    UiOp::Toggle if op == "check" => Some(has(a, "checked")),
                    UiOp::Toggle if op == "uncheck" => Some(!has(a, "checked")),
                    UiOp::Toggle => Some(has(a, "checked") != has(&n, "checked") || has(a, "pressed") != has(&n, "pressed")),
                    UiOp::SetText { text } => a.value.as_ref().map(|v| v == text).or(text.is_empty().then_some(true)),
                    UiOp::SetValue { value } => a.value.as_ref().and_then(|v| v.parse::<f64>().ok()).map(|v| (v - value).abs() < 0.01),
                    UiOp::Select => Some(has(a, "selected")),
                    UiOp::Expand => Some(has(a, "expanded")),
                    UiOp::Collapse => Some(!has(a, "expanded")),
                    UiOp::Focus => Some(has(a, "focused")),
                    UiOp::Press | UiOp::ScrollTo => None,
                });
                let opened: Vec<_> = self.adapter.windows().unwrap_or_default().into_iter().filter(|x| !before.contains(&x.id) && pol.allows_app(&x.app_id)).collect();
                json!({"ref": reference, "op": op, "already": already, "verified": verified, "gone": after.is_none(), "element": after.map(|a| self.ui_element(p, &w, &a)), "opened": opened})
            }
            Do::Input(mut actions) => {
                // The input engine does its own approvals, limits, serialization and focus checks.
                if !pol.approval_required_for.contains("input") {
                    self.ui_act_gate(p, &pol, task, gen0, &["ui", &ui_name], &w.app_id, canonical, summary)?;
                }
                if actions.is_empty() {
                    let b = n.bounds.filter(|b| b.width > 0.0 && b.height > 0.0 && !has(&n, "offscreen")).ok_or_else(|| AdlError::invalid(format!("{reference} is not on screen; scroll_to it first")))?;
                    let at = Point::desktop(b.x + b.width / 2.0, b.y + b.height / 2.0);
                    let click = |button, count| Action::Click { button, count, at: Some(at.clone()), modifiers: vec![] };
                    actions.push(match op.as_str() {
                        "double_click" => click(Button::Left, 2),
                        "right_click" => click(Button::Right, 1),
                        "hover" => Action::Hover { to: at, ms: 300 },
                        "scroll" => Action::Scroll { axis: Axis::Vertical, steps: args["steps"].as_i64().unwrap_or(3) as i32, at: Some(at) },
                        _ => click(Button::Left, 1),
                    });
                } else if !has(&n, "focused") {
                    let _dispatch = self.try_dispatch()?;
                    self.checkpoint(p, task, gen0)?;
                    self.ui_backend()?.act(&w, &k.handle, &UiOp::Focus)?;
                    std::thread::sleep(SETTLE);
                }
                let r = self.input(p, &InputBatch { task: task.into(), target: Target { window: Some(w.id.clone()), ..Default::default() }, actions })?;
                if r.outcome != Outcome::Completed {
                    return Err(r.error.unwrap_or_else(|| AdlError::new(ErrorCode::OutcomeUnknown, "the input did not complete")));
                }
                let after = self.ui_backend()?.node(&w, &k.handle).ok().map(|mut a| {
                    redact(&mut a);
                    a
                });
                json!({"ref": reference, "op": op, "verified": null, "element": after.map(|a| self.ui_element(p, &w, &a))})
            }
        };
        self.ui_done(p, task, &op, &w, &Ok(()));
        Ok(result)
    }

    fn ui_done(&self, p: &Principal, task: &str, op: &str, w: &WindowInfo, r: &Result<()>) {
        if r.is_ok() {
            self.count_completed_batch(task);
        }
        self.audit.log(&format!("ui.{op}"), Some(&p.agent), Some(task), "allowed", if r.is_ok() { "completed" } else { "failed" }, json!({"app": w.app_id, "error": r.as_ref().err().map(|e| e.code)}));
    }

    // ---------------------------------------------------------------- windows and applications

    pub fn window_act(&self, p: &Principal, task: &str, scope: &UiScope, op: WindowOp) -> Result<Value> {
        let gen0 = self.require_enabled()?;
        let pol = self.require_cap(p, Capability::Windows)?;
        if let WindowOp::Resize { width, height } = op && !(50.0..=20_000.0).contains(&width.min(height)) {
            return Err(AdlError::invalid("a window is at least 50 by 50"));
        }
        self.checkpoint(p, task, gen0)?;
        let w = self.ui_window(&pol, scope)?;
        let name = format!("window_{}", op.name());
        self.ui_act_gate(p, &pol, task, gen0, &["window", &name], &w.app_id, json!({"agent": p.agent, "task": task, "window": w.id, "op": op}), format!("{} a window of {}", op.name(), w.app_id))?;
        self.check_rate(p, &pol, 1)?;
        let r = {
            let _dispatch = self.try_dispatch()?;
            self.checkpoint(p, task, gen0)?;
            self.adapter.window_op(&w, &op)
        };
        self.audit.log(&name.replace('_', "."), Some(&p.agent), Some(task), "allowed", if r.is_ok() { "completed" } else { "failed" }, json!({"app": w.app_id, "error": r.as_ref().err().map(|e| e.code)}));
        r?;
        std::thread::sleep(SETTLE);
        self.still_valid(gen0)?;
        let now = self.adapter.windows()?.into_iter().find(|x| x.id == w.id);
        let near = |a: f64, b: f64| (a - b).abs() <= 2.0;
        let verified = match (&op, &now) {
            (WindowOp::Close, n) => Some(n.is_none()),
            (WindowOp::Focus, Some(n)) => Some(n.focused),
            (WindowOp::Move { x, y }, Some(n)) => n.bounds.map(|b| near(b.x, *x) && near(b.y, *y)),
            (WindowOp::Resize { width, height }, Some(n)) => n.bounds.map(|b| near(b.width, *width) && near(b.height, *height)),
            _ => None,
        };
        self.count_completed_batch(task);
        Ok(json!({"op": op.name(), "verified": verified, "window": now}))
    }

    pub fn apps(&self, p: &Principal) -> Result<Vec<AppInfo>> {
        let gen0 = self.require_enabled()?;
        let pol = self.require_cap(p, Capability::Windows)?;
        let mut v: Vec<_> = self.adapter.apps()?.into_iter().filter(|a| pol.allows_app(&a.id)).collect();
        v.sort_by_key(|a| a.name.to_lowercase());
        self.still_valid(gen0)?;
        Ok(v)
    }

    /// Start an installed application by id or exact name. Only what `apps` lists can be started:
    /// no command lines, no arguments.
    pub fn app_launch(&self, p: &Principal, task: &str, which: &str, wait_ms: Option<u64>) -> Result<Value> {
        let gen0 = self.require_enabled()?;
        let pol = self.require_cap(p, Capability::Windows)?;
        self.checkpoint(p, task, gen0)?;
        let q = which.to_lowercase();
        let all = self.apps(p)?;
        let mut hits: Vec<_> = all.iter().filter(|a| a.id.to_lowercase() == q).collect();
        if hits.is_empty() {
            hits = all.iter().filter(|a| a.name.to_lowercase() == q).collect();
        }
        let app = match hits.as_slice() {
            [a] => (*a).clone(),
            [] => return Err(AdlError::not_found(format!("no application {which:?} this agent may start; see app_list"))),
            many => return Err(AdlError::invalid(format!("several applications are called {which:?}; pass an id")).with_details(json!({"candidates": many}))),
        };
        self.ui_act_gate(p, &pol, task, gen0, &["app_launch"], &app.id, json!({"agent": p.agent, "task": task, "launch": app.id}), format!("start {}", app.name))?;
        self.check_rate(p, &pol, 1)?;
        let before: Vec<String> = self.adapter.windows()?.into_iter().map(|w| w.id).collect();
        let r = self.adapter.launch(&app);
        self.audit.log("app.launch", Some(&p.agent), Some(task), "allowed", if r.is_ok() { "completed" } else { "failed" }, json!({"app": app.id}));
        r?;
        self.count_completed_batch(task);
        let end = Instant::now() + Duration::from_millis(wait_ms.unwrap_or(10_000).min(60_000));
        loop {
            self.still_valid(gen0)?;
            let new: Vec<_> = self.adapter.windows()?.into_iter().filter(|w| !before.contains(&w.id) && pol.allows_app(&w.app_id)).collect();
            if !new.is_empty() || Instant::now() >= end {
                return Ok(json!({"app": app, "opened": new}));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    // ---------------------------------------------------------------- clipboard

    pub fn clipboard_read(&self, p: &Principal) -> Result<Value> {
        let gen0 = self.require_enabled()?;
        self.require_cap(p, Capability::ClipboardRead)?;
        let t = self.adapter.clipboard_read()?;
        self.still_valid(gen0)?;
        let chars = t.chars().count();
        self.audit.log("clipboard.read", Some(&p.agent), None, "allowed", "completed", json!({"chars": chars}));
        Ok(json!({"text": t.chars().take(MAX_CLIPBOARD_CHARS).collect::<String>(), "truncated": chars > MAX_CLIPBOARD_CHARS}))
    }

    pub fn clipboard_write(&self, p: &Principal, task: &str, text: &str) -> Result<Value> {
        let gen0 = self.require_enabled()?;
        let pol = self.require_cap(p, Capability::ClipboardWrite)?;
        let chars = text.chars().count();
        if chars > MAX_CLIPBOARD_CHARS {
            return Err(AdlError::invalid(format!("text is too long ({MAX_CLIPBOARD_CHARS} characters at most)")));
        }
        self.ui_act_gate(p, &pol, task, gen0, &["clipboard_write"], "clipboard", json!({"agent": p.agent, "task": task, "clipboard": crate::util::sha256_hex(text.as_bytes())}), format!("put {chars} characters on the clipboard"))?;
        self.check_rate(p, &pol, 1)?;
        self.adapter.clipboard_write(text)?;
        self.audit.log("clipboard.write", Some(&p.agent), Some(task), "allowed", "completed", json!({"chars": chars}));
        Ok(json!({"chars": chars}))
    }

    /// Elements of a window that can be acted on and are on screen, for a labelled screenshot.
    pub(crate) fn ui_marks(&self, p: &Principal, scope: &UiScope) -> Result<Vec<UiElement>> {
        let (_, pol) = self.ui_gate(p)?;
        let (w, tree, _) = self.ui_read(p, &pol, scope)?;
        let look = UiLook { interactive: true, ..Default::default() };
        Ok(lines(&tree, &look).iter().filter(|l| l.actionable && l.node.bounds.is_some() && !has(l.node, "offscreen")).map(|l| self.ui_element(p, &w, l.node)).collect())
    }
}

// ---------------------------------------------------------------- labelled screenshots

/// 3x5 digits (and `e`), one row per byte, low three bits.
const GLYPHS: [[u8; 5]; 11] = [
    [7, 5, 5, 5, 7], [2, 6, 2, 2, 7], [7, 1, 7, 4, 7], [7, 1, 3, 1, 7], [5, 5, 7, 1, 1], [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7], [7, 1, 1, 2, 2], [7, 5, 7, 5, 7], [7, 5, 7, 1, 7], [0, 7, 5, 6, 7],
];
const INK: [u8; 3] = [214, 0, 110];

/// Draw each mark's box and reference number on a PNG.
pub(crate) fn annotate(png: &[u8], meta: &coords::CaptureMeta, marks: &[UiElement]) -> Result<Vec<u8>> {
    let bad = |e: String| AdlError::internal(format!("annotate: {e}"));
    let mut dec = png::Decoder::new(png);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut rd = dec.read_info().map_err(|e| bad(e.to_string()))?;
    let mut raw = vec![0; rd.output_buffer_size()];
    let info = rd.next_frame(&mut raw).map_err(|e| bad(e.to_string()))?;
    let (w, h, n) = (info.width as i64, info.height as i64, info.color_type.samples());
    let mut px: Vec<u8> = raw[..info.buffer_size()].chunks_exact(n).flat_map(|c| if n < 3 { [c[0]; 3] } else { [c[0], c[1], c[2]] }).collect();
    let mut dot = |x: i64, y: i64, c: [u8; 3]| {
        if (0..w).contains(&x) && (0..h).contains(&y) {
            let i = ((y * w + x) * 3) as usize;
            px[i..i + 3].copy_from_slice(&c);
        }
    };
    let (sx, sy) = (w as f64 / meta.logical.width, h as f64 / meta.logical.height);
    let k = (sy * 2.0).round().max(2.0) as i64;
    for m in marks {
        let Some(b) = m.bounds else { continue };
        let (x0, y0) = (((b.x - meta.logical.x) * sx) as i64, ((b.y - meta.logical.y) * sy) as i64);
        let (x1, y1) = (x0 + (b.width * sx) as i64, y0 + (b.height * sy) as i64);
        for x in x0.max(0)..=x1.min(w) {
            for t in 0..2 {
                dot(x, y0 + t, INK);
                dot(x, y1 - t, INK);
            }
        }
        for y in y0.max(0)..=y1.min(h) {
            for t in 0..2 {
                dot(x0 + t, y, INK);
                dot(x1 - t, y, INK);
            }
        }
        let label: Vec<usize> = m.reference.trim_start_matches('@').chars().map(|c| c.to_digit(10).map_or(10, |d| d as usize)).collect();
        for y in 0..7 * k {
            for x in 0..(label.len() as i64 * 4 + 1) * k {
                let (col, row) = (x / k - 1, y / k - 1);
                let lit = col >= 0 && (0..5).contains(&row) && col % 4 < 3 && label.get((col / 4) as usize).is_some_and(|g| GLYPHS[*g][row as usize] >> (2 - col % 4) & 1 == 1);
                dot(x0 + x, y0 + y, if lit { [255; 3] } else { INK });
            }
        }
    }
    let mut out = vec![];
    let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().map_err(|e| bad(e.to_string()))?;
    wr.write_image_data(&px).map_err(|e| bad(e.to_string()))?;
    wr.finish().map_err(|e| bad(e.to_string()))?;
    Ok(out)
}
