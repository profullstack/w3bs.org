//! Linux: Vela command socket, Hyprland (IPC + wlroots virtual input), X11 (XTEST + EWMH), or XDG
//! portals with KWin / GNOME Shell window data.

use crate::paths;
use crate::AdapterKind;
use adl_broker::Adapter;
use adl_schema::*;
use std::sync::Arc;

pub fn make_adapter(kind: AdapterKind) -> Result<Arc<dyn Adapter>> {
    use adl_linux::gnome::{self, ShellBus, ShellObserver, WithGnome};
    use adl_linux::kwin::{KWinObserver, KWinScripts, WithKWin};
    use adl_linux::{hyprland::HyprlandAdapter, portal::PortalAdapter, vela::VelaAdapter, x11::X11Adapter};
    let vela = || VelaAdapter::default_socket().map(VelaAdapter::new).ok_or_else(|| AdlError::new(ErrorCode::Blocked, "Vela command socket not found (needs XDG_RUNTIME_DIR and WAYLAND_DISPLAY)"));
    // The portal backend gets its window list, focus and stacking from KWin on Plasma and from
    // the W3BS Shell extension on GNOME.
    let portal = || -> Arc<dyn Adapter> {
        let p = PortalAdapter::new(paths::config_dir().join("portal-restore-token"));
        if KWinObserver::detect() {
            return match KWinScripts::connect() {
                Ok(src) => Arc::new(WithKWin::new(p, KWinObserver::new(Box::new(src)))),
                Err(e) => {
                    eprintln!("w3bs-desktop: KWin window observer unavailable ({}); targeted input will be refused", e.message);
                    Arc::new(p.with_windows_note(format!("the KWin window observer is unavailable ({}); targeted input is refused", e.message)))
                }
            };
        }
        if gnome::detect() {
            // Mutter drops keysyms that are not on the active layout; check text against it.
            let p = p.with_keysym_resolver(Box::new(gnome::MutterKeys::from_shell()));
            return match ShellBus::connect() {
                Ok(src) => Arc::new(WithGnome::new(p, ShellObserver::new(Box::new(src)))),
                Err(e) => {
                    eprintln!("w3bs-desktop: no GNOME Shell window data ({}); targeted input will be refused", e.message);
                    Arc::new(p.with_windows_note(format!("GNOME Shell window data is unavailable: {}; targeted input is refused until then (restart the daemon after installing)", e.message)))
                }
            };
        }
        Arc::new(p)
    };
    Ok(match kind {
        AdapterKind::Accessibility => Arc::new(adl_linux::atspi::AccessibilityAdapter::new()?),
        AdapterKind::Mock => Arc::new(adl_broker::mock::MockDesktop::new()),
        AdapterKind::Native => return Err(AdlError::unsupported("`native` is the Windows/macOS backend; on Linux use auto, portal, x11 or vela")),
        AdapterKind::Vela => Arc::new(vela()?),
        AdapterKind::Portal => portal(),
        AdapterKind::Hyprland => Arc::new(HyprlandAdapter::from_env()?),
        AdapterKind::X11 => Arc::new(X11Adapter::from_env()?),
        AdapterKind::Auto if VelaAdapter::detect() => Arc::new(vela()?),
        // Hyprland's portal has no RemoteDesktop: it gets its own backend, checked before portals.
        AdapterKind::Auto if HyprlandAdapter::detect() => Arc::new(HyprlandAdapter::from_env()?),
        // An X session whose desktop has no RemoteDesktop portal (XFCE, MATE, LXQt, a bare window
        // manager). Plasma and GNOME keep the portal backend and its window data, as before.
        AdapterKind::Auto if X11Adapter::detect() && !KWinObserver::detect() && !gnome::detect() => Arc::new(X11Adapter::from_env()?),
        AdapterKind::Auto if PortalAdapter::detect() => portal(),
        AdapterKind::Auto => return Err(AdlError::new(ErrorCode::Blocked, "no supported desktop session found (need a Wayland/X11 session with D-Bus, or Vela); use --adapter mock for a demo")),
    })
}

pub fn run_tray() -> std::io::Result<()> {
    crate::tray::run()
}
