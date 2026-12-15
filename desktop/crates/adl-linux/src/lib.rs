//! Linux adapters for the Agentic Desktop Layer.
//!
//! - [`vela`]: Vela compositor command socket (observation, focus, occlusion, lock and
//!   authentication-prompt interlocks). Clean-room from interface facts.
//! - [`hyprland`]: Hyprland (W3BS DE): IPC for layout and windows, wlroots virtual pointer and
//!   keyboard for input, grim for captures.
//! - [`x11`]: XFCE and other EWMH desktops on an X server: XTEST input, RandR layout, EWMH windows,
//!   GetImage captures, DAMAGE frame stream, XInput2 takeover detection.
//! - [`portal`]: KDE Plasma / GNOME input and capture through the XDG desktop portals.
//! - [`pipewire`]: the portal session's monitors as live PipeWire streams, for recording.
//! - [`kwin`]: KDE Plasma window list, stacking, focus, activation and the polkit interlock via
//!   KWin scripts; [`kwin::WithKWin`] pairs it with the portal backend.
//! - [`gnome`]: the same window data on GNOME Shell from the W3BS Shell extension;
//!   [`gnome::WithGnome`] pairs it with the portal backend.
//! - [`logind`]: lock, VT switch and suspend events from systemd-logind.
//! - [`atspi`]: what is inside applications' windows, for every backend above.
//! - [`session`]: installed applications and the clipboard.
//! - [`keymap`]: portable keys to evdev codes and keysyms.
//! - [`xkb`]: which characters Mutter can type, from the compositor's live keymap.
//! - [`screensaver`]: lock events from the desktop's ScreenSaver service (no logind needed).

#[cfg(feature = "dbus")]
pub mod atspi;
pub mod hyprland;
pub mod keymap;
#[cfg(feature = "dbus")]
pub mod gnome;
#[cfg(feature = "dbus")]
pub mod kwin;
#[cfg(feature = "dbus")]
pub mod logind;
#[cfg(feature = "dbus")]
pub mod pipewire;
#[cfg(feature = "dbus")]
pub mod portal;
#[cfg(feature = "dbus")]
pub mod session;
pub mod vela;
pub mod wl;
pub mod x11;
pub mod xkb;
#[cfg(feature = "dbus")]
pub mod screensaver;

/// What [`atspi`] and [`session`] add to any backend.
fn shared_capabilities() -> Vec<adl_schema::CapabilityReport> {
    #[cfg(feature = "dbus")]
    {
        let mut v = vec![atspi::shared().capability()];
        v.extend(session::clipboard_capabilities());
        v
    }
    #[cfg(not(feature = "dbus"))]
    vec![]
}
