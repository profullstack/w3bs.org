//! `w3bs fleet run <cmd...>`: the program runs in a pseudo-terminal here, wired to this
//! terminal exactly as if you had started it yourself, and mirrored to w3bs.org/fleet/agents:
//!
//!   - everything it prints goes to your terminal and, batched, to the session's live view;
//!   - keys from your keyboard go to it as usual; keys sent from the owner's phone too
//!     (unless `--watch-only`);
//!   - when it stops printing and the screen ends in a question (permission menu, y/n,
//!     numbered choices, a plain question), the question is filed as a prompt: the phone
//!     buzzes, and the answer comes back as the keys that pick it. Typing an answer here
//!     withdraws the prompt.
//!
//! If w3bs.org cannot be reached the program still runs; the mirror reconnects by itself.

use crate::agents::{self, Api, Detected};
use serde_json::{Value, json};
use w3bs_core::{Error, Result};

pub struct RunOpts {
    pub command: Vec<String>,
    pub title: Option<String>,
    pub watch_only: bool,
    pub no_prompts: bool,
}

#[cfg(not(unix))]
pub async fn run(_origin: &str, _o: RunOpts) -> Result<Value> {
    Err(Error::usage("UNSUPPORTED", "w3bs fleet run needs Linux or macOS"))
}

#[cfg(unix)]
pub use unix::run;

#[cfg(unix)]
mod unix {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    const IDLE: Duration = Duration::from_millis(900);
    const SCAN_BYTES: usize = 16 * 1024;
    const FLUSH_EVERY: Duration = Duration::from_millis(40);

    fn winsize(fd: i32) -> Option<(u16, u16)> {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 && ws.ws_row > 0 { Some((ws.ws_col, ws.ws_row)) } else { None }
    }
    fn set_winsize(fd: i32, cols: u16, rows: u16) {
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };
    }

    /// This terminal in raw mode until dropped (restored even when the program crashes out).
    struct Raw(Option<libc::termios>);
    impl Raw {
        fn enter() -> Self {
            let fd = 0;
            if unsafe { libc::isatty(fd) } != 1 {
                return Raw(None);
            }
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            if unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
                return Raw(None);
            }
            let saved = t;
            unsafe { libc::cfmakeraw(&mut t) };
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t) };
            Raw(Some(saved))
        }
    }
    impl Drop for Raw {
        fn drop(&mut self) {
            if let Some(t) = self.0 {
                unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
            }
        }
    }

    enum Ev {
        Out(Vec<u8>),
        LocalKeys,
        Exit(Option<i32>),
    }

    pub async fn run(origin: &str, o: RunOpts) -> Result<Value> {
        let program = o.command.first().cloned().ok_or_else(|| Error::usage("MISSING_COMMAND", "give a command: w3bs fleet run claude"))?;
        let (cols, rows) = winsize(1).or_else(|| winsize(0)).unwrap_or((80, 24));

        // The session first, so the phone has something to show; the program runs either way.
        let api = Api::connect(origin).await;
        let cwd = agents::cwd();
        let title = o.title.clone().unwrap_or_else(|| o.command.join(" ").chars().take(120).collect());
        let mut session: Option<(String, String)> = None;
        let mut warn = None;
        match &api {
            Ok(api) => match api
                .create_session(&json!({ "kind": "run", "title": title, "command": o.command.join(" "), "cwd": cwd, "device": agents::hostname(), "cols": cols, "rows": rows, "allow_input": !o.watch_only }))
                .await
            {
                Ok(v) => {
                    let id = v["session"]["id"].as_str().unwrap_or_default().to_owned();
                    let token = v["token"].as_str().unwrap_or_default().to_owned();
                    eprintln!("w3bs: mirroring to {}", v["url"].as_str().unwrap_or(""));
                    session = Some((id, token));
                }
                Err(e) => warn = Some(e.message),
            },
            Err(e) => warn = Some(e.message.clone()),
        }
        if let Some(w) = &warn {
            eprintln!("w3bs: not mirrored ({w}); running {program} locally only");
        }

        // The pseudo-terminal and the child on it.
        let mut master: i32 = -1;
        let mut slave: i32 = -1;
        let mut ws0 = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        let have_term = unsafe { libc::tcgetattr(0, &mut term) } == 0;
        let rc = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), if have_term { &mut term } else { std::ptr::null_mut() }, &mut ws0) };
        if rc != 0 {
            return Err(Error::preflight("PTY", format!("openpty failed: {}", std::io::Error::last_os_error())));
        }
        let master_fd = unsafe { OwnedFd::from_raw_fd(master) };
        let slave_fd = unsafe { OwnedFd::from_raw_fd(slave) };
        let mut cmd = std::process::Command::new(&program);
        cmd.args(&o.command[1..]);
        cmd.stdin(std::process::Stdio::from(slave_fd.try_clone().map_err(|e| Error::preflight("PTY", e.to_string()))?));
        cmd.stdout(std::process::Stdio::from(slave_fd.try_clone().map_err(|e| Error::preflight("PTY", e.to_string()))?));
        cmd.stderr(std::process::Stdio::from(slave_fd.try_clone().map_err(|e| Error::preflight("PTY", e.to_string()))?));
        if let Some((id, _)) = &session {
            cmd.env("W3BS_FLEET_SESSION", id);
        }
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn().map_err(|e| Error::usage("COMMAND_NOT_FOUND", format!("{program}: {e}")))?;
        drop(slave_fd);
        drop(cmd);

        let raw = Raw::enter();
        let reader = File::from(master_fd.try_clone().map_err(|e| Error::preflight("PTY", e.to_string()))?);
        let writer = Arc::new(Mutex::new(File::from(master_fd.try_clone().map_err(|e| Error::preflight("PTY", e.to_string()))?)));
        let master_raw = master_fd.as_raw_fd();
        let (tx, mut rx) = mpsc::unbounded_channel::<Ev>();

        // pty -> this terminal (+ the mirror)
        {
            let tx = tx.clone();
            let mut reader = reader;
            std::thread::spawn(move || {
                let mut buf = [0u8; 16384];
                let mut out = std::io::stdout();
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let _ = out.write_all(&buf[..n]);
                            let _ = out.flush();
                            if tx.send(Ev::Out(buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
        // this keyboard -> pty
        {
            let tx = tx.clone();
            let writer = writer.clone();
            std::thread::spawn(move || {
                let mut stdin = std::io::stdin();
                let mut buf = [0u8; 4096];
                loop {
                    match stdin.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let _ = writer.lock().unwrap().write_all(&buf[..n]);
                            if tx.send(Ev::LocalKeys).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
        // the child's exit
        {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let code = child.wait().ok().map(|s| {
                    use std::os::unix::process::ExitStatusExt;
                    s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0))
                });
                let _ = tx.send(Ev::Exit(code));
            });
        }

        let api = api.ok();
        let mut mirror = session.as_ref().zip(api.as_ref()).map(|((id, token), api)| Mirror::new(api.clone(), id.clone(), token.clone()));
        let mut size = (cols, rows);
        let mut scan: Vec<u8> = Vec::new();
        let mut last_out = Instant::now();
        let mut since_answer: usize = usize::MAX;
        let mut open: Option<(String, Detected)> = None;
        let mut last_sig = String::new();
        let mut pending_out: Vec<u8> = Vec::new();
        let mut tick = tokio::time::interval(FLUSH_EVERY);
        let mut resize_check = Instant::now();
        let exit_code;
        loop {
            tokio::select! {
                ev = rx.recv() => match ev {
                    Some(Ev::Out(bytes)) => {
                        last_out = Instant::now();
                        since_answer = since_answer.saturating_add(bytes.len());
                        scan.extend_from_slice(&bytes);
                        if scan.len() > SCAN_BYTES { scan.drain(..scan.len() - SCAN_BYTES); }
                        pending_out.extend_from_slice(&bytes);
                    }
                    Some(Ev::LocalKeys) => {
                        // Answered at the keyboard: take the question off the phone, and wait
                        // for new output before filing another. A stray key with no question
                        // open changes nothing.
                        if let Some((pid, _)) = open.take() {
                            if let Some(m) = mirror.as_mut() { m.close_prompt(&pid).await; }
                            since_answer = 0;
                        }
                    }
                    Some(Ev::Exit(code)) => { exit_code = code; break; }
                    None => { exit_code = None; break; }
                },
                _ = tick.tick() => {
                    if let Some(m) = mirror.as_mut() {
                        if !pending_out.is_empty() {
                            m.send_out(std::mem::take(&mut pending_out)).await;
                        }
                        for msg in m.poll() {
                            match msg {
                                FromServer::Keys(keys) => {
                                    if !o.watch_only { let _ = writer.lock().unwrap().write_all(&keys); }
                                }
                                FromServer::Redraw => {
                                    // A resize makes full-screen programs paint everything again.
                                    set_winsize(master_raw, size.0.saturating_sub(1).max(20), size.1);
                                    tokio::time::sleep(Duration::from_millis(60)).await;
                                    set_winsize(master_raw, size.0, size.1);
                                }
                                FromServer::Answer(p) => {
                                    if o.watch_only { continue; }
                                    if let Some((pid, d)) = &open
                                        && p["id"].as_str() == Some(pid.as_str())
                                        && let Some(keys) = d.keys_for(p["answer"].as_str(), p["answer_text"].as_str())
                                    {
                                        let _ = writer.lock().unwrap().write_all(keys.as_bytes());
                                        open = None;
                                        since_answer = 0;
                                    }
                                }
                            }
                        }
                    } else {
                        pending_out.clear();
                    }
                    if resize_check.elapsed() > Duration::from_millis(500) {
                        resize_check = Instant::now();
                        if let Some(now) = winsize(1).or_else(|| winsize(0)) && now != size {
                            size = now;
                            set_winsize(master_raw, size.0, size.1);
                            if let Some(m) = mirror.as_mut() { m.size(size).await; }
                        }
                    }
                    // Quiet and ending in a question: file it (once per question on screen).
                    if !o.no_prompts && open.is_none() && last_out.elapsed() > IDLE && since_answer > 64
                        && let Some(m) = mirror.as_mut()
                        && let Some(d) = agents::detect(&agents::plain_lines(&scan))
                        && d.signature() != last_sig
                    {
                        last_sig = d.signature();
                        if let Some(pid) = m.file_prompt(&d).await { open = Some((pid, d)); }
                    }
                }
            }
        }
        // Let the last output reach the terminal and the mirror.
        tokio::time::sleep(Duration::from_millis(80)).await;
        while let Ok(Ev::Out(bytes)) = rx.try_recv() {
            pending_out.extend_from_slice(&bytes);
        }
        drop(raw);
        let files = agents::files_changed(&cwd);
        let mut result = json!({ "command": o.command.join(" "), "exit_code": exit_code.unwrap_or(1) });
        if let Some(m) = mirror.as_mut() {
            if !pending_out.is_empty() {
                m.send_out(pending_out).await;
            }
            let mut body = json!({ "status": if exit_code == Some(0) { "finished" } else { "failed" }, "exit_code": exit_code });
            if let Some(n) = files {
                body["files_changed"] = n.into();
            }
            m.finish(&body).await;
            result["session"] = m.id.clone().into();
            result["url"] = format!("{}/fleet/agents/{}", m.api.origin, m.id).into();
        }
        if let Some(n) = files {
            result["files_changed"] = n.into();
        }
        Ok(result)
    }

    enum FromServer {
        Keys(Vec<u8>),
        Redraw,
        Answer(Value),
    }

    /// The session's live connection, redialed in the background when it drops.
    struct Mirror {
        api: Api,
        id: String,
        token: String,
        out_tx: Option<mpsc::UnboundedSender<Message>>,
        in_rx: mpsc::UnboundedReceiver<FromServer>,
        in_tx: mpsc::UnboundedSender<FromServer>,
        task: Option<tokio::task::JoinHandle<()>>,
        last_dial: Option<Instant>,
        size: Option<(u16, u16)>,
    }

    impl Mirror {
        fn new(api: Api, id: String, token: String) -> Self {
            let (in_tx, in_rx) = mpsc::unbounded_channel();
            let mut m = Self { api, id, token, out_tx: None, in_rx, in_tx, task: None, last_dial: None, size: None };
            m.dial();
            m
        }
        fn dial(&mut self) {
            if self.task.as_ref().is_some_and(|t| !t.is_finished()) {
                return;
            }
            if self.last_dial.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
                return;
            }
            self.last_dial = Some(Instant::now());
            let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
            self.out_tx = Some(out_tx);
            let in_tx = self.in_tx.clone();
            let origin = self.api.origin.clone();
            let path = format!("/api/fleet/agents/sessions/{}/attach", self.id);
            let token = self.token.clone();
            let size = self.size;
            self.task = Some(tokio::spawn(async move {
                let Ok(ws) = crate::screen::dial(&origin, &path, &token).await else { return };
                let (mut sink, mut stream) = ws.split();
                if let Some((c, r)) = size {
                    let _ = sink.send(Message::text(json!({ "type": "size", "cols": c, "rows": r }).to_string())).await;
                }
                loop {
                    tokio::select! {
                        out = out_rx.recv() => match out {
                            Some(m) => if sink.send(m).await.is_err() { break },
                            None => break,
                        },
                        msg = stream.next() => match msg {
                            Some(Ok(Message::Binary(b))) => { let _ = in_tx.send(FromServer::Keys(b.to_vec())); }
                            Some(Ok(Message::Text(t))) => {
                                let v: Value = serde_json::from_str(t.as_str()).unwrap_or(Value::Null);
                                match v["type"].as_str() {
                                    Some("redraw") => { let _ = in_tx.send(FromServer::Redraw); }
                                    Some("answer") => { let _ = in_tx.send(FromServer::Answer(v["prompt"].clone())); }
                                    _ => {}
                                }
                            }
                            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                            _ => {}
                        }
                    }
                }
            }));
        }
        async fn send_out(&mut self, bytes: Vec<u8>) {
            if self.task.as_ref().is_none_or(|t| t.is_finished()) {
                self.dial();
            }
            if let Some(tx) = &self.out_tx {
                let _ = tx.send(Message::binary(bytes));
            }
        }
        async fn size(&mut self, size: (u16, u16)) {
            self.size = Some(size);
            if let Some(tx) = &self.out_tx {
                let _ = tx.send(Message::text(json!({ "type": "size", "cols": size.0, "rows": size.1 }).to_string()));
            }
        }
        fn poll(&mut self) -> Vec<FromServer> {
            let mut v = Vec::new();
            while let Ok(m) = self.in_rx.try_recv() {
                v.push(m);
            }
            v
        }
        async fn file_prompt(&mut self, d: &Detected) -> Option<String> {
            let r = self.api.prompt(&self.id, Some(&self.token), &d.to_json()).await.ok()?;
            r["id"].as_str().map(str::to_owned)
        }
        async fn close_prompt(&mut self, pid: &str) {
            let _ = self.api.close(pid, Some(&self.token), "cancelled").await;
        }
        async fn finish(&mut self, body: &Value) {
            let _ = self.api.update(&self.id, Some(&self.token), body).await;
            self.out_tx = None;
            if let Some(t) = self.task.take() {
                let _ = tokio::time::timeout(Duration::from_millis(500), t).await;
            }
        }
    }
}
