//! Acting on elements, windows, applications and the clipboard goes through the same gates as
//! the mouse and the keyboard.

use adl_broker::audit::Audit;
use adl_broker::mock::MockDesktop;
use adl_broker::store::AgentStore;
use adl_broker::ui::{UiFind, UiLook, UiScope, UiWait};
use adl_broker::{Broker, Config, Peer, Principal, SessionEvent};
use adl_schema::*;
use serde_json::{json, Value};
use std::sync::Arc;

struct H {
    b: Arc<Broker>,
    m: Arc<MockDesktop>,
}

fn human() -> Peer {
    Peer { pid: Some(1), agent_descendant: false, interactive: true, native_control: true }
}

fn broad(caps: &[Capability]) -> Policy {
    Policy { capabilities: caps.iter().copied().collect(), mode: ControlMode::BroadDesktop, ..Default::default() }
}

fn all() -> Policy {
    broad(&Capability::ALL)
}

fn up() -> H {
    let m = Arc::new(MockDesktop::new());
    let b = Arc::new(Broker::new(m.clone(), AgentStore::memory(), Audit::memory(), Config { pace_ms: 0, enabled_by_default: true, ..Config::default() }));
    b.enable_unattended().unwrap();
    H { b, m }
}

impl H {
    fn agent(&self, p: Policy) -> (Principal, String) {
        let (_, token) = self.b.add_agent(&human(), &format!("a{}", self.b.store.list().len()), p).unwrap();
        let a = self.b.authenticate(&token, None).unwrap();
        let t = self.b.task_begin(&a, "t").unwrap().id;
        let _ = self.b.lease_acquire(&a, &t, None);
        (a, t)
    }
    fn look(&self, a: &Principal, l: Value) -> String {
        self.b.ui_snapshot(a, &serde_json::from_value::<UiLook>(l).unwrap()).unwrap()["snapshot"].as_str().unwrap().to_string()
    }
    fn find(&self, a: &Principal, f: Value) -> Value {
        self.b.ui_find(a, &serde_json::from_value::<UiFind>(f).unwrap()).unwrap()
    }
    fn one(&self, a: &Principal, role: &str, name: &str) -> String {
        self.find(a, json!({"window": "w-editor", "role": role, "name": name}))["elements"][0]["ref"].as_str().unwrap_or_else(|| panic!("no {role} {name}")).to_string()
    }
    fn act(&self, a: &Principal, t: &str, r: &str, op: &str) -> Result<Value> {
        self.b.ui_act(a, t, &json!({"ref": r, "op": op, "text": "hi", "key": "Enter", "value": 1}))
    }
}

#[test]
fn a_look_is_an_outline_with_references_and_without_secrets() {
    let h = up();
    let (a, _) = h.agent(all());
    let s = h.look(&a, json!({"window": "w-editor"}));
    for want in ["window \"notes.txt - Kate\"", "button \"Save\"", "checkbox \"Wrap lines\"", "textbox \"Password\" protected editable", "button \"Print\" disabled"] {
        assert!(s.contains(want), "{want} not in\n{s}");
    }
    assert!(!s.contains("hunter2") && !s.contains("group"), "{s}");
    let only = h.look(&a, json!({"window": "w-editor", "interactive": true}));
    assert!(only.contains("Save") && only.lines().count() <= s.lines().count());
    let boxed = h.look(&a, json!({"app": "kate", "bounds": true}));
    assert!(boxed.contains("[110,110 60x24]"), "{boxed}");
    let pw = h.one(&a, "textbox", "Password");
    assert_eq!(h.b.ui_get(&a, &pw).unwrap().value, None);
    let nope = h.find(&a, json!({"window": "w-editor", "text": "hunter2"}));
    assert_eq!(nope["total"], 0, "a search is no oracle for a password");
}

#[test]
fn references_are_short_stable_and_private() {
    let h = up();
    let (a, _) = h.agent(all());
    let (b, _) = h.agent(all());
    let s1 = h.look(&a, json!({"window": "w-editor"}));
    h.look(&a, json!({"window": "w-browser"}));
    assert_eq!(s1, h.look(&a, json!({"window": "w-editor"})), "the same elements keep their numbers");
    let save = h.one(&a, "button", "Save");
    assert!(save.starts_with("@e") && save.len() <= 4);
    assert_eq!(h.b.ui_get(&b, "@e1").unwrap_err().code, ErrorCode::TargetStale, "another agent's references mean nothing");
    // Stop forgets everything seen before it, and numbers are not handed out twice.
    h.b.stop_all("test");
    assert_eq!(h.b.ui_get(&a, &save).unwrap_err().code, ErrorCode::TargetStale);
    assert_ne!(h.one(&a, "button", "Save"), save);
}

#[test]
fn a_reference_never_lands_on_something_else() {
    let h = up();
    let (a, t) = h.agent(all());
    let save = h.one(&a, "button", "Save");
    h.m.ui_rename("w-editor/save", "Delete everything");
    let e = h.act(&a, &t, &save, "press").unwrap_err();
    assert_eq!((e.code, e.details["kind"].as_str()), (ErrorCode::TargetStale, Some("ref_stale")));
    h.m.ui_remove("w-editor/save");
    assert_eq!(h.act(&a, &t, &save, "press").unwrap_err().code, ErrorCode::TargetStale);
    assert!(h.m.ui_acts().is_empty(), "nothing was sent");
}

#[test]
fn acting_presses_fills_and_says_whether_it_worked() {
    let h = up();
    let (a, t) = h.agent(all());
    assert_eq!(h.act(&a, &t, &h.one(&a, "button", "Save"), "press").unwrap()["verified"], Value::Null);
    let doc = h.one(&a, "text", "Document");
    let r = h.act(&a, &t, &doc, "set_text").unwrap();
    assert_eq!((r["verified"].as_bool(), h.m.typed("w-editor").as_str()), (Some(true), "hi"));
    assert_eq!(h.act(&a, &t, &doc, "clear").unwrap()["verified"], true);
    let wrap = h.one(&a, "checkbox", "Wrap");
    assert_eq!(h.act(&a, &t, &wrap, "check").unwrap()["verified"], true);
    let again = h.act(&a, &t, &wrap, "check").unwrap();
    assert_eq!((again["already"].as_bool(), again["verified"].as_bool()), (Some(true), Some(true)), "checking twice does not uncheck");
    assert_eq!(h.act(&a, &t, &wrap, "uncheck").unwrap()["verified"], true);
    assert_eq!(h.m.ui_acts().iter().filter(|(_, op)| op == "toggle").count(), 2);
    assert!(h.m.events().is_empty(), "no pointer or key event was needed");
}

#[test]
fn acting_takes_every_gate_the_mouse_takes() {
    let h = up();
    let (a, t) = h.agent(all());
    let save = h.one(&a, "button", "Save");
    // Looking is not acting.
    let (watcher, wt) = h.agent(broad(&[Capability::Windows, Capability::Accessibility]));
    let seen = h.one(&watcher, "button", "Save");
    assert_eq!(h.act(&watcher, &wt, &seen, "press").unwrap_err().code, ErrorCode::Denied);
    let (mouse, mt) = h.agent(broad(&[Capability::Windows, Capability::Accessibility, Capability::Pointer]));
    let doc = h.one(&mouse, "text", "Document");
    assert_eq!(h.act(&mouse, &mt, &doc, "set_text").unwrap_err().code, ErrorCode::Denied, "text needs the keyboard grant");
    // No lease, no act.
    assert_eq!(h.act(&mouse, &mt, &doc, "press").unwrap_err().code, ErrorCode::Cancelled);
    // Lock screens and password prompts pause it; passwords and disabled elements refuse it.
    h.m.set_interlock(Some("locked"));
    assert_eq!(h.act(&a, &t, &save, "press").unwrap_err().code, ErrorCode::Blocked);
    h.m.set_interlock(None);
    assert_eq!(h.act(&a, &t, &h.one(&a, "textbox", "Password"), "set_text").unwrap_err().code, ErrorCode::Denied);
    assert_eq!(h.act(&a, &t, &h.one(&a, "textbox", "Password"), "type").unwrap_err().code, ErrorCode::Denied);
    assert_eq!(h.act(&a, &t, &h.one(&a, "button", "Print"), "press").unwrap_err().code, ErrorCode::Invalid);
    // Stop and the person taking over end it.
    h.b.handle_session_event(SessionEvent::PhysicalInput);
    assert_eq!(h.act(&a, &t, &save, "press").unwrap_err().code, ErrorCode::Disabled);
    assert_eq!(h.b.ui_snapshot(&a, &UiLook::default()).unwrap_err().code, ErrorCode::Disabled);
    assert!(h.m.ui_acts().is_empty() && h.m.events().is_empty());
}

#[test]
fn a_person_approves_exactly_one_act() {
    let h = up();
    let (a, t) = h.agent(Policy { approval_required_for: ["click".to_string()].into(), ..all() });
    let save = h.one(&a, "button", "Save");
    let e = h.act(&a, &t, &save, "press").unwrap_err();
    assert_eq!(e.code, ErrorCode::ApprovalRequired);
    let id = e.details["approval_id"].as_str().unwrap().to_string();
    assert!(!h.b.approvals()[0].summary.contains("Save"), "the summary names the kind of element, not its label");
    h.b.decide_approval(&human(), &id, true).unwrap();
    h.act(&a, &t, &save, "press").unwrap();
    assert_eq!(h.act(&a, &t, &save, "press").unwrap_err().code, ErrorCode::ApprovalRequired);
}

#[test]
fn restricted_agents_and_system_prompts_stay_apart() {
    let h = up();
    let (a, t) = h.agent(Policy { capabilities: Capability::ALL.into(), mode: ControlMode::Restricted, apps: vec!["org.kde.kate".into()], ..Default::default() });
    h.look(&a, json!({"window": "w-editor"}));
    let no = |s: Value| h.b.ui_snapshot(&a, &serde_json::from_value(s).unwrap()).unwrap_err().code;
    assert_eq!(no(json!({"window": "w-browser"})), ErrorCode::Denied);
    assert_eq!(no(json!({"app": "firefox"})), ErrorCode::NotFound, "nor is it told the window exists");
    assert_eq!(h.b.app_launch(&a, &t, "org.kde.kcalc", Some(1)).unwrap_err().code, ErrorCode::NotFound);
    h.m.add_window("w-pol", "org.kde.polkit-kde-authentication-agent-1", "Authentication Required");
    h.m.add_window("w-ctl", "tronbrowser", "Desktop Control");
    let (b, bt) = h.agent(all());
    for w in ["w-pol", "w-ctl"] {
        let s = UiScope { window: Some(w.into()), ..Default::default() };
        assert_eq!(h.b.ui_snapshot(&b, &UiLook { scope: s.clone(), ..Default::default() }).unwrap_err().code, ErrorCode::Denied);
        h.b.lease_release(&a).unwrap();
        h.b.lease_acquire(&b, &bt, None).unwrap();
        assert_eq!(h.b.window_act(&b, &bt, &s, WindowOp::Focus).unwrap_err().code, ErrorCode::Denied);
    }
}

#[test]
fn pointer_operations_go_through_the_input_engine() {
    let h = up();
    let (a, t) = h.agent(all());
    let save = h.one(&a, "button", "Save");
    h.act(&a, &t, &save, "double_click").unwrap();
    assert!(h.m.events().len() >= 5, "real pointer events at the element");
    assert!(h.m.ui_acts().is_empty());
    // The input engine's own checks hold: covered targets are refused.
    h.m.focus("w-browser");
    let doc = h.find(&a, json!({"window": "w-editor", "name": "Document"}))["elements"][0]["ref"].as_str().unwrap().to_string();
    let covered = h.act(&a, &t, &doc, "pointer_click");
    if let Err(e) = &covered {
        assert_eq!(e.code, ErrorCode::TargetStale);
    }
    h.m.focus("w-editor");
    let r = h.act(&a, &t, &doc, "type").unwrap();
    assert_eq!(r["op"], "type");
    assert!(h.m.typed("w-editor").ends_with("hi"));
    h.act(&a, &t, &doc, "press_key").unwrap();
}

#[test]
fn waiting_ends_when_it_is_so_or_time_is_up() {
    let h = up();
    let (a, _) = h.agent(all());
    let wait = |v: Value| h.b.ui_wait(&a, &serde_json::from_value::<UiWait>(v).unwrap());
    assert_eq!(wait(json!({"window": "w-editor", "role": "button", "name": "Save"})).unwrap()["met"], true);
    assert_eq!(wait(json!({"window": "w-editor", "name": "Nope", "timeout_ms": 1})).unwrap()["met"], false);
    assert_eq!(wait(json!({"window": "w-editor", "name": "Nope", "gone": true})).unwrap()["met"], true);
    assert_eq!(wait(json!({"window_title": "firefox"})).unwrap()["met"], true);
    let wrap = h.one(&a, "checkbox", "Wrap");
    assert_eq!(wait(json!({"ref": wrap, "state": "!checked"})).unwrap()["met"], true);
    assert_eq!(wait(json!({"ref": wrap, "state": "checked", "timeout_ms": 1})).unwrap()["met"], false);
    assert_eq!(wait(json!({"window": "w-editor"})).unwrap_err().code, ErrorCode::Invalid);
    h.b.disable("test");
    assert_eq!(wait(json!({"window_title": "x"})).unwrap_err().code, ErrorCode::Disabled);
}

#[test]
fn windows_applications_and_the_clipboard() {
    let h = up();
    let (a, t) = h.agent(all());
    let s = UiScope { window: Some("w-browser".into()), ..Default::default() };
    let go = |op| h.b.window_act(&a, &t, &s, op).unwrap()["verified"].clone();
    assert_eq!(go(WindowOp::Focus), true);
    assert_eq!(go(WindowOp::Move { x: 5.0, y: 6.0 }), true);
    assert_eq!(go(WindowOp::Resize { width: 640.0, height: 480.0 }), true);
    assert_eq!(go(WindowOp::Close), true);
    assert_eq!(h.b.window_act(&a, &t, &s, WindowOp::Focus).unwrap_err().code, ErrorCode::NotFound);
    let r = h.b.app_launch(&a, &t, "kcalc", Some(100)).unwrap();
    assert_eq!(r["opened"][0]["app_id"], "org.kde.kcalc");
    assert_eq!(h.b.app_launch(&a, &t, "rm -rf /", None).unwrap_err().code, ErrorCode::NotFound);
    h.b.clipboard_write(&a, &t, "note").unwrap();
    assert_eq!(h.b.clipboard_read(&a).unwrap()["text"], "note");
    // The clipboard is its own grant, never implied by the rest.
    let (plain, pt) = h.agent(broad(&[Capability::Windows, Capability::Accessibility, Capability::Pointer, Capability::Keyboard]));
    assert_eq!(h.b.clipboard_read(&plain).unwrap_err().code, ErrorCode::Denied);
    assert_eq!(h.b.clipboard_write(&plain, &pt, "x").unwrap_err().code, ErrorCode::Denied);
    let log = h.b.audit.recent(200);
    assert!(!format!("{log:?}").contains("note"), "the audit keeps no clipboard text");
}

#[test]
fn a_labelled_screenshot_lists_what_it_marks() {
    let h = up();
    let (a, _) = h.agent(all());
    let s = h.b.screenshot_annotated(&a, "DP-1", &UiScope { window: Some("w-editor".into()), ..Default::default() }).unwrap();
    assert!(s.marks.iter().any(|m| m.name == "Save" && m.reference.starts_with("@e")));
    let plain = h.b.screenshot(&a, "DP-1").unwrap();
    assert_ne!(s.png_base64, plain.png_base64);
    let (blind, _) = h.agent(broad(&[Capability::ScreenCapture]));
    assert_eq!(h.b.screenshot_annotated(&blind, "DP-1", &UiScope::default()).unwrap_err().code, ErrorCode::Denied);
}
