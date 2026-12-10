//! Native applications by element: what an agent sees of a window's accessibility tree, and what
//! it can ask an element, a window or an application to do.

use crate::coords::Rect;
use crate::{AdlError, Result};
use serde::{Deserialize, Serialize};

/// One thing an element can be asked to do through the platform's accessibility API. No pointer
/// moves, no key is pressed and the window does not need to be on top.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UiOp {
    /// The element's own default action: a button's press, a menu item's activation.
    Press,
    Focus,
    /// Replace the whole text.
    SetText { text: String },
    /// Set a slider, spin button or scroll bar.
    SetValue { value: f64 },
    /// Flip a check box, switch or toggle button.
    Toggle,
    Select,
    Expand,
    Collapse,
    ScrollTo,
}

impl UiOp {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Press => "press",
            Self::Focus => "focus",
            Self::SetText { .. } => "set_text",
            Self::SetValue { .. } => "set_value",
            Self::Toggle => "toggle",
            Self::Select => "select",
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::ScrollTo => "scroll_to",
        }
    }
}

/// What to do with a window.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WindowOp {
    Focus,
    /// Ask it to close, as its close button does; the application may still ask to save.
    Close,
    Minimize,
    Maximize,
    Restore,
    Move { x: f64, y: f64 },
    Resize { width: f64, height: f64 },
}

impl WindowOp {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Focus => "focus",
            Self::Close => "close",
            Self::Minimize => "minimize",
            Self::Maximize => "maximize",
            Self::Restore => "restore",
            Self::Move { .. } => "move",
            Self::Resize { .. } => "resize",
        }
    }
}

/// An application that can be started by id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppInfo {
    pub id: String,
    pub name: String,
}

/// How much of a tree to read.
#[derive(Clone, Copy, Debug)]
pub struct UiLimits {
    pub max_depth: usize,
    pub max_nodes: usize,
    pub timeout_ms: u64,
}

impl Default for UiLimits {
    fn default() -> Self {
        Self { max_depth: 40, max_nodes: 3000, timeout_ms: 8000 }
    }
}

/// Which elements a search or a wait is about. Every given field must match.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Selector {
    /// Portable role, e.g. `button` (see [`portable_role`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The element's name contains this (any letter case).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The name or the value contains this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The element has this state; a leading `!` means it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// `name` and `text` must be equal, not just contained.
    #[serde(default)]
    pub exact: bool,
}

impl Selector {
    pub fn is_empty(&self) -> bool {
        self.role.is_none() && self.name.is_none() && self.text.is_none() && self.state.is_none()
    }

    pub fn matches(&self, role: &str, name: &str, value: Option<&str>, states: &[String]) -> bool {
        let hit = |hay: &str, needle: &str| if self.exact { hay == needle } else { hay.to_lowercase().contains(&needle.to_lowercase()) };
        self.role.as_deref().is_none_or(|r| portable_role(r) == role)
            && self.name.as_deref().is_none_or(|n| hit(name, n))
            && self.text.as_deref().is_none_or(|t| hit(name, t) || value.is_some_and(|v| hit(v, t)))
            && self.state.as_deref().is_none_or(|s| match s.strip_prefix('!') {
                Some(s) => !states.iter().any(|x| x == s),
                None => states.iter().any(|x| x == s),
            })
    }
}

/// One element as agents see it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiElement {
    /// `@e12`; empty for an element that was not given one.
    #[serde(rename = "ref")]
    pub reference: String,
    pub window: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    /// Desktop logical, approximate on Wayland.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
}

/// `@e12`, `e12` or `12` to 12.
pub fn parse_ref(s: &str) -> Result<u32> {
    let t = s.trim().trim_start_matches('@').trim_start_matches('e');
    t.parse().ok().filter(|n| *n > 0).ok_or_else(|| AdlError::invalid(format!("{s:?} is not an element reference; use one from ui_snapshot, like @e12")))
}

/// One vocabulary for the role names of AT-SPI, UI Automation and macOS Accessibility.
pub fn portable_role(raw: &str) -> String {
    let r = raw.strip_prefix("AX").unwrap_or(raw).to_lowercase().replace(['_', '-'], " ");
    match r.as_str() {
        "push button" | "button" | "pushbutton" | "split button" | "splitbutton" => "button",
        "check box" | "checkbox" | "check menu item" => "checkbox",
        "radio button" | "radiobutton" | "radio menu item" => "radio",
        "toggle button" | "togglebutton" => "togglebutton",
        "switch" => "switch",
        "entry" | "edit" | "textfield" | "textarea" | "searchfield" | "password text" | "editbar" | "textbox" | "autocomplete" | "combotextbox" => "textbox",
        "text" | "document" | "document frame" | "document text" | "document web" | "document spreadsheet" | "document presentation" | "document email" => {
            if r == "text" { "text" } else { "document" }
        }
        "label" | "static" | "statictext" | "static text" | "caption" | "paragraph" => "label",
        "heading" => "heading",
        "link" | "hyperlink" => "link",
        "combo box" | "combobox" | "popupbutton" | "dropdown" => "combobox",
        "list item" | "listitem" => "listitem",
        "list" | "list box" | "listbox" => "list",
        "menu" | "popup menu" => "menu",
        "menu bar" | "menubar" => "menubar",
        "menu item" | "menuitem" | "menubaritem" | "tearoff menu item" => "menuitem",
        "page tab" | "tab item" | "tabitem" | "tabbutton" => "tab",
        "page tab list" | "tab" | "tabgroup" | "tablist" => "tablist",
        "spin button" | "spinner" | "incrementor" | "stepper" => "spinbutton",
        "slider" | "dial" => "slider",
        "progress bar" | "progressbar" | "progressindicator" | "level bar" => "progressbar",
        "scroll bar" | "scrollbar" => "scrollbar",
        "scroll pane" | "scrollarea" | "viewport" => "scrollarea",
        "table" | "tree table" | "datagrid" | "grid" => "table",
        "table row" | "row" | "dataitem" | "data item" => "row",
        "table cell" | "cell" => "cell",
        "column header" | "table column header" | "headeritem" | "header item" | "row header" | "table row header" => "header",
        "tree" | "outline" => "tree",
        "tree item" | "treeitem" => "treeitem",
        "frame" | "window" => "window",
        "dialog" | "alert" | "file chooser" | "sheet" => "dialog",
        "tool bar" | "toolbar" => "toolbar",
        "tool tip" | "tooltip" => "tooltip",
        "status bar" | "statusbar" => "statusbar",
        "image" | "icon" => "image",
        "separator" => "separator",
        "terminal" => "terminal",
        "panel" | "filler" | "group" | "pane" | "section" | "grouping" | "splitgroup" | "split pane" | "layered pane" | "root pane" | "unknown" | "custom" | "redundant object" | "generic" | "" => "group",
        other => return other.replace(' ', ""),
    }
    .to_string()
}

/// Roles an agent acts on; everything else is context.
pub fn interactive_role(role: &str) -> bool {
    matches!(
        role,
        "button" | "checkbox" | "radio" | "togglebutton" | "switch" | "textbox" | "link" | "combobox" | "listitem" | "menuitem" | "tab" | "spinbutton" | "slider" | "row" | "cell" | "treeitem" | "header" | "scrollbar" | "terminal"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_parse_in_every_spelling() {
        for s in ["@e12", "e12", "12", " @e12 "] {
            assert_eq!(parse_ref(s).unwrap(), 12);
        }
        for s in ["", "@e", "@e0", "Save", "@e1.5", "-3"] {
            assert!(parse_ref(s).is_err(), "{s}");
        }
    }

    #[test]
    fn the_three_platforms_agree_on_roles() {
        for (a, b, c, want) in [("push button", "button", "AXButton", "button"), ("entry", "edit", "AXTextField", "textbox"), ("check box", "check_box", "AXCheckBox", "checkbox"), ("frame", "window", "AXWindow", "window"), ("page tab", "tab_item", "AXTabButton", "tab")] {
            for r in [a, b, c] {
                assert_eq!(portable_role(r), want, "{r}");
            }
        }
    }

    #[test]
    fn selectors_combine() {
        let st = vec!["checked".to_string()];
        let s = |role: &str, name: &str, state: &str| Selector { role: Some(role.into()), name: Some(name.into()), state: Some(state.into()), ..Default::default() };
        assert!(s("button", "sav", "checked").matches("button", "Save", None, &st));
        assert!(!s("button", "sav", "!checked").matches("button", "Save", None, &st));
        assert!(!Selector { exact: true, ..s("button", "sav", "checked") }.matches("button", "Save", None, &st));
        assert!(Selector { text: Some("hi".into()), ..Default::default() }.matches("textbox", "Name", Some("oh hi"), &[]));
        assert!(Selector::default().is_empty());
    }
}
