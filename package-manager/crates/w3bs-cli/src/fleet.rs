//! `w3bs fleet`: this machine as part of your fleet on w3bs.org/fleet.
//!
//! `w3bs fleet join` (signed in with `w3bs login`) makes a join token itself;
//! `w3bs fleet join <token>` enrolls the machine with a one-time token made on
//! w3bs.org/fleet and installs a systemd service running `w3bs fleet agent`, which reports
//! the machine's health every 30 seconds and runs the few actions the owner may queue from
//! the page. Actions are a fixed allowlist (refresh, update, restart-desktop), run only when
//! the machine joined with actions allowed; nothing else is ever executed. The machine's
//! own credential (an agent key) lives in `$XDG_CONFIG_HOME/w3bs/fleet.json` (0600).
//!
//! `w3bs fleet ls / run / rm` act on the whole fleet with the account from `w3bs login`.
//!
//! `w3bs fleet inventory import <file>` stores the account's OpenDevice inventory
//! (logicsrc.com/docs/opendevice) on w3bs.org: every device it runs, agent or not, with its
//! monthly cost. `w3bs fleet cost` lists the merged fleet and the monthly total; the server
//! reads the inventory with @profullstack/fleet.
//!
//! `w3bs fleet screen on` lets the owner watch this machine's desktop from the page; see
//! `screen.rs`. `w3bs fleet view <machine>` opens that page.
//!
//! Run commands: `w3bs fleet run "CMD" --on all|m1,m2` sends one shell command to many
//! machines. A machine runs it only when three things agree: the owner's request, the
//! machine's "Run commands" permission on w3bs.org/fleet (checked when queued and again when
//! handed out), and this machine's own opt-in, `w3bs fleet allow-exec on` (or `join
//! --allow-exec`), kept in fleet.json and enforced here. Without the local opt-in the agent
//! refuses, so a web account alone cannot run code on a machine that never agreed. The
//! command runs as `/bin/sh -c` under the agent's own user, never escalated.

use crate::auth;
use crate::screen::{self, Screen};
use serde_json::{Map, Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use w3bs_core::{Error, Result};

pub const UNIT: &str = "w3bs-fleet.service";
/// Actions the agent will run, and nothing else.
pub const ACTIONS: &[&str] = &["refresh", "update", "restart-desktop"];
/// The longest command, the most seconds it may run, and the tail of stdout and of stderr kept.
pub const EXEC_COMMAND_LIMIT: usize = 4096;
pub const EXEC_MAX_TIMEOUT: u64 = 600;
pub const EXEC_DEFAULT_TIMEOUT: u64 = 60;
pub const EXEC_OUTPUT_LIMIT: usize = 64 * 1024;
/// The server takes JSON bodies up to 256 KB; a result is shrunk to fit under this.
const RESULT_BODY_LIMIT: usize = 240 * 1024;
/// Exit code of `w3bs fleet agent` when the server no longer knows this machine; the unit
/// does not restart on it.
pub const EXIT_REMOVED: i32 = 3;
const OUTPUT_LIMIT: usize = 16 * 1024;
const UPDATE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const ACTION_TIMEOUT: Duration = Duration::from_secs(120);

fn http() -> reqwest::Client {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(20)).build().expect("http client")
}

// ------------------------------------------------------------------ local config

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub origin: String,
    pub machine_id: String,
    pub agent_key: String,
    pub name: String,
    pub allow_actions: bool,
    pub interval: u64,
    /// Screen sharing, set on this machine only (`w3bs fleet screen on|off`).
    pub screen: Option<Screen>,
    /// Run commands sent from w3bs.org/fleet, set on this machine only
    /// (`w3bs fleet allow-exec on|off`, or `join --allow-exec`). Off when absent.
    pub allow_exec: bool,
}

impl Config {
    fn to_json(&self) -> Value {
        json!({
            "origin": self.origin,
            "machine_id": self.machine_id,
            "agent_key": self.agent_key,
            "name": self.name,
            "allow_actions": self.allow_actions,
            "interval": self.interval,
            "screen": self.screen.as_ref().map(Screen::to_json),
            "allow_exec": self.allow_exec,
        })
    }
    fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            origin: v["origin"].as_str()?.to_owned(),
            machine_id: v["machine_id"].as_str()?.to_owned(),
            agent_key: v["agent_key"].as_str()?.to_owned(),
            name: v["name"].as_str().unwrap_or_default().to_owned(),
            allow_actions: v["allow_actions"].as_bool().unwrap_or(false),
            interval: clamp_interval(v["interval"].as_u64()),
            screen: Screen::from_json(&v["screen"]),
            allow_exec: v["allow_exec"].as_bool().unwrap_or(false),
        })
    }
}

/// `$XDG_CONFIG_HOME/w3bs/fleet.json`, next to auth.json.
pub fn config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    Ok(auth::auth_path()?.with_file_name("fleet.json"))
}

pub fn load_config(path: &Path) -> Result<Option<Config>> {
    match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str::<Value>(&s)
            .ok()
            .and_then(|v| Config::from_json(&v))
            .map(Some)
            .ok_or_else(|| Error::preflight("FLEET_FILE", format!("{} is not a fleet config; run `w3bs fleet leave` or remove it", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::preflight("FLEET_FILE", format!("{}: {e}", path.display()))),
    }
}

fn require_config(path: &Path) -> Result<Config> {
    load_config(path)?.ok_or_else(|| Error::package("NOT_IN_FLEET", "This machine has not joined a fleet. Get a join command on w3bs.org/fleet, then run: w3bs fleet join <token> (or: w3bs login, then w3bs fleet join)"))
}

/// Atomic write (temp file + rename), file 0600, directory 0700.
pub fn save_config(path: &Path, c: &Config) -> Result<()> {
    let io = |e: std::io::Error| Error::preflight("FLEET_FILE", format!("{}: {e}", path.display()));
    let dir = path.parent().ok_or_else(|| Error::preflight("FLEET_FILE", "fleet file has no directory"))?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).map_err(io)?;
    let tmp = dir.join(format!(".fleet.json.{}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let result = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(serde_json::to_string_pretty(&c.to_json()).expect("json").as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(io)
}

/// The server's interval, kept between 10 seconds and 5 minutes (30 when absent).
pub fn clamp_interval(v: Option<u64>) -> u64 {
    v.unwrap_or(30).clamp(10, 300)
}

// ------------------------------------------------------------------ machine info

/// (total, available) bytes from /proc/meminfo.
pub fn parse_meminfo(s: &str) -> Option<(u64, u64)> {
    let field = |name: &str| {
        s.lines().find_map(|l| {
            let rest = l.strip_prefix(name)?.strip_prefix(':')?;
            rest.split_whitespace().next()?.parse::<u64>().ok().map(|kb| kb * 1024)
        })
    };
    Some((field("MemTotal")?, field("MemAvailable")?))
}

pub fn parse_loadavg(s: &str) -> Option<[f64; 3]> {
    let mut it = s.split_whitespace().map(|x| x.parse::<f64>().ok());
    Some([it.next()??, it.next()??, it.next()??])
}

/// PRETTY_NAME from /etc/os-release, unquoted.
pub fn parse_os_release(s: &str) -> Option<String> {
    s.lines().find_map(|l| {
        let v = l.strip_prefix("PRETTY_NAME=")?.trim();
        let v = v.strip_prefix('"').and_then(|x| x.strip_suffix('"')).unwrap_or(v);
        (!v.is_empty()).then(|| v.to_owned())
    })
}

pub fn parse_uptime(s: &str) -> Option<u64> {
    s.split_whitespace().next()?.parse::<f64>().ok().map(|f| f as u64)
}

fn read(p: &str) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

fn command_out(program: &str, args: &[&str]) -> Option<String> {
    let o = std::process::Command::new(program).args(args).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_owned()).filter(|s| !s.is_empty())
}

#[cfg(unix)]
pub(crate) fn disk(mount: &str) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(mount).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid NUL-terminated path and st is a properly sized out-parameter.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let frsize = if st.f_frsize > 0 { st.f_frsize as u64 } else { st.f_bsize as u64 };
    Some((st.f_blocks as u64 * frsize, st.f_bavail as u64 * frsize))
}
#[cfg(not(unix))]
#[allow(dead_code)]
pub(crate) fn disk(_: &str) -> Option<(u64, u64)> {
    None
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
}

/// What the agent reports. Fields this platform cannot provide are left out. `exec` says this
/// machine opted in to Run commands (the server shows it; the agent still enforces it).
pub fn collect_info(screen: Option<&Screen>, exec: bool) -> Value {
    let mut m = Map::new();
    let hostname = read("/proc/sys/kernel/hostname").map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).or_else(|| command_out("hostname", &[]));
    if let Some(h) = hostname {
        m.insert("hostname".into(), h.into());
    }
    let os = read("/etc/os-release").and_then(|s| parse_os_release(&s)).or_else(|| {
        if cfg!(target_os = "macos") {
            command_out("sw_vers", &["-productVersion"]).map(|v| format!("macOS {v}"))
        } else {
            None
        }
    });
    if let Some(os) = os {
        m.insert("os".into(), os.into());
    }
    let kernel = read("/proc/sys/kernel/osrelease").map(|s| s.trim().to_owned()).or_else(|| command_out("uname", &["-r"]));
    if let Some(k) = kernel {
        m.insert("kernel".into(), k.into());
    }
    m.insert("arch".into(), std::env::consts::ARCH.into());
    if let Ok(n) = std::thread::available_parallelism() {
        m.insert("cpus".into(), n.get().into());
    }
    if let Some(u) = read("/proc/uptime").and_then(|s| parse_uptime(&s)) {
        m.insert("uptime_s".into(), u.into());
    }
    if let Some(l) = read("/proc/loadavg").and_then(|s| parse_loadavg(&s)) {
        m.insert("load".into(), json!(l));
    }
    if let Some((total, available)) = read("/proc/meminfo").and_then(|s| parse_meminfo(&s)) {
        m.insert("mem".into(), json!({ "total": total, "available": available }));
    }
    if let Some((total, available)) = disk("/") {
        m.insert("disk".into(), json!({ "mount": "/", "total": total, "available": available }));
    }
    // 0.1.30+: attached volumes (extra disks mounted next to the root filesystem). Always sent,
    // empty when there are none, so the server can tell "none" from an agent too old to look.
    m.insert("volumes".into(), Value::Array(crate::volumes::collect().iter().map(crate::volumes::Volume::to_json).collect()));
    m.insert("w3bs_version".into(), env!("CARGO_PKG_VERSION").into());
    let installed = on_path("w3bs-desktop") || home().is_some_and(|h| h.join(".local/bin/w3bs-desktop").is_file());
    let active = command_out("systemctl", &["--user", "is-active", "w3bs-desktop.service"]).is_some_and(|s| s == "active");
    m.insert("desktop".into(), json!({ "installed": installed, "active": active }));
    if let Ok(u) = std::env::var("USER") {
        m.insert("user".into(), u.into());
    }
    if let Some(s) = screen {
        m.insert("screen".into(), screen::info(s));
    }
    // This agent streams output live and can run the DiskPush cleaner (w3bs 0.1.26+); both
    // remote tasks ride on the same local opt-in as Run commands.
    m.insert("stream".into(), true.into());
    if exec {
        m.insert("exec".into(), true.into());
        m.insert("clean".into(), true.into());
        // 0.1.29+: `clean-run`, a one-step `diskpush clean run --apply` of every eligible item.
        m.insert("clean_run".into(), true.into());
    }
    Value::Object(m)
}

// ------------------------------------------------------------------ actions

/// What an action resolved to; the runner below executes only these shapes.
#[derive(Debug, PartialEq)]
pub enum Plan {
    /// Send a heartbeat now.
    Refresh,
    /// Run this exact program with these exact arguments.
    Run { program: String, args: Vec<String>, timeout: Duration },
    /// Refused, with the reason reported back as the failure output.
    Reject(String),
}

/// The allowlist. `exe` is this w3bs binary.
pub fn plan(allow_actions: bool, action: &str, exe: &str) -> Plan {
    if !ACTIONS.contains(&action) {
        return Plan::Reject(format!("unknown action {action:?}; allowed: {}", ACTIONS.join(", ")));
    }
    if !allow_actions {
        return Plan::Reject("actions not allowed on this machine".into());
    }
    match action {
        "refresh" => Plan::Refresh,
        "update" => Plan::Run { program: exe.into(), args: vec!["update".into(), "--yes".into(), "--non-interactive".into()], timeout: UPDATE_TIMEOUT },
        "restart-desktop" => Plan::Run { program: "systemctl".into(), args: vec!["--user".into(), "restart".into(), "w3bs-desktop.service".into()], timeout: ACTION_TIMEOUT },
        _ => unreachable!("checked against ACTIONS"),
    }
}

/// The result posted back: ("done" | "failed", output), plus whether to heartbeat now.
#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub status: &'static str,
    pub output: String,
    pub refresh: bool,
}

/// Plan and run one action. `runner(program, args, timeout)` returns (success, output).
pub fn dispatch<R>(allow_actions: bool, action: &str, exe: &str, mut runner: R) -> Outcome
where
    R: FnMut(&str, &[String], Duration) -> (bool, String),
{
    match plan(allow_actions, action, exe) {
        Plan::Refresh => Outcome { status: "done", output: "ok".into(), refresh: true },
        Plan::Reject(why) => Outcome { status: "failed", output: why, refresh: false },
        Plan::Run { program, args, timeout } => {
            let (ok, out) = runner(&program, &args, timeout);
            Outcome { status: if ok { "done" } else { "failed" }, output: tail(&out, OUTPUT_LIMIT), refresh: false }
        }
    }
}

/// The last `limit` bytes, cut on a character boundary.
pub fn tail(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_owned();
    }
    let mut start = s.len() - limit;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &s[start..])
}

/// Run a program with a deadline, capturing stdout then stderr.
fn run_with_timeout(program: &str, args: &[String], timeout: Duration) -> (bool, String) {
    use std::process::{Command, Stdio};
    let mut child = match Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => return (false, format!("could not run {program}: {e}")),
    };
    let mut so = child.stdout.take().expect("piped");
    let mut se = child.stderr.take().expect("piped");
    let ho = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        b
    });
    let he = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b);
        b
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => break None,
        }
    };
    let mut out = String::from_utf8_lossy(&ho.join().unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&he.join().unwrap_or_default()).into_owned();
    if !err.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&err);
    }
    match status {
        Some(s) => (s.success(), out),
        None => (false, format!("{out}\n(timed out after {}s)", timeout.as_secs())),
    }
}

// ------------------------------------------------------------------ run commands

/// What `exec` resolves to: `/bin/sh -c <command>` as this user, or a refusal.
pub fn plan_exec(allow_exec: bool, command: &str, timeout: Option<u64>) -> Plan {
    if !allow_exec {
        return Plan::Reject("Run commands is not allowed on this machine. To allow it, run on the machine: w3bs fleet allow-exec on".into());
    }
    if command.trim().is_empty() {
        return Plan::Reject("empty command".into());
    }
    if command.len() > EXEC_COMMAND_LIMIT {
        return Plan::Reject(format!("command longer than {EXEC_COMMAND_LIMIT} bytes"));
    }
    if command.contains('\0') {
        return Plan::Reject("command contains NUL".into());
    }
    let secs = timeout.unwrap_or(EXEC_DEFAULT_TIMEOUT).clamp(1, EXEC_MAX_TIMEOUT);
    Plan::Run { program: "/bin/sh".into(), args: vec!["-c".into(), command.into()], timeout: Duration::from_secs(secs) }
}

/// What one command left behind.
#[derive(Debug, Default, PartialEq)]
pub struct Captured {
    /// The exit status; a signal reads as 128 + its number; None when it could not run or timed out.
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// The owner cancelled it (Fleet run cancel) and it was killed.
    pub cancelled: bool,
}

/// The result posted back for an `exec` action: status, exit code, stdout, stderr (each the
/// last EXEC_OUTPUT_LIMIT bytes) and, when refused, the reason.
pub fn exec_result<R>(allow_exec: bool, command: &str, timeout: Option<u64>, mut runner: R) -> Value
where
    R: FnMut(&str, &[String], Duration) -> Captured,
{
    match plan_exec(allow_exec, command, timeout) {
        Plan::Run { program, args, timeout } => {
            let c = runner(&program, &args, timeout);
            let reason = if c.cancelled {
                "cancelled by the owner".to_owned()
            } else if c.timed_out {
                format!("timed out after {}s; killed", timeout.as_secs())
            } else if c.exit_code.is_none() {
                c.stderr.clone()
            } else {
                String::new()
            };
            fit_result(json!({
                "status": if c.exit_code == Some(0) { "done" } else { "failed" },
                "exit_code": c.exit_code,
                "stdout": tail(&c.stdout, EXEC_OUTPUT_LIMIT),
                "stderr": tail(&c.stderr, EXEC_OUTPUT_LIMIT),
                "reason": reason,
            }))
        }
        Plan::Reject(why) => json!({ "status": "failed", "exit_code": null, "stdout": "", "stderr": "", "reason": why, "output": why }),
        Plan::Refresh => unreachable!("exec never plans a refresh"),
    }
}

/// Shrink stdout and stderr until the JSON body fits what the server accepts (control
/// characters can grow several times when escaped).
fn fit_result(mut v: Value) -> Value {
    let mut limit = EXEC_OUTPUT_LIMIT;
    while serde_json::to_string(&v).map(|t| t.len()).unwrap_or(0) > RESULT_BODY_LIMIT && limit > 1024 {
        limit /= 2;
        for k in ["stdout", "stderr"] {
            let cut = tail(v[k].as_str().unwrap_or_default(), limit);
            v[k] = cut.into();
        }
    }
    v
}

/// Keeps the last `limit` bytes written to it (it grows to twice that before trimming).
struct TailBuf {
    buf: Vec<u8>,
    limit: usize,
    cut: bool,
}

impl TailBuf {
    fn push(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
        if self.buf.len() > self.limit * 2 {
            let drop = self.buf.len() - self.limit;
            self.buf.drain(..drop);
            self.cut = true;
        }
    }
    fn text(&self) -> String {
        let s = String::from_utf8_lossy(&self.buf);
        let t = tail(s.trim_start_matches('\u{fffd}'), self.limit);
        if self.cut && !t.starts_with('…') { format!("…{t}") } else { t }
    }
}

/// Run a program in its own process group with a deadline, keeping the tail of stdout and
/// stderr separately. On timeout the whole group is killed, so `sh -c` children go too.
/// A command that exits but leaves a background process holding its output is not waited
/// for beyond a short grace period.
#[cfg(test)]
pub fn run_capture(program: &str, args: &[String], timeout: Duration, limit: usize) -> Captured {
    run_capture_with(program, args, timeout, [limit, limit], None)
}

/// Where live output goes while a command runs, and the owner's cancel switch.
#[derive(Clone)]
pub struct Sink {
    pub tx: tokio::sync::mpsc::UnboundedSender<(bool, Vec<u8>)>,
    pub cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Also stream stdout (the cleaner prints its JSON there, which is not worth streaming).
    pub stdout: bool,
}

/// `run_capture`, keeping `limits` = [stdout, stderr] bytes, copying each chunk to `sink` as
/// it arrives and killing the process group when the sink's cancel switch flips.
pub fn run_capture_with(program: &str, args: &[String], timeout: Duration, limits: [usize; 2], sink: Option<Sink>) -> Captured {
    run_capture_env(program, args, timeout, limits, sink, None)
}

/// `run_capture_with` with PATH set to `path` for the child.
pub fn run_capture_env(program: &str, args: &[String], timeout: Duration, limits: [usize; 2], sink: Option<Sink>, path: Option<&str>) -> Captured {
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex, mpsc};
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(p) = path {
        cmd.env("PATH", p);
    }
    if let Some(h) = home().filter(|h| h.is_dir()) {
        cmd.current_dir(h);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Captured { stderr: format!("could not run {program}: {e}"), ..Default::default() },
    };
    let (tx, rx) = mpsc::channel::<()>();
    let mut bufs = Vec::new();
    let pipes: [Box<dyn Read + Send>; 2] = [Box::new(child.stdout.take().expect("piped")), Box::new(child.stderr.take().expect("piped"))];
    for (i, mut pipe) in pipes.into_iter().enumerate() {
        let buf = Arc::new(Mutex::new(TailBuf { buf: Vec::new(), limit: limits[i], cut: false }));
        bufs.push(buf.clone());
        let done = tx.clone();
        let live = sink.clone().filter(|s| i == 1 || s.stdout);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Some(s) = &live {
                            let _ = s.tx.send((i == 1, chunk[..n].to_vec()));
                        }
                        if let Ok(mut b) = buf.lock() {
                            b.push(&chunk[..n]);
                        }
                    }
                }
            }
            let _ = done.send(());
        });
    }
    drop(tx);
    let deadline = std::time::Instant::now() + timeout;
    let cancel = sink.as_ref().map(|s| s.cancel.clone());
    let mut cancelled = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if std::time::Instant::now() >= deadline || cancel.as_ref().is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) => {
                cancelled = std::time::Instant::now() < deadline;
                // SAFETY: kill(2) with a negative pid signals the child's own process group,
                // which process_group(0) created for it; no memory is involved.
                #[cfg(unix)]
                let _ = unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => break None,
        }
    };
    let grace = std::time::Instant::now() + Duration::from_secs(2);
    for _ in 0..2 {
        let left = grace.saturating_duration_since(std::time::Instant::now());
        if rx.recv_timeout(left).is_err() {
            break;
        }
    }
    let text = |b: &Arc<Mutex<TailBuf>>| b.lock().map(|b| b.text()).unwrap_or_default();
    let (stdout, mut stderr) = (text(&bufs[0]), text(&bufs[1]));
    let exit_code = status.and_then(exit_code_of);
    if status.is_none() {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        if cancelled {
            stderr.push_str("(cancelled by the owner; killed)");
        } else {
            stderr.push_str(&format!("(timed out after {}s; killed)", timeout.as_secs()));
        }
    }
    Captured { exit_code, stdout, stderr, timed_out: status.is_none() && !cancelled, cancelled }
}

#[cfg(unix)]
fn exit_code_of(s: std::process::ExitStatus) -> Option<i32> {
    s.code().or_else(|| std::os::unix::process::ExitStatusExt::signal(&s).map(|sig| 128 + sig))
}
#[cfg(not(unix))]
fn exit_code_of(s: std::process::ExitStatus) -> Option<i32> {
    s.code()
}

// ------------------------------------------------------------------ live output + disk clean

/// The most live output one action streams (the server keeps the newest part for viewers).
const STREAM_LIMIT: usize = 8 * 1024 * 1024;
const CLEAN_TIMEOUT: Duration = Duration::from_secs(1800);
const CLEAN_JSON_LIMIT: usize = 16 * 1024 * 1024;

/// Posts what `rx` receives to /api/fleet/actions/<id>/output about every 300 ms (and an empty
/// batch every few seconds, so a quiet command still hears a cancel), until `rx` closes.
pub async fn pump_output(client: reqwest::Client, origin: String, key: String, id: String, mut rx: tokio::sync::mpsc::UnboundedReceiver<(bool, Vec<u8>)>, cancel: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    let url = format!("{origin}/api/fleet/actions/{id}/output");
    let mut sent = 0usize;
    let mut open = true;
    let mut quiet = 0u32;
    // Bytes held back until a UTF-8 character is complete, per stream.
    let mut carry: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
    while open {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut batch: Vec<(bool, Vec<u8>)> = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(c) => batch.push(c),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    open = false;
                    break;
                }
            }
        }
        let mut chunks = Vec::new();
        for (err, bytes) in batch {
            let i = usize::from(err);
            carry[i].extend_from_slice(&bytes);
            let cut = match std::str::from_utf8(&carry[i]) {
                Ok(_) => carry[i].len(),
                Err(e) if e.error_len().is_none() => e.valid_up_to(),
                Err(_) => carry[i].len(),
            };
            let text = String::from_utf8_lossy(&carry[i][..cut]).into_owned();
            carry[i].drain(..cut);
            if text.is_empty() || sent >= STREAM_LIMIT {
                continue;
            }
            sent += text.len();
            chunks.push(json!({ "stream": if err { "stderr" } else { "stdout" }, "data": text }));
            if sent >= STREAM_LIMIT {
                chunks.push(json!({ "stream": "stderr", "data": "\n(w3bs: live output stopped at 8 MB; the run continues)\n" }));
            }
        }
        if !open {
            for (i, rest) in carry.iter().enumerate() {
                if !rest.is_empty() {
                    chunks.push(json!({ "stream": if i == 1 { "stderr" } else { "stdout" }, "data": String::from_utf8_lossy(rest) }));
                }
            }
        }
        quiet += 1;
        if chunks.is_empty() && quiet < 10 && open {
            continue;
        }
        quiet = 0;
        if let Ok((200, v)) = call(&client, reqwest::Method::POST, &url, Some(&key), Some(&json!({ "chunks": chunks }))).await
            && v["cancel"] == true
        {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// PATH for user tools when the agent runs as a service: systemd gives it only the system
/// directories, while node (which diskpush's CLI needs) usually lives in a version manager.
pub fn tool_path() -> String {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(h) = home() {
        dirs.push(h.join(".local/bin"));
        dirs.push(h.join(".local/share/mise/shims"));
        dirs.push(h.join(".volta/bin"));
        dirs.push(h.join(".asdf/shims"));
        dirs.push(h.join(".bun/bin"));
        // The newest node under mise and nvm, in case their shims are not set up.
        for base in [h.join(".local/share/mise/installs/node"), h.join(".nvm/versions/node")] {
            if let Ok(rd) = std::fs::read_dir(&base) {
                let mut v: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path().join("bin"))).filter(|p| p.join("node").is_file()).collect();
                v.sort_by_key(|p| {
                    let name = p.parent().and_then(|x| x.file_name()).map(|n| n.to_string_lossy().trim_start_matches('v').to_owned()).unwrap_or_default();
                    name.split('.').map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>()
                });
                if let Some(last) = v.pop() {
                    dirs.push(last);
                }
            }
        }
    }
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    let mut all: Vec<String> = dirs.into_iter().filter(|d| d.is_dir()).map(|d| d.display().to_string()).collect();
    if let Ok(p) = std::env::var("PATH") {
        all.extend(p.split(':').map(str::to_owned));
    }
    let mut seen = std::collections::HashSet::new();
    all.retain(|d| !d.is_empty() && seen.insert(d.clone()));
    all.join(":")
}

/// The diskpush binary: on PATH, or where its installer puts it.
fn find_diskpush() -> Option<String> {
    if on_path("diskpush") {
        return Some("diskpush".into());
    }
    home().map(|h| h.join(".local/bin/diskpush")).filter(|p| p.is_file()).map(|p| p.display().to_string())
}

/// DiskPush's attached volumes (a report's `attachedVolumes`): mount, device, size, free
/// space, and the top-level directories that are off limits on each. Bounded like the rest.
fn compact_volumes(v: &Value) -> Vec<Value> {
    v.as_array()
        .map(|a| {
            a.iter()
                .take(crate::volumes::MAX_VOLUMES)
                .map(|x| {
                    let kept: Vec<Value> = x["kept"].as_array().map(|k| k.iter().take(64).cloned().collect()).unwrap_or_default();
                    json!({ "mount": x["mount"], "device": x["device"], "fs": x["fs"], "sizeBytes": x["sizeBytes"], "availBytes": x["availBytes"], "large": x["large"], "kept": kept })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What a clean freed, in one line: the total, then each filesystem that freed something
/// with its free space before and after (`volumes`, from diskpush 0.19; older ones give the
/// total only).
pub fn freed_summary(v: &Value) -> String {
    let gb = |x: &Value| x.as_f64().map(|b| format!("{:.2} GB", b / 1e9)).unwrap_or_else(|| "?".into());
    let mut line = format!("freed about {}", gb(&Value::from(v["freedBytes"].as_f64().unwrap_or(0.0))));
    for x in v["volumes"].as_array().into_iter().flatten().take(crate::volumes::MAX_VOLUMES + 2) {
        let Some(mount) = x["mount"].as_str() else { continue };
        if x["attached"] != true && x["freedBytes"].as_f64().unwrap_or(0.0) <= 0.0 {
            continue;
        }
        line.push_str(&format!("; {}: freed {} ({} -> {} free)", mount.chars().take(256).collect::<String>(), gb(&x["freedBytes"]), gb(&x["beforeAvailBytes"]), gb(&x["afterAvailBytes"])));
    }
    line
}

/// What the page needs from a DiskPush report: the filesystems, the attached volumes, every
/// item with its safety class, reason and the volume it is on, the totals and the plan. The
/// full report (top directories, writers, growth) stays on the machine.
pub fn compact_report(v: &Value) -> Value {
    let items: Vec<Value> = v["items"]
        .as_array()
        .map(|a| {
            a.iter()
                .take(500)
                .map(|i| {
                    json!({
                        "id": i["id"], "title": i["title"], "path": i["path"], "category": i["category"],
                        "bytes": i["bytes"], "upTo": i["upTo"], "safety": i["safety"], "eligible": i["eligible"],
                        "why": i["why"], "suggested": i["suggested"], "volume": i["volume"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "target": v["target"], "at": v["at"], "filesystems": v["filesystems"], "attachedVolumes": compact_volumes(&v["attachedVolumes"]), "items": items,
        "totals": v["totals"], "plan": v["plan"],
        "warnings": v["warnings"].as_array().map(|w| w.iter().take(20).cloned().collect::<Vec<_>>()).unwrap_or_default(),
        "docker": v["docker"],
    })
}

/// Run the cleaner for a `clean-report`, `clean-apply` or `clean-run` action. `ids` (apply)
/// are the server's pick of the latest report's safe items; `clean-run` frees every
/// eligible (non-human) item diskpush finds now, in one step. It re-checks every guard anyway.
pub fn clean_result(allow: bool, kind: &str, ids: &[String], exe: &str, sink: Option<Sink>) -> Value {
    let fail = |why: String| json!({ "status": "failed", "exit_code": null, "stdout": "", "stderr": "", "reason": why, "output": why });
    if !allow {
        return fail("Disk clean is not allowed on this machine. To allow remote tasks, run on the machine: w3bs fleet allow-exec on".into());
    }
    if kind == "clean-apply" && (ids.is_empty() || ids.iter().any(|i| i.is_empty() || i.starts_with('-') || i.contains(',') || i.len() > 200)) {
        return fail("no valid item ids to clean".into());
    }
    let say = |text: &str| {
        if let Some(s) = &sink {
            let _ = s.tx.send((true, format!("w3bs: {text}\n").into_bytes()));
        }
    };
    let dp = match find_diskpush() {
        Some(p) => p,
        None => {
            say("diskpush is not installed; installing it with w3bs install diskpush.com/diskpush");
            let c = run_capture_with(exe, &["install".into(), "diskpush.com/diskpush".into(), "--yes".into(), "--non-interactive".into()], Duration::from_secs(600), [EXEC_OUTPUT_LIMIT; 2], sink.clone().map(|s| Sink { stdout: true, ..s }));
            match find_diskpush() {
                Some(p) => p,
                None => return fail(format!("could not install diskpush (exit {:?}): {}", c.exit_code, tail(&c.stderr, 2000))),
            }
        }
    };
    let mut args: Vec<String> = vec!["clean".into()];
    if kind == "clean-report" {
        args.extend(["report".into(), "--json".into()]);
        say("diskpush clean report: reading the disk (this can take a few minutes on a big or busy machine)");
    } else if kind == "clean-run" {
        args.extend(["run".into(), "--apply".into(), "--json".into()]);
        say("diskpush clean run --apply: finding and freeing every eligible item (this can take a few minutes)");
    } else {
        args.extend(["run".into(), "--apply".into(), "--ids".into(), ids.join(","), "--json".into()]);
        say(&format!("diskpush clean run --apply: {} safe item(s)", ids.len()));
    }
    let path = tool_path();
    let c = run_capture_env(&dp, &args, CLEAN_TIMEOUT, [CLEAN_JSON_LIMIT, EXEC_OUTPUT_LIMIT], sink, Some(&path));
    let parsed: Option<Value> = serde_json::from_str(c.stdout.trim()).ok();
    let (report, summary) = match (&parsed, kind) {
        (Some(v), "clean-report") => {
            let r = compact_report(v);
            let safe: Vec<&Value> = r["items"].as_array().map(|a| a.iter().filter(|i| i["safety"] == "safe" && i["eligible"] == true).collect()).unwrap_or_default();
            let bytes: f64 = safe.iter().filter_map(|i| i["bytes"].as_f64()).sum();
            let n = r["items"].as_array().map(Vec::len).unwrap_or(0);
            let line = format!("{n} item(s) found; {} safe to free now, about {:.1} GB", safe.len(), bytes / 1e9);
            (Some(r), line)
        }
        (Some(v), _) => {
            let volumes: Vec<Value> = v["volumes"].as_array().map(|a| a.iter().take(crate::volumes::MAX_VOLUMES + 2).cloned().collect()).unwrap_or_default();
            (Some(json!({ "freedBytes": v["freedBytes"], "volumes": volumes, "results": v["results"], "stopped": v["stopped"], "locked": v["locked"], "ids": ids })), freed_summary(v))
        }
        (None, _) => (None, String::new()),
    };
    let ok = c.exit_code == Some(0) && report.is_some();
    let reason = if c.cancelled {
        "cancelled by the owner".to_owned()
    } else if c.timed_out {
        format!("timed out after {}s; killed", CLEAN_TIMEOUT.as_secs())
    } else if report.is_none() && c.stderr.contains("node 24") {
        "diskpush needs Node.js 24 or newer on this machine (for example: mise use -g node@24), then run the report again".to_owned()
    } else if report.is_none() {
        format!("diskpush gave no report (exit {})", c.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "none".into()))
    } else {
        String::new()
    };
    let mut v = json!({
        "status": if ok { "done" } else { "failed" },
        "exit_code": c.exit_code,
        "stdout": summary,
        "stderr": tail(&c.stderr, EXEC_OUTPUT_LIMIT),
        "reason": reason,
    });
    if let Some(r) = report {
        v["report"] = r;
    }
    v
}

// ------------------------------------------------------------------ systemd

/// The unit text. A system unit when installed as root, else a user unit. Restart=always:
/// systemd counts a SIGTERM death as clean, so on-failure left agents dead after a stray
/// kill; exit 3 (removed from the fleet) still stops it for good.
pub fn unit_text(exe: &str, config: &Path, system: bool) -> String {
    let wanted = if system { "multi-user.target" } else { "default.target" };
    format!(
        "[Unit]\nDescription=W3BS fleet agent (reports this machine to w3bs.org/fleet)\nWants=network-online.target\nAfter=network-online.target\n\n[Service]\nExecStart={exe} fleet agent --config {config}\nRestart=always\nRestartSec=10\nRestartPreventExitStatus={EXIT_REMOVED}\n\n[Install]\nWantedBy={wanted}\n",
        config = config.display(),
    )
}

#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}
#[cfg(not(unix))]
fn is_root() -> bool {
    false
}

fn system_unit_path() -> PathBuf {
    PathBuf::from("/etc/systemd/system").join(UNIT)
}

fn user_unit_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()).map(PathBuf::from).or_else(|| home().map(|h| h.join(".config")))?;
    Some(base.join("systemd/user").join(UNIT))
}

/// This binary at a path that survives `w3bs update`: ~/.local/bin/w3bs when present.
pub(crate) fn stable_exe() -> String {
    if let Some(p) = home().map(|h| h.join(".local/bin/w3bs")).filter(|p| p.exists()) {
        return p.display().to_string();
    }
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "w3bs".into())
}

fn systemctl(system: bool, args: &[&str]) -> std::result::Result<(), String> {
    let mut cmd = std::process::Command::new("systemctl");
    if !system {
        cmd.arg("--user");
    }
    match cmd.args(args).stdin(std::process::Stdio::null()).output() {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

/// Install and start the agent service. Returns notes for the user (empty when all is well).
fn install_service(config: &Path) -> std::result::Result<Vec<String>, String> {
    let system = is_root();
    if systemctl(system, &["show-environment"]).is_err() {
        return Err("systemd is not available here".into());
    }
    let path = if system { system_unit_path() } else { user_unit_path().ok_or("HOME is not set")? };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&path, unit_text(&stable_exe(), config, system)).map_err(|e| format!("{}: {e}", path.display()))?;
    systemctl(system, &["daemon-reload"])?;
    systemctl(system, &["enable", UNIT])?;
    systemctl(system, &["restart", UNIT])?;
    let mut notes = Vec::new();
    if !system {
        let user = std::env::var("USER").unwrap_or_default();
        let linger = std::process::Command::new("loginctl").args(["enable-linger", &user]).stdin(std::process::Stdio::null()).output();
        if !matches!(linger, Ok(o) if o.status.success()) {
            notes.push(format!("the agent stops when you log out; ask an admin to run: loginctl enable-linger {user}"));
        }
    }
    Ok(notes)
}

/// Stop, disable and delete whichever unit is installed. Returns what was removed.
fn remove_service() -> Vec<String> {
    let mut removed = Vec::new();
    for (system, path) in [(true, Some(system_unit_path())), (false, user_unit_path())] {
        let Some(path) = path else { continue };
        if !path.exists() || (system && !is_root()) {
            continue;
        }
        let _ = systemctl(system, &["disable", "--now", UNIT]);
        if std::fs::remove_file(&path).is_ok() {
            let _ = systemctl(system, &["daemon-reload"]);
            removed.push(path.display().to_string());
        }
    }
    removed
}

// ------------------------------------------------------------------ HTTP

/// POST/GET/DELETE with optional bearer; returns (status, JSON body or Null).
async fn call(client: &reqwest::Client, method: reqwest::Method, url: &str, bearer: Option<&str>, body: Option<&Value>) -> Result<(u16, Value)> {
    let mut req = client.request(method, url);
    if let Some(b) = bearer {
        req = req.bearer_auth(b);
    }
    if let Some(body) = body {
        req = req.json(body);
    }
    let resp = req.send().await.map_err(|e| Error::package("FLEET_UNAVAILABLE", format!("{url}: {e}")).retryable())?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
}

fn server_error(code: &'static str, status: u16, body: &Value) -> Error {
    let msg = body["error"]["message"].as_str().or_else(|| body["error"].as_str()).map(str::to_owned).unwrap_or_else(|| format!("the server answered {status}"));
    Error::package(code, msg)
}

// ------------------------------------------------------------------ commands

pub async fn join(origin: &str, token: Option<&str>, name: Option<&str>, no_service: bool, screen: Option<Screen>, allow_exec: bool) -> Result<Value> {
    let path = config_path(None)?;
    if let Some(c) = load_config(&path)? {
        return Err(Error::usage("ALREADY_JOINED", format!("This machine is already in a fleet as {} on {}. Run `w3bs fleet leave` first.", c.name, c.origin)));
    }
    let client = http();
    // No token: the account signed in on this machine (`w3bs login`) makes one for it, so
    // nobody has to copy an fj_ token from another screen.
    let mut owner = None;
    let token = match token {
        Some(t) => t.to_owned(),
        None => {
            let bearer = auth::access_token(origin).await?;
            let ask = json!({ "name": name.unwrap_or_default(), "allowActions": true, "allowExec": allow_exec });
            let (status, v) = call(&client, reqwest::Method::POST, &format!("{origin}/api/fleet/tokens"), Some(&bearer), Some(&ask)).await?;
            if status != 200 {
                return Err(server_error("FLEET_TOKEN_FAILED", status, &v));
            }
            let t = v["token"].as_str().ok_or_else(|| Error::package("FLEET_TOKEN_FAILED", "the server sent no join token"))?.to_owned();
            owner = Some(bearer);
            t
        }
    };
    let mut body = json!({ "token": token, "info": collect_info(screen.as_ref(), allow_exec) });
    if let Some(n) = name {
        body["name"] = n.into();
    }
    let (status, v) = call(&client, reqwest::Method::POST, &format!("{origin}/api/fleet/join"), None, Some(&body)).await?;
    if status != 200 {
        return Err(server_error("FLEET_JOIN_FAILED", status, &v));
    }
    let c = Config {
        origin: origin.to_owned(),
        machine_id: v["machine_id"].as_str().ok_or_else(|| Error::package("FLEET_JOIN_FAILED", "the server sent no machine_id"))?.to_owned(),
        agent_key: v["agent_key"].as_str().ok_or_else(|| Error::package("FLEET_JOIN_FAILED", "the server sent no agent_key"))?.to_owned(),
        name: v["name"].as_str().map(str::to_owned).or_else(|| name.map(str::to_owned)).unwrap_or_default(),
        allow_actions: v["allow_actions"].as_bool().unwrap_or(false),
        interval: clamp_interval(v["interval"].as_u64()),
        screen,
        allow_exec,
    };
    save_config(&path, &c)?;
    let (service, mut notes) = if no_service {
        ("skipped", vec![format!("run the agent yourself: {} fleet agent", stable_exe())])
    } else {
        match install_service(&path) {
            Ok(notes) => (if is_root() { "system" } else { "user" }, notes),
            Err(why) => ("none", vec![format!("could not install the service ({why}); run the agent yourself: {} fleet agent", stable_exe())]),
        }
    };
    // Joined by its signed-in owner with --allow-exec: both of the owner's yeses are given, so
    // grant the machine's Run commands permission too instead of sending them to the web page.
    if let (Some(bearer), true) = (owner.as_deref(), allow_exec) {
        let grant = json!({ "permission": "terminal.exec", "enabled": true });
        let url = format!("{origin}/api/fleet/machines/{}/permissions", c.machine_id);
        match call(&client, reqwest::Method::PATCH, &url, Some(bearer), Some(&grant)).await {
            Ok((200, _)) => notes.push("Run commands is on for this machine (w3bs fleet run CMD --on it)".into()),
            _ => notes.push(format!("could not turn on Run commands for this machine; grant it on {origin}/fleet")),
        }
    }
    Ok(json!({
        "origin": c.origin, "machine_id": c.machine_id, "name": c.name,
        "allow_actions": c.allow_actions, "interval": c.interval,
        "service": service, "notes": notes, "config": path,
        "screen": c.screen.as_ref().map(screen::info),
        "allow_exec": c.allow_exec,
    }))
}

pub fn status(config: Option<&Path>) -> Result<Value> {
    let path = config_path(config)?;
    let c = require_config(&path)?;
    let unit = if system_unit_path().exists() {
        Some(system_unit_path())
    } else {
        user_unit_path().filter(|p| p.exists())
    };
    Ok(json!({
        "origin": c.origin, "machine_id": c.machine_id, "name": c.name,
        "allow_actions": c.allow_actions, "interval": c.interval, "allow_exec": c.allow_exec,
        "config": path, "service": unit, "info": collect_info(c.screen.as_ref(), c.allow_exec),
    }))
}

/// The agent loop. Returns only on a fatal error; a removed machine exits the process.
pub async fn agent(config: Option<&Path>) -> Result<Value> {
    let path = config_path(config)?;
    let mut c = require_config(&path)?;
    let client = http();
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| stable_exe());
    let mut interval = c.interval;
    let mut backoff = 5u64;
    // The screen listener, restarted whenever `w3bs fleet screen` changes the config.
    let mut listener: Option<(Screen, tokio::task::JoinHandle<()>)> = None;
    eprintln!("w3bs fleet agent: {} reporting to {} every {interval}s", c.name, c.origin);
    loop {
        if let Ok(Some(now)) = load_config(&path) {
            c = now;
        }
        if listener.as_ref().map(|(s, _)| s) != c.screen.as_ref() {
            if let Some((_, task)) = listener.take() {
                task.abort();
                eprintln!("w3bs fleet agent: screen sharing changed");
            }
            if let Some(s) = c.screen.clone() {
                listener = Some((s.clone(), tokio::spawn(screen::listen(c.origin.clone(), c.agent_key.clone(), s))));
            }
        }
        let body = json!({ "info": collect_info(c.screen.as_ref(), c.allow_exec) });
        match call(&client, reqwest::Method::POST, &format!("{}/api/fleet/heartbeat", c.origin), Some(&c.agent_key), Some(&body)).await {
            Ok((200, v)) => {
                backoff = 5;
                interval = clamp_interval(v["interval"].as_u64().or(Some(interval)));
                let mut refresh = false;
                for a in v["actions"].as_array().cloned().unwrap_or_default() {
                    let (Some(id), Some(action)) = (a["id"].as_str().map(str::to_owned), a["action"].as_str().map(str::to_owned)) else { continue };
                    eprintln!("w3bs fleet agent: action {action} ({id})");
                    if action == "exec" || action == "clean-report" || action == "clean-apply" || action == "clean-run" {
                        // Commands run beside the loop, so a long one does not stop the reports,
                        // and stream their output live. The local opt-in is read from
                        // fleet.json now, not from the server.
                        let allow = c.allow_exec;
                        let command = a["command"].as_str().unwrap_or_default().to_owned();
                        let timeout = a["timeout"].as_u64();
                        let ids: Vec<String> = a["ids"].as_array().map(|v| v.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default();
                        let (client, origin, key) = (client.clone(), c.origin.clone(), c.agent_key.clone());
                        let exe = exe.clone();
                        tokio::spawn(async move {
                            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                            let pump = tokio::spawn(pump_output(client.clone(), origin.clone(), key.clone(), id.clone(), rx, cancel.clone()));
                            let sink = Sink { tx, cancel, stdout: action == "exec" };
                            let result = tokio::task::spawn_blocking(move || {
                                if action == "exec" {
                                    exec_result(allow, &command, timeout, |p: &str, a: &[String], t| run_capture_with(p, a, t, [EXEC_OUTPUT_LIMIT; 2], Some(sink.clone())))
                                } else {
                                    clean_result(allow, &action, &ids, &exe, Some(sink))
                                }
                            })
                            .await
                            .unwrap_or_else(|_| json!({ "status": "failed", "reason": "the command runner crashed", "output": "the command runner crashed" }));
                            let _ = pump.await;
                            if let Err(e) = call(&client, reqwest::Method::POST, &format!("{origin}/api/fleet/actions/{id}/result"), Some(&key), Some(&result)).await {
                                eprintln!("w3bs fleet agent: could not report action {id}: {}", e.message);
                            }
                        });
                        continue;
                    }
                    let allow = c.allow_actions;
                    let exe = exe.clone();
                    let outcome = tokio::task::spawn_blocking(move || dispatch(allow, &action, &exe, run_with_timeout))
                        .await
                        .unwrap_or(Outcome { status: "failed", output: "the action crashed".into(), refresh: false });
                    refresh |= outcome.refresh;
                    let result = json!({ "status": outcome.status, "output": outcome.output });
                    if let Err(e) = call(&client, reqwest::Method::POST, &format!("{}/api/fleet/actions/{id}/result", c.origin), Some(&c.agent_key), Some(&result)).await {
                        eprintln!("w3bs fleet agent: could not report action {id}: {}", e.message);
                    }
                }
                if refresh {
                    continue;
                }
                wait_for_work(&client, &c.origin, &c.agent_key, interval).await;
            }
            Ok((401, _)) => {
                eprintln!("This machine was removed from the fleet; run w3bs fleet join again");
                std::process::exit(EXIT_REMOVED);
            }
            Ok((status, v)) => {
                eprintln!("w3bs fleet agent: heartbeat failed: {}", server_error("FLEET_HEARTBEAT", status, &v).message);
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(60);
            }
            Err(e) => {
                eprintln!("w3bs fleet agent: {}", e.message);
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(60);
            }
        }
    }
}

/// Sleep until the next report, waking early when the server has queued work for this
/// machine (GET /api/fleet/wait, a 25 s long poll; older servers just get the plain sleep).
async fn wait_for_work(client: &reqwest::Client, origin: &str, key: &str, interval: u64) {
    let deadline = std::time::Instant::now() + Duration::from_secs(interval);
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now()).as_secs();
        if left == 0 {
            return;
        }
        let url = format!("{origin}/api/fleet/wait?seconds={}", left.min(25));
        match tokio::time::timeout(Duration::from_secs(left.min(25) + 10), call(client, reqwest::Method::GET, &url, Some(key), None)).await {
            Ok(Ok((200, v))) if v["queued"] == true => return,
            Ok(Ok((200, _))) => continue,
            _ => {
                tokio::time::sleep(Duration::from_secs(left)).await;
                return;
            }
        }
    }
}

pub async fn leave(config: Option<&Path>) -> Result<Value> {
    let path = config_path(config)?;
    let c = require_config(&path)?;
    let left = call(&http(), reqwest::Method::POST, &format!("{}/api/fleet/leave", c.origin), Some(&c.agent_key), None).await;
    let server = matches!(left, Ok((200, _)) | Ok((401, _)));
    let removed = remove_service();
    std::fs::remove_file(&path).map_err(|e| Error::preflight("FLEET_FILE", format!("{}: {e}", path.display())))?;
    Ok(json!({ "origin": c.origin, "name": c.name, "server": server, "service_removed": removed }))
}

/// `w3bs fleet screen on|off`: change screen sharing on this machine. `None` shows the
/// current setting, `Some(None)` turns it off. The running agent picks the change up on its next
/// report, so no restart is needed.
pub fn screen_set(config: Option<&Path>, change: Option<Option<Screen>>) -> Result<Value> {
    let path = config_path(config)?;
    let mut c = require_config(&path)?;
    if let Some(next) = change {
        if let Some(s) = &next {
            screen::check_addr(&s.vnc).map_err(|e| Error::usage("BAD_VNC_ADDRESS", e))?;
        }
        c.screen = next;
        save_config(&path, &c)?;
        screen::forget_probe();
    }
    Ok(json!({
        "name": c.name, "machine_id": c.machine_id, "origin": c.origin,
        "screen": c.screen.as_ref().map(screen::info),
        "url": format!("{}/fleet/{}/screen", c.origin, c.machine_id),
    }))
}

/// `w3bs fleet allow-exec on|off`: whether w3bs.org/fleet may run shell commands on this
/// machine. `None` shows the setting. The running agent picks the change up on its next report.
pub fn allow_exec_set(config: Option<&Path>, change: Option<bool>) -> Result<Value> {
    let path = config_path(config)?;
    let mut c = require_config(&path)?;
    if let Some(on) = change {
        c.allow_exec = on;
        save_config(&path, &c)?;
    }
    Ok(json!({
        "name": c.name, "machine_id": c.machine_id, "origin": c.origin,
        "allow_exec": c.allow_exec,
        "user": std::env::var("USER").ok(),
        "root": is_root(),
        "url": format!("{}/fleet#run", c.origin),
    }))
}

/// `w3bs fleet view <machine>`: the machine's screen page, opened in the browser when one is
/// at hand.
pub async fn view(origin: &str, machine: &str, open: bool) -> Result<Value> {
    let token = auth::access_token(origin).await?;
    let list = machines(&http(), origin, &token).await?;
    let m = find_machine(&list, machine)?;
    let url = format!("{origin}/fleet/{}/screen", m["id"].as_str().unwrap_or_default());
    let opened = open && open_browser(&url);
    Ok(json!({
        "machine": m["name"], "machine_id": m["id"], "url": url, "opened": opened,
        "screen": m["info"]["screen"], "listening": m["screen_listening"],
    }))
}

fn open_browser(url: &str) -> bool {
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        ("cmd", vec!["/C", "start", "", url])
    } else if std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some() {
        ("xdg-open", vec![url])
    } else {
        return false;
    };
    std::process::Command::new(program).args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().is_ok()
}

async fn machines(client: &reqwest::Client, origin: &str, token: &str) -> Result<Vec<Value>> {
    let (status, v) = call(client, reqwest::Method::GET, &format!("{origin}/api/fleet/machines"), Some(token), None).await?;
    match status {
        200 => Ok(v.as_array().cloned().or_else(|| v["machines"].as_array().cloned()).unwrap_or_default()),
        401 => Err(Error::package("NOT_SIGNED_IN", format!("Your session has ended. Run: w3bs login{}", if origin == "https://w3bs.org" { String::new() } else { format!(" --api {origin}") }))),
        _ => Err(server_error("FLEET_LIST_FAILED", status, &v)),
    }
}

pub async fn ls(origin: &str) -> Result<Value> {
    let token = auth::access_token(origin).await?;
    let list = machines(&http(), origin, &token).await?;
    Ok(json!({ "origin": origin, "machines": list }))
}

fn signed_out(origin: &str) -> Error {
    Error::package("NOT_SIGNED_IN", format!("Your session has ended. Run: w3bs login{}", if origin == "https://w3bs.org" { String::new() } else { format!(" --api {origin}") }))
}

/// Read an OpenDevice inventory file (or `-` for stdin) and store it as the account's.
/// The server validates it with @profullstack/fleet and answers with the errors if any.
pub async fn inventory_import(origin: &str, file: &Path) -> Result<Value> {
    let text = if file == Path::new("-") {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).map_err(|e| Error::preflight("INVENTORY_FILE", format!("stdin: {e}")))?;
        s
    } else {
        std::fs::read_to_string(file).map_err(|e| Error::preflight("INVENTORY_FILE", format!("{}: {e}", file.display())))?
    };
    let doc: Value = serde_json::from_str(&text).map_err(|e| Error::usage("INVENTORY_NOT_JSON", format!("{}: not JSON ({e})", file.display())))?;
    if !doc["devices"].is_array() {
        return Err(Error::usage("INVALID_INVENTORY", format!("{}: an OpenDevice inventory needs a \"devices\" array (logicsrc.com/docs/opendevice)", file.display())));
    }
    let token = auth::access_token(origin).await?;
    let (status, v) = call(&http(), reqwest::Method::PUT, &format!("{origin}/api/fleet/inventory"), Some(&token), Some(&doc)).await?;
    match status {
        200 => Ok(json!({ "origin": origin, "file": file.display().to_string(), "devices": v["devices"], "warnings": v["warnings"], "summary": v["summary"] })),
        401 => Err(signed_out(origin)),
        _ => {
            let details: Vec<String> = v["error"]["details"]["errors"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default();
            let mut e = server_error("INVENTORY_IMPORT_FAILED", status, &v);
            if !details.is_empty() {
                e = Error::package("INVALID_INVENTORY", format!("{}:\n  {}", file.display(), details.join("\n  ")));
            }
            Err(e)
        }
    }
}

/// The stored inventory document, whole.
pub async fn inventory_show(origin: &str) -> Result<Value> {
    let token = auth::access_token(origin).await?;
    let (status, v) = call(&http(), reqwest::Method::GET, &format!("{origin}/api/fleet/inventory"), Some(&token), None).await?;
    match status {
        200 => Ok(json!({ "origin": origin, "document": v })),
        401 => Err(signed_out(origin)),
        _ => Err(server_error("INVENTORY_SHOW_FAILED", status, &v)),
    }
}

pub async fn inventory_rm(origin: &str) -> Result<Value> {
    let token = auth::access_token(origin).await?;
    let (status, v) = call(&http(), reqwest::Method::DELETE, &format!("{origin}/api/fleet/inventory"), Some(&token), None).await?;
    match status {
        200 => Ok(json!({ "origin": origin, "removed": true })),
        401 => Err(signed_out(origin)),
        _ => Err(server_error("INVENTORY_RM_FAILED", status, &v)),
    }
}

/// The merged fleet: joined machines with their inventory devices, devices without an
/// agent, and the monthly run rate per currency (unstated costs listed, never guessed).
pub async fn cost(origin: &str) -> Result<Value> {
    let token = auth::access_token(origin).await?;
    let (status, v) = call(&http(), reqwest::Method::GET, &format!("{origin}/api/fleet"), Some(&token), None).await?;
    match status {
        200 => Ok(json!({ "origin": origin, "machines": v["machines"], "devices": v["devices"], "summary": v["summary"] })),
        401 => Err(signed_out(origin)),
        _ => Err(server_error("FLEET_COST_FAILED", status, &v)),
    }
}

/// One line of `w3bs fleet cost`: a device's monthly cost as text.
pub fn monthly_text(m: &Value) -> String {
    match m["state"].as_str() {
        Some("stated") => match (m["amount"].as_f64(), m["currency"].as_str()) {
            (Some(a), Some("USD")) => format!("${a:.2}"),
            (Some(a), Some("EUR")) => format!("\u{20ac}{a:.2}"),
            (Some(a), Some("GBP")) => format!("\u{a3}{a:.2}"),
            (Some(a), Some(c)) => format!("{a:.2} {c}"),
            _ => "-".into(),
        },
        Some("grouped") => "shared bill".into(),
        Some("once") => "one-off".into(),
        Some(other) => other.into(),
        None => "-".into(),
    }
}

/// A machine by exact id, else by unique name.
pub fn find_machine<'a>(list: &'a [Value], key: &str) -> Result<&'a Value> {
    if let Some(m) = list.iter().find(|m| m["id"].as_str() == Some(key)) {
        return Ok(m);
    }
    let named: Vec<&Value> = list.iter().filter(|m| m["name"].as_str() == Some(key)).collect();
    match named.len() {
        1 => Ok(named[0]),
        0 => Err(Error::usage("NO_SUCH_MACHINE", format!("no machine named or with id {key:?}; see `w3bs fleet ls`"))),
        _ => Err(Error::usage("AMBIGUOUS_MACHINE", format!("{} machines are named {key:?}; use the id from `w3bs fleet ls`", named.len()))),
    }
}

pub async fn run_action(origin: &str, machine: &str, action: &str) -> Result<Value> {
    if !ACTIONS.contains(&action) {
        return Err(Error::usage("UNKNOWN_ACTION", format!("unknown action {action:?}; allowed: {}", ACTIONS.join(", "))));
    }
    let token = auth::access_token(origin).await?;
    let client = http();
    let list = machines(&client, origin, &token).await?;
    let m = find_machine(&list, machine)?;
    let id = m["id"].as_str().unwrap_or_default();
    let (status, v) = call(&client, reqwest::Method::POST, &format!("{origin}/api/fleet/machines/{id}/actions"), Some(&token), Some(&json!({ "action": action }))).await?;
    if status != 200 {
        return Err(server_error("FLEET_ACTION_FAILED", status, &v));
    }
    Ok(json!({ "origin": origin, "machine": m["name"], "machine_id": id, "action": v }))
}

/// `w3bs fleet run "CMD" --on all|m1,m2`: one shell command on many machines. Machines
/// without the Run commands permission or the local opt-in come back as skipped, with why.
/// With `wait`, polls until every machine finished (or the command's timeout plus pickup).
pub async fn run_command(origin: &str, command: &str, on: &str, timeout: u64, wait: bool, follow: bool) -> Result<Value> {
    if command.trim().is_empty() {
        return Err(Error::usage("INVALID_COMMAND", "give the command to run, quoted: w3bs fleet run \"uptime\" --on all"));
    }
    let token = auth::access_token(origin).await?;
    let client = http();
    let targets = if on.trim() == "all" {
        json!("all")
    } else {
        let list = machines(&client, origin, &token).await?;
        let mut ids = Vec::new();
        for key in on.split(',').map(str::trim).filter(|k| !k.is_empty()) {
            let id = find_machine(&list, key)?["id"].as_str().unwrap_or_default().to_owned();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        if ids.is_empty() {
            return Err(Error::usage("NO_TARGETS", "--on takes all, or machine names or ids separated by commas"));
        }
        json!(ids)
    };
    let body = json!({ "command": command, "timeoutSec": timeout, "machineIds": targets });
    let (status, v) = call(&client, reqwest::Method::POST, &format!("{origin}/api/fleet/runs"), Some(&token), Some(&body)).await?;
    match status {
        200 => {}
        401 => return Err(signed_out(origin)),
        _ => return Err(server_error("FLEET_RUN_FAILED", status, &v)),
    }
    let id = v["id"].as_str().unwrap_or_default().to_owned();
    if follow && v["queued"].as_u64().unwrap_or(0) > 0 {
        return follow_run(&client, origin, &token, &id).await;
    }
    if !wait || v["queued"].as_u64().unwrap_or(0) == 0 {
        return Ok(json!({ "origin": origin, "run": v, "waited": false, "exit_code": run_exit_code(&v) }));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout + 120);
    let mut last = v;
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(2)).await;
        match call(&client, reqwest::Method::GET, &format!("{origin}/api/fleet/runs/{id}"), Some(&token), None).await {
            Ok((200, r)) => {
                let finished = r["finished"] == true;
                last = r;
                if finished {
                    return Ok(json!({ "origin": origin, "run": last, "waited": true, "exit_code": run_exit_code(&last) }));
                }
            }
            Ok((401, _)) => return Err(signed_out(origin)),
            _ => {}
        }
    }
    Ok(json!({ "origin": origin, "run": last, "waited": true, "timed_out": true, "exit_code": 1 }))
}

/// 0 when every targeted machine ran the command and it exited 0; 1 otherwise.
pub fn run_exit_code(run: &Value) -> i32 {
    let results = run["results"].as_array().cloned().unwrap_or_default();
    let ok = !results.is_empty() && results.iter().all(|r| r["status"] == "done" && r["exit_code"].as_i64().unwrap_or(0) == 0);
    if ok { 0 } else { 1 }
}

/// Follow a run live over /api/fleet/runs/<id>/stream (SSE): stdout lines to stdout, stderr
/// to stderr, prefixed with the machine name when there are several. Ctrl-C cancels the run
/// (the agents kill their commands) and keeps following until the machines report back.
pub async fn follow_run(client: &reqwest::Client, origin: &str, token: &str, id: &str) -> Result<Value> {
    use futures::StreamExt;
    let streaming = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().expect("http client");
    let resp = streaming
        .get(format!("{origin}/api/fleet/runs/{id}/stream"))
        .bearer_auth(token)
        .header("accept", "text/event-stream")
        .send()
        .await
        .map_err(|e| Error::package("FLEET_UNAVAILABLE", format!("{origin}: {e}")).retryable())?;
    match resp.status().as_u16() {
        200 => {}
        401 => return Err(signed_out(origin)),
        s => return Err(Error::package("FLEET_RUN_FAILED", format!("the server answered {s}"))),
    }
    let mut body = resp.bytes_stream();
    let mut buf = String::new();
    let mut names: std::collections::HashSet<String> = Default::default();
    let mut many = false;
    let mut cancelled = false;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    // Partial lines per machine and stream, so a prefix starts every line.
    let mut pending: std::collections::HashMap<(String, bool), String> = Default::default();
    'outer: loop {
        tokio::select! {
            _ = &mut ctrl_c, if !cancelled => {
                cancelled = true;
                eprintln!("\nw3bs: cancelling run {id} (the machines stop the command); press Ctrl-C again to stop following");
                let _ = call(client, reqwest::Method::POST, &format!("{origin}/api/fleet/runs/{id}/cancel"), Some(token), Some(&json!({}))).await;
                let again = tokio::signal::ctrl_c();
                tokio::spawn(async move { let _ = again.await; std::process::exit(130); });
            }
            chunk = body.next() => {
                let Some(Ok(bytes)) = chunk else { break 'outer };
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(i) = buf.find("\n\n") {
                    let block: String = buf.drain(..i + 2).collect();
                    let event = block.lines().find_map(|l| l.strip_prefix("event: ")).unwrap_or("").to_owned();
                    let data: Value = block.lines().find_map(|l| l.strip_prefix("data: ")).and_then(|d| serde_json::from_str(d).ok()).unwrap_or(Value::Null);
                    match event.as_str() {
                        "run" => {
                            many = data["results"].as_array().map(|r| r.iter().filter(|x| x["status"] != "skipped").count() > 1).unwrap_or(false);
                            for x in data["results"].as_array().into_iter().flatten().filter(|x| x["status"] == "skipped") {
                                eprintln!("w3bs: {} skipped: {}", s_of(&x["machine_name"]), s_of(&x["reason"]));
                            }
                        }
                        "output" => {
                            let name = s_of(&data["machine"]);
                            names.insert(name.clone());
                            let is_err = data["stream"] == "stderr";
                            let text = data["data"].as_str().unwrap_or_default();
                            let slot = pending.entry((name.clone(), is_err)).or_default();
                            slot.push_str(text);
                            while let Some(j) = slot.find('\n') {
                                let line: String = slot.drain(..=j).collect();
                                let line = if many { format!("[{name}] {line}") } else { line };
                                if is_err { let _ = err.write_all(line.as_bytes()); } else { let _ = out.write_all(line.as_bytes()); let _ = out.flush(); }
                            }
                        }
                        "exit" => {
                            let name = s_of(&data["machine"]);
                            for is_err in [false, true] {
                                if let Some(rest) = pending.remove(&(name.clone(), is_err)).filter(|r| !r.is_empty()) {
                                    let line = if many { format!("[{name}] {rest}\n") } else { format!("{rest}\n") };
                                    if is_err { let _ = err.write_all(line.as_bytes()); } else { let _ = out.write_all(line.as_bytes()); }
                                }
                            }
                            let secs = data["duration_ms"].as_f64().map(|ms| format!(" in {:.1}s", ms / 1000.0)).unwrap_or_default();
                            let code = data["exit_code"].as_i64().map(|c| format!("exit {c}")).unwrap_or_else(|| s_of(&data["status"]));
                            let why = data["reason"].as_str().filter(|r| !r.is_empty()).map(|r| format!(": {r}")).unwrap_or_default();
                            eprintln!("w3bs: {name} {code}{secs}{why}");
                        }
                        "done" => break 'outer,
                        _ => {}
                    }
                }
            }
        }
    }
    let (status, run) = call(client, reqwest::Method::GET, &format!("{origin}/api/fleet/runs/{id}"), Some(token), None).await?;
    if status != 200 {
        return Err(server_error("FLEET_RUNS_FAILED", status, &run));
    }
    let finished = run["finished"] == true;
    Ok(json!({ "origin": origin, "run": run, "waited": true, "followed": true, "timed_out": !finished, "exit_code": if finished { run_exit_code(&run) } else { 1 } }))
}

fn s_of(v: &Value) -> String {
    v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())
}

/// `w3bs fleet clean <machine> [--apply|--run]`: a DiskPush report of the machine's disk (what
/// fills it, what is safe to free); with --apply, freeing exactly the safe items of the latest
/// report; with --run, `diskpush clean run --apply` in one step (every eligible item it finds now).
/// Follows the run live.
pub async fn clean(origin: &str, machine: &str, apply: bool, run_now: bool, follow: bool) -> Result<Value> {
    let token = auth::access_token(origin).await?;
    let client = http();
    let list = machines(&client, origin, &token).await?;
    let m = find_machine(&list, machine)?;
    let mid = m["id"].as_str().unwrap_or_default().to_owned();
    let body = json!({ "mode": if run_now { "run" } else if apply { "apply" } else { "report" } });
    let (status, v) = call(&client, reqwest::Method::POST, &format!("{origin}/api/fleet/machines/{mid}/clean"), Some(&token), Some(&body)).await?;
    match status {
        200 => {}
        401 => return Err(signed_out(origin)),
        _ => return Err(server_error("FLEET_CLEAN_FAILED", status, &v)),
    }
    let id = v["id"].as_str().unwrap_or_default().to_owned();
    let run = if follow { follow_run(&client, origin, &token, &id).await? } else { json!({ "run": v, "waited": false }) };
    let (_, state) = call(&client, reqwest::Method::GET, &format!("{origin}/api/fleet/machines/{mid}/clean"), Some(&token), None).await?;
    Ok(json!({ "origin": origin, "machine": m["name"], "apply": apply || run_now, "run": run["run"], "followed": run["followed"], "exit_code": run["exit_code"], "state": state }))
}

/// `w3bs fleet runs ID --follow`: follow it live; otherwise as `runs`.
pub async fn runs_follow(origin: &str, id: Option<&str>, follow: bool) -> Result<Value> {
    match (id, follow) {
        (Some(id), true) => {
            let token = auth::access_token(origin).await?;
            follow_run(&http(), origin, &token, id).await
        }
        _ => runs(origin, id).await,
    }
}

/// `w3bs fleet runs [ID]`: recent runs, or one run with each machine's output.
pub async fn runs(origin: &str, id: Option<&str>) -> Result<Value> {
    let token = auth::access_token(origin).await?;
    let url = match id {
        Some(id) => format!("{origin}/api/fleet/runs/{id}"),
        None => format!("{origin}/api/fleet/runs"),
    };
    let (status, v) = call(&http(), reqwest::Method::GET, &url, Some(&token), None).await?;
    match (status, id) {
        (200, Some(_)) => Ok(json!({ "origin": origin, "run": v, "exit_code": run_exit_code(&v) })),
        (200, None) => Ok(json!({ "origin": origin, "runs": v })),
        (401, _) => Err(signed_out(origin)),
        _ => Err(server_error("FLEET_RUNS_FAILED", status, &v)),
    }
}

pub async fn rm(origin: &str, machine: &str) -> Result<Value> {
    let token = auth::access_token(origin).await?;
    let client = http();
    let list = machines(&client, origin, &token).await?;
    let m = find_machine(&list, machine)?;
    let id = m["id"].as_str().unwrap_or_default();
    let (status, v) = call(&client, reqwest::Method::DELETE, &format!("{origin}/api/fleet/machines/{id}"), Some(&token), None).await?;
    if !(200..300).contains(&status) {
        return Err(server_error("FLEET_REMOVE_FAILED", status, &v));
    }
    Ok(json!({ "origin": origin, "machine": m["name"], "machine_id": id, "removed": true }))
}

/// Seconds since an RFC 3339 timestamp, for "last seen" columns. Best effort.
pub fn ago(ts: &str) -> String {
    let Ok(t) = jiff_like_parse(ts) else { return ts.to_owned() };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let s = (now - t).max(0);
    match s {
        0..=59 => format!("{s}s ago"),
        60..=3599 => format!("{}m ago", s / 60),
        3600..=86399 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

/// Parse `YYYY-MM-DDTHH:MM:SS(.fff)Z` to Unix seconds (UTC only; what the server sends).
fn jiff_like_parse(ts: &str) -> std::result::Result<i64, ()> {
    let b = ts.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || !ts.ends_with('Z') {
        return Err(());
    }
    let n = |r: std::ops::Range<usize>| ts.get(r).and_then(|x| x.parse::<i64>().ok()).ok_or(());
    let (y, mo, d, h, mi, s) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    // Days from civil (Howard Hinnant's algorithm).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Ok(days * 86400 + h * 3600 + mi * 60 + s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_loadavg_osrelease_uptime() {
        let mem = "MemTotal:       16303596 kB\nMemFree:          400000 kB\nMemAvailable:    8151798 kB\n";
        assert_eq!(parse_meminfo(mem), Some((16303596 * 1024, 8151798 * 1024)));
        assert_eq!(parse_meminfo("MemTotal: 1 kB\n"), None);
        assert_eq!(parse_loadavg("0.52 0.58 0.59 1/1043 12345\n"), Some([0.52, 0.58, 0.59]));
        assert_eq!(parse_loadavg("x"), None);
        let osr = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 24.04.3 LTS\"\nID=ubuntu\n";
        assert_eq!(parse_os_release(osr).as_deref(), Some("Ubuntu 24.04.3 LTS"));
        assert_eq!(parse_os_release("PRETTY_NAME=Fedora\n").as_deref(), Some("Fedora"));
        assert_eq!(parse_os_release("ID=x\n"), None);
        assert_eq!(parse_uptime("350735.47 1234.5\n"), Some(350735));
    }

    #[test]
    fn monthly_text_never_guesses() {
        assert_eq!(monthly_text(&json!({ "amount": 149, "currency": "USD", "state": "stated" })), "$149.00");
        assert_eq!(monthly_text(&json!({ "amount": 10, "currency": "EUR", "state": "stated" })), "\u{20ac}10.00");
        assert_eq!(monthly_text(&json!({ "amount": 5.5, "currency": "CHF", "state": "stated" })), "5.50 CHF");
        assert_eq!(monthly_text(&json!({ "amount": null, "currency": null, "state": "unstated" })), "unstated");
        assert_eq!(monthly_text(&json!({ "amount": null, "state": "grouped" })), "shared bill");
        assert_eq!(monthly_text(&Value::Null), "-");
    }

    #[test]
    fn interval_is_clamped() {
        assert_eq!(clamp_interval(None), 30);
        assert_eq!(clamp_interval(Some(1)), 10);
        assert_eq!(clamp_interval(Some(30)), 30);
        assert_eq!(clamp_interval(Some(10_000)), 300);
    }

    #[test]
    fn allowlist_dispatcher() {
        let calls = std::cell::RefCell::new(Vec::new());
        let runner = |p: &str, a: &[String], t: Duration| {
            calls.borrow_mut().push((p.to_owned(), a.to_vec(), t));
            (true, "fine".to_owned())
        };
        // Not allowed on this machine: nothing runs.
        let o = dispatch(false, "update", "/x/w3bs", runner);
        assert_eq!(o, Outcome { status: "failed", output: "actions not allowed on this machine".into(), refresh: false });
        // Unknown actions are refused even when actions are allowed.
        let o = dispatch(true, "rm -rf /", "/x/w3bs", runner);
        assert_eq!(o.status, "failed");
        assert!(o.output.starts_with("unknown action"));
        // Refresh runs nothing and asks for a heartbeat.
        let o = dispatch(true, "refresh", "/x/w3bs", runner);
        assert_eq!(o, Outcome { status: "done", output: "ok".into(), refresh: true });
        assert!(calls.borrow().is_empty());
        // Update runs exactly this binary's update.
        let o = dispatch(true, "update", "/x/w3bs", runner);
        assert_eq!(o.status, "done");
        let calls = calls.into_inner();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "/x/w3bs");
        assert_eq!(calls[0].1, vec!["update", "--yes", "--non-interactive"]);
        assert_eq!(calls[0].2, UPDATE_TIMEOUT);
        let o = dispatch(true, "restart-desktop", "/x/w3bs", |p: &str, a: &[String], _| (false, format!("{p} {}", a.join(" "))));
        assert_eq!(o.status, "failed");
        assert_eq!(o.output, "systemctl --user restart w3bs-desktop.service");
    }

    #[test]
    fn exec_refused_without_local_opt_in() {
        let ran = std::cell::Cell::new(false);
        let runner = |_: &str, _: &[String], _| {
            ran.set(true);
            Captured { exit_code: Some(0), ..Default::default() }
        };
        let v = exec_result(false, "id", Some(10), runner);
        assert!(!ran.get(), "nothing runs without w3bs fleet allow-exec on");
        assert_eq!(v["status"], "failed");
        assert_eq!(v["exit_code"], Value::Null);
        assert!(v["reason"].as_str().unwrap().contains("w3bs fleet allow-exec on"));
        // Allowed: exactly /bin/sh -c <command>, no sudo, timeout clamped to 1..=600.
        assert_eq!(plan_exec(true, "uptime", Some(9999)), Plan::Run { program: "/bin/sh".into(), args: vec!["-c".into(), "uptime".into()], timeout: Duration::from_secs(EXEC_MAX_TIMEOUT) });
        assert_eq!(plan_exec(true, "uptime", Some(0)), Plan::Run { program: "/bin/sh".into(), args: vec!["-c".into(), "uptime".into()], timeout: Duration::from_secs(1) });
        assert_eq!(plan_exec(true, "uptime", None), Plan::Run { program: "/bin/sh".into(), args: vec!["-c".into(), "uptime".into()], timeout: Duration::from_secs(EXEC_DEFAULT_TIMEOUT) });
        assert!(matches!(plan_exec(true, "  ", None), Plan::Reject(_)));
        assert!(matches!(plan_exec(true, &"x".repeat(EXEC_COMMAND_LIMIT + 1), None), Plan::Reject(_)));
        assert!(matches!(plan_exec(true, "a\0b", None), Plan::Reject(_)));
        // The fixed allowlist still refuses exec: it only runs through plan_exec.
        assert!(matches!(plan(true, "exec", "/x/w3bs"), Plan::Reject(_)));
        let v = exec_result(true, "false", None, |_: &str, _: &[String], _| Captured { exit_code: Some(1), stdout: "o".into(), stderr: "e".into(), timed_out: false, cancelled: false });
        assert_eq!((v["status"].as_str(), v["exit_code"].as_i64(), v["stdout"].as_str(), v["stderr"].as_str()), (Some("failed"), Some(1), Some("o"), Some("e")));
    }

    #[test]
    fn exec_result_fits_the_server_body_limit() {
        let ctl = "\u{1}".repeat(EXEC_OUTPUT_LIMIT);
        let v = exec_result(true, "x", None, |_: &str, _: &[String], _| Captured { exit_code: Some(0), stdout: ctl.clone(), stderr: ctl.clone(), timed_out: false, cancelled: false });
        assert!(serde_json::to_string(&v).unwrap().len() <= RESULT_BODY_LIMIT);
        assert_eq!(v["status"], "done");
    }

    #[cfg(unix)]
    #[test]
    fn run_capture_exit_code_streams_and_caps() {
        let sh = |cmd: &str, secs: u64, limit: usize| run_capture("/bin/sh", &["-c".into(), cmd.into()], Duration::from_secs(secs), limit);
        let c = sh("echo out; echo err >&2; exit 3", 10, EXEC_OUTPUT_LIMIT);
        assert_eq!(c, Captured { exit_code: Some(3), stdout: "out\n".into(), stderr: "err\n".into(), timed_out: false, cancelled: false });
        let c = sh("i=0; while [ $i -lt 3000 ]; do echo 0123456789abcdefghijklmnopqrstuvwxyz; i=$((i+1)); done; echo END", 30, 1024);
        assert_eq!(c.exit_code, Some(0));
        assert!(c.stdout.len() <= 1024 + "…".len(), "{}", c.stdout.len());
        assert!(c.stdout.starts_with('…') && c.stdout.ends_with("END\n"));
        // A timeout kills the whole group, background children included, and returns promptly.
        let started = std::time::Instant::now();
        let c = sh("sleep 30 & sleep 30", 1, 1024);
        assert!(c.timed_out);
        assert_eq!(c.exit_code, None);
        assert!(c.stderr.contains("timed out after 1s"));
        assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    }

    #[test]
    fn run_exit_codes() {
        assert_eq!(run_exit_code(&json!({ "results": [{ "status": "done", "exit_code": 0 }] })), 0);
        assert_eq!(run_exit_code(&json!({ "results": [{ "status": "done", "exit_code": 0 }, { "status": "skipped" }] })), 1);
        assert_eq!(run_exit_code(&json!({ "results": [{ "status": "failed", "exit_code": 2 }] })), 1);
        assert_eq!(run_exit_code(&json!({ "results": [] })), 1);
    }

    #[test]
    fn output_tail_is_bounded_and_utf8_safe() {
        assert_eq!(tail("short", 16), "short");
        let long = "é".repeat(20_000);
        let t = tail(&long, OUTPUT_LIMIT);
        assert!(t.len() <= OUTPUT_LIMIT + "…".len() + 1);
        assert!(t.starts_with('…'));
    }

    #[test]
    fn config_round_trip_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w3bs/fleet.json");
        let c = Config { origin: "https://w3bs.org".into(), machine_id: "m1".into(), agent_key: "fm_secret".into(), name: "dev2".into(), allow_actions: true, interval: 30, screen: Some(Screen { mode: screen::Mode::View, vnc: "127.0.0.1:5901".into() }), allow_exec: true };
        save_config(&path, &c).unwrap();
        assert_eq!(load_config(&path).unwrap(), Some(c));
        // A fleet.json from before Run commands existed reads as not opted in.
        std::fs::write(&path, r#"{"origin":"https://w3bs.org","machine_id":"m1","agent_key":"fm_x","name":"a","allow_actions":true,"interval":30}"#).unwrap();
        assert!(!load_config(&path).unwrap().unwrap().allow_exec);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
        assert_eq!(load_config(&dir.path().join("missing.json")).unwrap(), None);
        std::fs::write(dir.path().join("bad.json"), "[]").unwrap();
        assert!(load_config(&dir.path().join("bad.json")).is_err());
    }

    #[test]
    fn unit_files() {
        let user = unit_text("/home/a/.local/bin/w3bs", Path::new("/home/a/.config/w3bs/fleet.json"), false);
        assert!(user.contains("ExecStart=/home/a/.local/bin/w3bs fleet agent --config /home/a/.config/w3bs/fleet.json\n"));
        assert!(user.contains("WantedBy=default.target"));
        assert!(user.contains("RestartPreventExitStatus=3"));
        assert!(user.contains("Restart=always"));
        let root = unit_text("/usr/local/bin/w3bs", Path::new("/root/.config/w3bs/fleet.json"), true);
        assert!(root.contains("WantedBy=multi-user.target"));
        assert!(root.contains("After=network-online.target"));
    }

    #[test]
    fn machine_lookup() {
        let list = vec![json!({"id":"a1","name":"dev2"}), json!({"id":"b2","name":"web"}), json!({"id":"c3","name":"web"})];
        assert_eq!(find_machine(&list, "a1").unwrap()["name"], "dev2");
        assert_eq!(find_machine(&list, "dev2").unwrap()["id"], "a1");
        assert_eq!(find_machine(&list, "web").unwrap_err().code, "AMBIGUOUS_MACHINE");
        assert_eq!(find_machine(&list, "c3").unwrap()["name"], "web");
        assert_eq!(find_machine(&list, "nope").unwrap_err().code, "NO_SUCH_MACHINE");
    }

    #[test]
    fn timestamps() {
        assert_eq!(jiff_like_parse("1970-01-01T00:00:00Z"), Ok(0));
        assert_eq!(jiff_like_parse("2026-10-14T00:00:00.000Z"), Ok(1_791_936_000));
        assert!(jiff_like_parse("yesterday").is_err());
    }
}

#[cfg(all(test, unix))]
mod stream_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn streams_chunks_and_cancel_kills_the_group() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let sink = Sink { tx, cancel: cancel.clone(), stdout: true };
        let flip = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            flip.store(true, Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        let c = run_capture_with("/bin/sh", &["-c".into(), "echo one; echo two >&2; sleep 30".into()], Duration::from_secs(20), [4096, 4096], Some(sink));
        assert!(started.elapsed() < Duration::from_secs(5), "cancel stops it early");
        assert!(c.cancelled && !c.timed_out);
        assert!(c.stderr.contains("cancelled by the owner"));
        let mut got = Vec::new();
        while let Ok((err, b)) = rx.try_recv() {
            got.push((err, String::from_utf8_lossy(&b).into_owned()));
        }
        assert!(got.contains(&(false, "one\n".into())), "{got:?}");
        assert!(got.contains(&(true, "two\n".into())), "{got:?}");
    }

    #[test]
    fn cleaner_needs_the_local_opt_in_and_clean_ids() {
        assert_eq!(clean_result(false, "clean-report", &[], "w3bs", None)["status"], "failed");
        let v = clean_result(true, "clean-apply", &["--all".into()], "w3bs", None);
        assert_eq!(v["reason"], "no valid item ids to clean");
        assert_eq!(clean_result(true, "clean-apply", &[], "w3bs", None)["status"], "failed");
        // A one-step clean also needs the local opt-in, but no ids.
        assert_eq!(clean_result(false, "clean-run", &[], "w3bs", None)["status"], "failed");
    }

    #[test]
    fn info_offers_the_one_step_clean_only_with_the_opt_in() {
        assert_eq!(collect_info(None, true)["clean_run"], true);
        assert!(collect_info(None, false).get("clean_run").is_none());
    }

    #[test]
    fn tool_path_adds_user_tool_dirs_once() {
        let p = tool_path();
        let parts: Vec<&str> = p.split(':').collect();
        let unique: std::collections::HashSet<&&str> = parts.iter().collect();
        assert_eq!(unique.len(), parts.len());
        if let Some(h) = home().filter(|h| h.join(".local/share/mise/shims").is_dir()) {
            assert!(parts.contains(&h.join(".local/share/mise/shims").display().to_string().as_str()));
        }
    }

    #[test]
    fn report_is_compacted() {
        let full = json!({ "target": "local", "items": [{ "id": "cache:npm", "bytes": 5, "safety": "safe", "eligible": true, "why": "w", "step": { "kind": "cache" } }], "topDirs": [1, 2, 3], "plan": { "ids": ["cache:npm"] } });
        let c = compact_report(&full);
        assert!(c.get("topDirs").is_none());
        assert_eq!(c["items"][0]["safety"], "safe");
        assert!(c["items"][0].get("step").is_none());
        // A diskpush from before attached volumes: none listed, and the item has no volume.
        assert_eq!(c["attachedVolumes"], json!([]));
        assert!(c["items"][0]["volume"].is_null());
    }

    #[test]
    fn report_keeps_each_items_volume_and_the_attached_volumes() {
        let full = json!({
            "target": "local",
            "attachedVolumes": [{ "mount": "/mnt/vdb", "device": "/dev/vdb1", "fs": "ext4", "sizeBytes": 4e12, "availBytes": 4e10, "large": true, "kept": [{ "path": "/mnt/vdb/c0mpute", "reason": "c0mpute data" }], "extra": 1 }],
            "items": [
                { "id": "build:/mnt/vdb/src/x/target", "bytes": 9, "safety": "safe-if-idle", "eligible": true, "volume": "/mnt/vdb" },
                { "id": "cache:npm", "bytes": 5, "safety": "safe", "eligible": true, "volume": "/" },
            ],
        });
        let c = compact_report(&full);
        assert_eq!(c["items"][0]["volume"], "/mnt/vdb");
        assert_eq!(c["items"][1]["volume"], "/");
        assert_eq!(c["attachedVolumes"][0]["mount"], "/mnt/vdb");
        assert_eq!(c["attachedVolumes"][0]["kept"][0]["reason"], "c0mpute data");
        assert!(c["attachedVolumes"][0].get("extra").is_none());
        let forty: Vec<Value> = (0..40).map(|n| json!({ "mount": format!("/mnt/{n}") })).collect();
        let many = json!({ "attachedVolumes": forty });
        assert_eq!(compact_report(&many)["attachedVolumes"].as_array().unwrap().len(), crate::volumes::MAX_VOLUMES);
    }

    #[test]
    fn freed_summary_says_what_each_volume_freed() {
        // An older diskpush: the total only.
        assert_eq!(freed_summary(&json!({ "freedBytes": 2.5e9 })), "freed about 2.50 GB");
        let v = json!({
            "freedBytes": 8e9,
            "volumes": [
                { "mount": "/", "attached": false, "freedBytes": 2e9, "beforeAvailBytes": 1e10, "afterAvailBytes": 1.2e10, "items": 3 },
                { "mount": "/home", "attached": false, "freedBytes": 0, "beforeAvailBytes": 5e9, "afterAvailBytes": 5e9, "items": 0 },
                { "mount": "/mnt/vdb", "attached": true, "freedBytes": 6e9, "beforeAvailBytes": 4e10, "afterAvailBytes": 4.6e10, "items": 9 },
                { "mount": "/mnt/idle", "attached": true, "freedBytes": 0, "beforeAvailBytes": null, "afterAvailBytes": null, "items": 0 },
            ],
        });
        assert_eq!(
            freed_summary(&v),
            "freed about 8.00 GB; /: freed 2.00 GB (10.00 GB -> 12.00 GB free); /mnt/vdb: freed 6.00 GB (40.00 GB -> 46.00 GB free); /mnt/idle: freed 0.00 GB (? -> ? free)"
        );
    }
}
