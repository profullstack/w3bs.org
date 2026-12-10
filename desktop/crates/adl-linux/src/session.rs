//! What every Linux session has, whatever its compositor: installed applications
//! (freedesktop desktop entries) and the clipboard.

use adl_schema::*;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Entry {
    name: String,
    exec: String,
}

fn parse(text: &str) -> Option<Entry> {
    let mut section = "";
    let (mut name, mut exec) = (None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line;
            continue;
        }
        if section != "[Desktop Entry]" {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match (k.trim(), v.trim()) {
            ("Type", t) if t != "Application" => return None,
            ("NoDisplay" | "Hidden" | "Terminal", "true") => return None,
            ("Name", v) => name = Some(v.to_string()),
            ("Exec", v) => exec = Some(v.to_string()),
            _ => {}
        }
    }
    Some(Entry { name: name?, exec: exec? })
}

/// Split an Exec line into arguments: double quotes group, `%x` field codes go.
fn argv(exec: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted, mut any) = (vec![], String::new(), false, false);
    let mut it = exec.chars();
    while let Some(c) = it.next() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            '\\' if quoted => cur.extend(it.next()),
            '%' if !quoted => {
                if it.next() == Some('%') {
                    cur.push('%');
                }
            }
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn entries() -> BTreeMap<String, Entry> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let home = env("XDG_DATA_HOME").map(PathBuf::from).or_else(|| env("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    let dirs = env("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let mut out = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for d in home.into_iter().chain(std::env::split_paths(&dirs)) {
        for f in std::fs::read_dir(d.join("applications")).into_iter().flatten().flatten() {
            let p = f.path();
            let (Some(id), Some("desktop")) = (p.file_stem().and_then(|s| s.to_str()), p.extension().and_then(|s| s.to_str())) else { continue };
            // The first directory wins, even to hide an entry.
            if seen.insert(id.to_string())
                && let Some(e) = std::fs::read_to_string(&p).ok().as_deref().and_then(parse)
            {
                out.insert(id.to_string(), e);
            }
        }
    }
    out
}

pub fn apps() -> Result<Vec<AppInfo>> {
    Ok(entries().into_iter().map(|(id, e)| AppInfo { id, name: e.name }).collect())
}

pub fn launch(app: &AppInfo) -> Result<()> {
    let e = entries().remove(&app.id).ok_or_else(|| AdlError::not_found(format!("no application {}", app.id)))?;
    let args = argv(&e.exec);
    let quiet = |c: &mut Command| c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    // Its own unit, so it outlives a restart of this daemon.
    if std::env::var_os("W3BS_DESKTOP_NO_SYSTEMD").is_none() && quiet(Command::new("systemd-run").args(["--user", "--collect", "--quiet", "--"]).args(&args)) {
        return Ok(());
    }
    use std::os::unix::process::CommandExt;
    let (bin, rest) = args.split_first().ok_or_else(|| AdlError::unsupported(format!("{} has no command", app.name)))?;
    let mut child = Command::new(bin).args(rest).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0).spawn().map_err(|e| AdlError::unsupported(format!("{bin}: {e}")))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

// ---------------------------------------------------------------- clipboard

fn klipper<T: serde::de::DeserializeOwned + zbus::zvariant::Type>(method: &str, text: Option<&str>) -> Option<T> {
    let c = zbus::blocking::Connection::session().ok()?;
    let call = |body| c.call_method(Some("org.kde.klipper"), "/klipper", Some("org.kde.klipper.klipper"), method, body);
    let m = match text {
        Some(t) => c.call_method(Some("org.kde.klipper"), "/klipper", Some("org.kde.klipper.klipper"), method, &(t,)),
        None => call(&()),
    };
    m.ok()?.body().deserialize().ok()
}

fn tools(write: bool) -> Vec<Vec<&'static str>> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let mut v = vec![];
    if wayland {
        v.push(if write { vec!["wl-copy"] } else { vec!["wl-paste", "--no-newline", "--type", "text"] });
    }
    if std::env::var_os("DISPLAY").is_some() {
        v.push(if write { vec!["xclip", "-selection", "clipboard"] } else { vec!["xclip", "-selection", "clipboard", "-o"] });
        v.push(if write { vec!["xsel", "-b", "-i"] } else { vec!["xsel", "-b", "-o"] });
    }
    v
}

fn missing() -> AdlError {
    AdlError::unsupported("no clipboard here: needs KDE's Klipper, wl-clipboard, xclip or xsel")
}

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).exists()))
}

pub fn clipboard_read() -> Result<String> {
    if let Some(t) = klipper::<String>("getClipboardContents", None) {
        return Ok(t);
    }
    let tool = tools(false).into_iter().find(|t| on_path(t[0])).ok_or_else(missing)?;
    let out = Command::new(tool[0]).args(&tool[1..]).stdin(Stdio::null()).stderr(Stdio::null()).output().map_err(|e| AdlError::unsupported(e.to_string()))?;
    // These tools fail when the clipboard is empty or holds something that is not text.
    Ok(if out.status.success() { String::from_utf8_lossy(&out.stdout).into_owned() } else { String::new() })
}

pub fn clipboard_write(text: &str) -> Result<()> {
    if klipper::<()>("setClipboardContents", Some(text)).is_some() {
        return Ok(());
    }
    let tool = tools(true).into_iter().find(|t| on_path(t[0])).ok_or_else(missing)?;
    let fail = |e: std::io::Error| AdlError::unsupported(format!("{}: {e}", tool[0]));
    let mut p = Command::new(tool[0]).args(&tool[1..]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(fail)?;
    p.stdin.take().unwrap().write_all(text.as_bytes()).map_err(fail)?;
    match p.wait().map_err(fail)?.success() {
        true => Ok(()),
        false => Err(AdlError::unsupported(format!("{} could not set the clipboard", tool[0]))),
    }
}

pub fn clipboard_capabilities() -> Vec<CapabilityReport> {
    let ok = klipper::<String>("getClipboardContents", None).is_some() || tools(false).iter().any(|t| on_path(t[0]));
    [Capability::ClipboardRead, Capability::ClipboardWrite]
        .map(|capability| CapabilityReport {
            capability,
            availability: if ok { Availability::Available } else { Availability::Unsupported },
            backend: "linux-clipboard".into(),
            reason: if ok { "text only; needs its own grant".into() } else { missing().message },
            features: BTreeSet::new(),
        })
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entries() {
        let e = parse("[Desktop Entry]\nType=Application\nName=Kate\nExec=kate -b %U\n[Desktop Action x]\nName=Other\nExec=evil").unwrap();
        assert_eq!((e.name.as_str(), e.exec.as_str()), ("Kate", "kate -b %U"));
        for hidden in ["NoDisplay=true", "Hidden=true", "Terminal=true", "Type=Link"] {
            assert!(parse(&format!("[Desktop Entry]\nName=a\nExec=b\n{hidden}")).is_none(), "{hidden}");
        }
        assert_eq!(argv("kate -b %U"), ["kate", "-b"]);
        assert_eq!(argv(r#"env A="x y" "/opt/My App/run" --pct=50%% %f"#), ["env", "A=x y", "/opt/My App/run", "--pct=50%"]);
        assert_eq!(argv(r#"sh -c "echo \"hi\"; id""#), ["sh", "-c", "echo \"hi\"; id"]);
    }
}
