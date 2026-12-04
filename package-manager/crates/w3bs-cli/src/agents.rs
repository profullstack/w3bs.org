//! Fleet Agents: your AI coding agents on your phone (w3bs.org/fleet/agents).
//!
//! - `w3bs fleet run <cmd...>` runs a program (claude, codex, gemini, aider, bash...) in a
//!   local pty, exactly as in your terminal, and mirrors it to w3bs.org: the live terminal,
//!   and "needs input" prompts it spots on screen (permission questions, y/n, numbered
//!   choices) with one-tap answers from your phone. See `pty.rs` and `detect`.
//! - `w3bs fleet claude on` installs Claude Code hooks: permission requests go to the phone
//!   (Allow / Always / Deny) while you are away, and Claude's stops report the files changed.
//! - `w3bs fleet mcp` is an MCP server (stdio) with ask_human, notify and list_sessions.
//!
//! Credentials: this machine's fleet key (`fm_`, from `w3bs fleet join`) when the machine is
//! in a fleet on the same origin, else your `w3bs login`. Each session then gets its own
//! `fs_` token for its updates and its live connection.

use crate::auth;
use crate::fleet;
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use w3bs_core::{Error, Result};

pub const CLAUDE_FILE: &str = "fleet-claude.json";
/// Marks every hook we install, so `claude off` removes exactly ours.
const HOOK_MARK: &str = "fleet hook ";
const DEFAULT_WAIT: u64 = 120;

// ------------------------------------------------------------------ the API

#[derive(Clone)]
pub struct Api {
    pub origin: String,
    http: reqwest::Client,
    /// fm_ machine key, or a `w3bs login` access token.
    key: String,
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(40)).build().expect("http client")
}

impl Api {
    /// The machine's fleet key when it joined a fleet on this origin, else `w3bs login`.
    pub async fn connect(origin: &str) -> Result<Self> {
        if let Ok(path) = fleet::config_path(None)
            && let Ok(Some(c)) = fleet::load_config(&path)
            && c.origin == origin
        {
            return Ok(Self { origin: origin.to_owned(), http: http(), key: c.agent_key });
        }
        let token = auth::access_token(origin).await.map_err(|e| {
            if e.code == "NOT_SIGNED_IN" {
                Error::package("NOT_SIGNED_IN", format!("Sign in first: w3bs login{} (or join this machine to your fleet)", if origin == "https://w3bs.org" { String::new() } else { format!(" --api {origin}") }))
            } else {
                e
            }
        })?;
        Ok(Self { origin: origin.to_owned(), http: http(), key: token })
    }
    /// The owner's `w3bs login` (answering and listing are the owner's).
    pub async fn account(origin: &str) -> Result<Self> {
        let token = auth::access_token(origin).await?;
        Ok(Self { origin: origin.to_owned(), http: http(), key: token })
    }
    pub async fn call(&self, method: reqwest::Method, path: &str, bearer: Option<&str>, body: Option<&Value>) -> Result<(u16, Value)> {
        let url = format!("{}{path}", self.origin);
        let mut req = self.http.request(method, &url).bearer_auth(bearer.unwrap_or(&self.key));
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await.map_err(|e| Error::package("FLEET_UNAVAILABLE", format!("{url}: {e}")).retryable())?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
    }
    async fn ok(&self, method: reqwest::Method, path: &str, bearer: Option<&str>, body: Option<&Value>, code: &'static str) -> Result<Value> {
        let (status, v) = self.call(method, path, bearer, body).await?;
        if (200..300).contains(&status) {
            return Ok(v);
        }
        let msg = v["error"]["message"].as_str().map(str::to_owned).unwrap_or_else(|| format!("the server answered {status}"));
        let code = match v["error"]["code"].as_str() {
            Some("PLAN_LIMIT") => "PLAN_LIMIT",
            Some("SIGNED_OUT") => "NOT_SIGNED_IN",
            _ => code,
        };
        Err(Error::package(code, msg))
    }
    pub async fn create_session(&self, body: &Value) -> Result<Value> {
        self.ok(reqwest::Method::POST, "/api/fleet/agents/sessions", None, Some(body), "SESSION_FAILED").await
    }
    pub async fn update(&self, id: &str, token: Option<&str>, body: &Value) -> Result<Value> {
        self.ok(reqwest::Method::PATCH, &format!("/api/fleet/agents/sessions/{id}"), token, Some(body), "SESSION_FAILED").await
    }
    pub async fn prompt(&self, id: &str, token: Option<&str>, body: &Value) -> Result<Value> {
        self.ok(reqwest::Method::POST, &format!("/api/fleet/agents/sessions/{id}/prompts"), token, Some(body), "PROMPT_FAILED").await
    }
    pub async fn wait(&self, prompt: &str, token: Option<&str>, secs: u64) -> Result<Value> {
        self.ok(reqwest::Method::GET, &format!("/api/fleet/agents/prompts/{prompt}?wait={}", secs.min(25)), token, None, "PROMPT_FAILED").await
    }
    pub async fn close(&self, prompt: &str, token: Option<&str>, status: &str) -> Result<Value> {
        self.ok(reqwest::Method::POST, &format!("/api/fleet/agents/prompts/{prompt}/close"), token, Some(&json!({ "status": status })), "PROMPT_FAILED").await
    }
    pub async fn notify(&self, session: Option<&str>, token: Option<&str>, title: Option<&str>, text: &str) -> Result<Value> {
        let mut body = json!({ "text": text });
        if let Some(s) = session {
            body["session_id"] = s.into();
        }
        if let Some(t) = title {
            body["title"] = t.into();
        }
        self.ok(reqwest::Method::POST, "/api/fleet/agents/notify", token, Some(&body), "NOTIFY_FAILED").await
    }
    pub async fn sessions(&self, status: Option<&str>) -> Result<Value> {
        let q = status.map(|s| format!("?status={s}")).unwrap_or_default();
        self.ok(reqwest::Method::GET, &format!("/api/fleet/agents/sessions{q}"), None, None, "SESSIONS_FAILED").await
    }
}

pub fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::process::Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()))
        .unwrap_or_else(|| "computer".into())
}

pub fn cwd() -> String {
    std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default()
}

/// Files changed in the git work tree at `dir` (None outside a repository).
pub fn files_changed(dir: &str) -> Option<i64> {
    let out = std::process::Command::new("git").args(["-C", dir, "status", "--porcelain"]).stderr(std::process::Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).lines().filter(|l| !l.trim().is_empty()).count() as i64)
}

// ------------------------------------------------------------------ prompt detection

/// A question spotted on screen, and the keys that answer each choice.
#[derive(Debug, Clone, PartialEq)]
pub struct Detected {
    pub kind: &'static str,
    pub question: String,
    pub detail: String,
    /// (key, label, keys to type)
    pub choices: Vec<(String, String, String)>,
}

impl Detected {
    pub fn signature(&self) -> String {
        format!("{}|{}|{}", self.question, self.detail, self.choices.iter().map(|c| c.1.as_str()).collect::<Vec<_>>().join("|"))
    }
    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "question": self.question,
            "detail": self.detail,
            "choices": self.choices.iter().map(|(k, l, _)| json!({ "key": k, "label": l })).collect::<Vec<_>>(),
            "source": "run",
        })
    }
    /// The keys to type for an answer: a choice key, or typed text.
    pub fn keys_for(&self, choice: Option<&str>, text: Option<&str>) -> Option<String> {
        if let Some(c) = choice.filter(|c| !c.is_empty()) {
            return self.choices.iter().find(|(k, _, _)| k == c).map(|(_, _, keys)| keys.clone());
        }
        text.map(|t| format!("{t}\r"))
    }
}

/// Terminal output to plain lines: escape sequences out, carriage returns applied, box
/// drawing trimmed. Good enough to read a prompt, not to render a screen.
pub fn plain_lines(raw: &[u8]) -> Vec<String> {
    let s = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    // CSI: parameters, then one final byte in @..~. A cursor move to column 1
                    // or down a line starts a new line of text.
                    let mut params = String::new();
                    while let Some(&n) = chars.peek() {
                        chars.next();
                        if ('@'..='~').contains(&n) {
                            if matches!(n, 'H' | 'f' | 'B' | 'E' | 'd') {
                                out.push('\n');
                            } else if n == 'C' {
                                out.push(' ');
                            }
                            break;
                        }
                        params.push(n);
                    }
                }
                Some(']') => {
                    // OSC ... BEL or ST
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            c if c == '\n' || c == '\t' || !c.is_control() => out.push(c),
            _ => {}
        }
    }
    out.lines()
        .map(|l| l.trim_matches(|c: char| c.is_whitespace() || "│┃║|╭╮╰╯─━═┌┐└┘╔╗╚╝".contains(c)).to_owned())
        .collect()
}

const MARKERS: &[char] = &['❯', '›', '>', '●', '▶', '→', '◉', '○', '◯', '*'];

fn numbered(line: &str) -> Option<(bool, String, String)> {
    let t = line.trim_start();
    let (selected, rest) = match t.chars().next() {
        Some(c) if MARKERS.contains(&c) => (true, t[c.len_utf8()..].trim_start()),
        _ => (false, t),
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 1 {
        return None;
    }
    let after = &rest[digits.len()..];
    let label = after.strip_prefix('.').or_else(|| after.strip_prefix(')'))?.trim();
    if label.is_empty() {
        return None;
    }
    Some((selected, digits, label.to_owned()))
}

fn yes_no(line: &str) -> bool {
    let l = line.trim_end().to_lowercase();
    let l = l.trim_end_matches(':').trim_end();
    ["[y/n]", "(y/n)", "[yes/no]", "(yes/no)", "y/n?", "(y)es/(n)o", "[y/n/a]"].iter().any(|p| l.ends_with(p) || l.contains(&format!("{p} ")))
        || l.contains("(y)es/(n)o")
}

/// Look at the last screenful of plain text for a question waiting for an answer.
pub fn detect(lines: &[String]) -> Option<Detected> {
    let lines: Vec<&str> = lines.iter().map(String::as_str).filter(|l| !l.trim().is_empty()).collect();
    let tail = &lines[lines.len().saturating_sub(30)..];
    // 1. A numbered menu (Claude Code, Codex, Gemini CLI): consecutive "1. Yes" lines near
    //    the end, with a question above them.
    let mut end = tail.len();
    while end > 0 && numbered(tail[end - 1]).is_none() && tail.len() - end < 4 {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && numbered(tail[start - 1]).is_some() {
        start -= 1;
    }
    if end > start + 1 {
        let opts: Vec<(bool, String, String)> = tail[start..end].iter().filter_map(|l| numbered(l)).collect();
        let sequential = opts.iter().enumerate().all(|(i, (_, d, _))| d == &(i + 1).to_string());
        if sequential {
            let current = opts.iter().position(|(sel, _, _)| *sel).unwrap_or(0);
            let qi = (0..start).rev().take(8).find(|&i| tail[i].trim_end().ends_with('?') || tail[i].to_lowercase().contains("do you want"));
            if let Some(qi) = qi {
                let question = tail[qi].trim().to_owned();
                let detail = tail[qi.saturating_sub(6)..qi].iter().map(|l| l.trim()).collect::<Vec<_>>().join("\n");
                let choices = opts
                    .iter()
                    .enumerate()
                    .map(|(i, (_, d, label))| {
                        let moves = if i >= current { "\x1b[B".repeat(i - current) } else { "\x1b[A".repeat(current - i) };
                        (d.clone(), label.clone(), format!("{moves}\r"))
                    })
                    .collect();
                return Some(Detected { kind: "choice", question, detail, choices });
            }
        }
    }
    let last = *tail.last()?;
    // 2. y/n at the end of the last line.
    if yes_no(last) {
        let detail = tail[tail.len().saturating_sub(5)..tail.len() - 1].join("\n");
        return Some(Detected {
            kind: "yesno",
            question: last.trim().to_owned(),
            detail,
            choices: vec![("y".into(), "Yes".into(), "y\r".into()), ("n".into(), "No".into(), "n\r".into())],
        });
    }
    // 3. A plain question on the last line.
    let t = last.trim_end();
    if t.ends_with('?') && t.len() <= 300 && t.chars().filter(|c| c.is_alphabetic()).count() >= 4 {
        return Some(Detected { kind: "text", question: t.trim().to_owned(), detail: String::new(), choices: vec![] });
    }
    None
}

// ------------------------------------------------------------------ Claude Code hooks

fn claude_dir() -> Result<PathBuf> {
    if let Ok(d) = std::env::var("CLAUDE_CONFIG_DIR") {
        return Ok(PathBuf::from(d));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")).ok_or_else(|| Error::preflight("NO_HOME", "HOME is not set"))
}

fn claude_conf_path() -> Result<PathBuf> {
    Ok(auth::auth_path()?.with_file_name(CLAUDE_FILE))
}

pub fn claude_conf() -> Value {
    claude_conf_path().ok().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}))
}

fn save_claude_conf(v: &Value) -> Result<()> {
    let p = claude_conf_path()?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| Error::preflight("CONFIG", e.to_string()))?;
    }
    std::fs::write(&p, serde_json::to_string_pretty(v).unwrap()).map_err(|e| Error::preflight("CONFIG", format!("{}: {e}", p.display())))
}

fn hook(exe: &str, event: &str, timeout: u64) -> Value {
    json!({ "type": "command", "command": format!("{exe} {HOOK_MARK}{event}"), "timeout": timeout })
}

fn is_ours(group: &Value) -> bool {
    group["hooks"].as_array().is_some_and(|hs| hs.iter().any(|h| h["command"].as_str().is_some_and(|c| c.contains(HOOK_MARK))))
}

/// Our hooks in a Claude Code settings document: added (`on`) or removed (`off`); every
/// other setting and every other hook stays as it was.
pub fn edit_settings(mut settings: Value, exe: Option<&str>, wait: u64) -> Value {
    if !settings.is_object() {
        settings = json!({});
    }
    if !settings["hooks"].is_object() {
        settings["hooks"] = json!({});
    }
    let hooks = settings["hooks"].as_object_mut().unwrap();
    for event in ["PermissionRequest", "Notification", "Stop", "UserPromptSubmit"] {
        if let Some(list) = hooks.get_mut(event).and_then(Value::as_array_mut) {
            list.retain(|g| !is_ours(g));
        }
    }
    if let Some(exe) = exe {
        let add = |hooks: &mut serde_json::Map<String, Value>, event: &str, group: Value| {
            let list = hooks.entry(event.to_owned()).or_insert_with(|| json!([]));
            if !list.is_array() {
                *list = json!([]);
            }
            list.as_array_mut().unwrap().push(group);
        };
        add(hooks, "PermissionRequest", json!({ "matcher": "*", "hooks": [hook(exe, "permission-request", wait + 30)] }));
        add(hooks, "Notification", json!({ "hooks": [hook(exe, "notification", 20)] }));
        add(hooks, "Stop", json!({ "hooks": [hook(exe, "stop", 20)] }));
        add(hooks, "UserPromptSubmit", json!({ "hooks": [hook(exe, "prompt-submit", 10)] }));
    }
    hooks.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
    if hooks.is_empty() {
        settings.as_object_mut().unwrap().remove("hooks");
    }
    settings
}

/// `w3bs fleet claude on|off|away|here|status`.
pub fn claude(origin: &str, action: &str, wait: Option<u64>) -> Result<Value> {
    let dir = claude_dir()?;
    let path = dir.join("settings.json");
    let mut conf = claude_conf();
    let installed = |p: &Path| {
        std::fs::read_to_string(p).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).is_some_and(|v| {
            v["hooks"].as_object().is_some_and(|h| h.values().any(|l| l.as_array().is_some_and(|a| a.iter().any(is_ours))))
        })
    };
    match action {
        "on" | "off" => {
            let current = match std::fs::read_to_string(&path) {
                Ok(s) => serde_json::from_str::<Value>(&s).map_err(|e| Error::preflight("CLAUDE_SETTINGS", format!("{} is not valid JSON ({e}); fix it first", path.display())))?,
                Err(_) => json!({}),
            };
            if path.exists() {
                let backup = dir.join("settings.json.bak-w3bs");
                if !backup.exists() {
                    std::fs::copy(&path, &backup).map_err(|e| Error::preflight("CLAUDE_SETTINGS", e.to_string()))?;
                }
            }
            let wait = wait.unwrap_or_else(|| conf["wait"].as_u64().unwrap_or(DEFAULT_WAIT)).clamp(10, 3600);
            let exe = fleet::stable_exe();
            let next = edit_settings(current, (action == "on").then_some(exe.as_str()), wait);
            std::fs::create_dir_all(&dir).map_err(|e| Error::preflight("CLAUDE_SETTINGS", e.to_string()))?;
            let tmp = dir.join(".settings.json.w3bs.tmp");
            std::fs::write(&tmp, serde_json::to_string_pretty(&next).unwrap()).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|e| Error::preflight("CLAUDE_SETTINGS", format!("{}: {e}", path.display())))?;
            if action == "on" {
                conf["origin"] = origin.into();
                conf["wait"] = wait.into();
                if conf["away"].is_null() {
                    conf["away"] = true.into();
                }
            }
            save_claude_conf(&conf)?;
        }
        "away" | "here" => {
            conf["away"] = (action == "away").into();
            save_claude_conf(&conf)?;
        }
        _ => {}
    }
    let conf = claude_conf();
    Ok(json!({
        "hooks": installed(&path),
        "settings": path,
        "away": conf["away"].as_bool().unwrap_or(true),
        "wait": conf["wait"].as_u64().unwrap_or(DEFAULT_WAIT),
        "origin": conf["origin"].as_str().unwrap_or(origin),
    }))
}

fn short(v: &Value, max: usize) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if s.chars().count() > max { format!("{}…", s.chars().take(max).collect::<String>()) } else { s }
}

/// What a tool call is about, in a line or two for the phone.
pub fn describe_tool(tool: &str, input: &Value) -> (String, String) {
    let detail = match tool {
        "Bash" => input["command"].as_str().map(str::to_owned).unwrap_or_default(),
        "Edit" | "Write" | "MultiEdit" | "Read" | "NotebookEdit" => input["file_path"].as_str().or(input["notebook_path"].as_str()).unwrap_or_default().to_owned(),
        "WebFetch" => input["url"].as_str().unwrap_or_default().to_owned(),
        _ => short(input, 1500),
    };
    let what = match tool {
        "Bash" => "run a command".to_owned(),
        "Edit" | "MultiEdit" => "edit a file".to_owned(),
        "Write" => "write a file".to_owned(),
        "WebFetch" => "fetch a web page".to_owned(),
        t if t.starts_with("mcp__") => format!("use {}", t.trim_start_matches("mcp__").replace("__", " · ")),
        t => format!("use {t}"),
    };
    (format!("Claude wants to {what}"), short(&Value::String(detail), 1500))
}

fn project_title(cwd: &str) -> String {
    let name = Path::new(cwd).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if name.is_empty() { "Claude Code".into() } else { format!("Claude Code · {name}") }
}

/// `w3bs fleet hook <event>`: called by Claude Code with the event JSON on stdin. Prints a
/// decision only for an answered permission request; any failure prints nothing, so Claude
/// Code carries on as if the hook were not there.
pub async fn hook_main(event: &str) -> i32 {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let v: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    match hook_event(event, &v).await {
        Ok(Some(out)) => {
            println!("{out}");
            0
        }
        Ok(None) => 0,
        Err(e) => {
            if std::env::var_os("W3BS_DEBUG").is_some() {
                eprintln!("w3bs fleet hook {event}: {} ({})", e.message, e.code);
            }
            0
        }
    }
}

async fn hook_event(event: &str, v: &Value) -> Result<Option<String>> {
    // Inside `w3bs fleet run`, the terminal mirror already handles prompts.
    if std::env::var_os("W3BS_FLEET_SESSION").is_some() {
        return Ok(None);
    }
    let conf = claude_conf();
    let origin = auth::origin(conf["origin"].as_str())?;
    let away = conf["away"].as_bool().unwrap_or(true);
    let wait = conf["wait"].as_u64().unwrap_or(DEFAULT_WAIT).clamp(10, 3600);
    if event == "permission-request" && !away {
        return Ok(None);
    }
    let api = Api::connect(&origin).await?;
    let cwd = v["cwd"].as_str().map(str::to_owned).unwrap_or_else(cwd);
    let sid = v["session_id"].as_str().unwrap_or("unknown");
    let made = api
        .create_session(&json!({
            "kind": "claude", "external_id": sid, "title": project_title(&cwd), "command": "claude",
            "cwd": cwd, "device": hostname(),
        }))
        .await?;
    let id = made["session"]["id"].as_str().unwrap_or_default().to_owned();
    match event {
        "permission-request" => {
            let tool = v["tool_name"].as_str().unwrap_or("a tool");
            let (question, detail) = describe_tool(tool, &v["tool_input"]);
            let suggestions = v["permission_suggestions"].as_array().cloned().unwrap_or_default();
            let mut choices = vec![json!({ "key": "allow", "label": "Allow", "style": "allow" })];
            if !suggestions.is_empty() {
                choices.push(json!({ "key": "always", "label": "Always allow", "style": "allow" }));
            }
            choices.push(json!({ "key": "deny", "label": "Deny", "style": "deny" }));
            let p = api
                .prompt(&id, None, &json!({ "kind": "permission", "source": "hook", "question": question, "detail": detail, "choices": choices, "expires_in_seconds": wait }))
                .await?;
            let pid = p["id"].as_str().unwrap_or_default().to_owned();
            let deadline = Instant::now() + Duration::from_secs(wait);
            while Instant::now() < deadline {
                let left = deadline.saturating_duration_since(Instant::now()).as_secs().max(1);
                let got = match api.wait(&pid, None, left.min(25)).await {
                    Ok(g) => g,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                };
                match got["status"].as_str() {
                    Some("answered") => {
                        let decision = match got["answer"].as_str() {
                            Some("allow") => json!({ "behavior": "allow" }),
                            Some("always") => json!({ "behavior": "allow", "updatedPermissions": suggestions }),
                            _ => json!({ "behavior": "deny", "message": "Denied from your phone (w3bs.org/fleet/agents)." }),
                        };
                        return Ok(Some(json!({ "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": decision } }).to_string()));
                    }
                    Some("open") => continue,
                    _ => return Ok(None),
                }
            }
            // Nobody answered: hand the question back to the terminal.
            let _ = api.close(&pid, None, "expired").await;
            Ok(None)
        }
        "notification" => {
            let kind = v["notification_type"].as_str().unwrap_or_default();
            let message = v["message"].as_str().unwrap_or("Claude needs you").to_owned();
            if matches!(kind, "permission_prompt" | "idle_prompt" | "elicitation_dialog" | "elicitation_url_dialog" | "agent_needs_input") {
                let _ = api.update(&id, None, &json!({ "status": "needs_input" })).await;
                let _ = api.notify(Some(&id), None, Some(&project_title(&cwd)), &message).await;
            }
            Ok(None)
        }
        "stop" => {
            let summary = v["last_assistant_message"].as_str().map(|s| short(&Value::String(s.trim().to_owned()), 280)).unwrap_or_default();
            let mut body = json!({ "status": "finished", "summary": summary });
            if let Some(n) = files_changed(&cwd) {
                body["files_changed"] = n.into();
            }
            api.update(&id, None, &body).await?;
            Ok(None)
        }
        "prompt-submit" => {
            api.update(&id, None, &json!({ "status": "working" })).await?;
            Ok(None)
        }
        _ => Ok(None),
    }
}

// ------------------------------------------------------------------ MCP (stdio)

const MCP_TOOLS: &str = r#"[
 {"name":"ask_human","description":"Ask the human who owns this computer a question on their phone (W3BS Fleet Agents push notification) and wait for the answer. Use it when you need a decision, approval or missing information and the human may be away from the keyboard. Give choices for a one-tap answer; without choices they type or speak a reply.","inputSchema":{"type":"object","properties":{"question":{"type":"string","description":"The question, short and self-contained."},"choices":{"type":"array","items":{"type":"string"},"maxItems":9,"description":"Optional answers to pick from (one tap)."},"context":{"type":"string","description":"Optional detail shown under the question."},"timeout_seconds":{"type":"integer","minimum":30,"maximum":3600,"description":"How long to wait (default 600)."}},"required":["question"]},"annotations":{"readOnlyHint":false,"openWorldHint":true}},
 {"name":"notify","description":"Send the human a push notification (no answer expected): progress, done, blocked.","inputSchema":{"type":"object","properties":{"text":{"type":"string"},"title":{"type":"string"}},"required":["text"]},"annotations":{"readOnlyHint":false,"openWorldHint":true}},
 {"name":"list_sessions","description":"The human's agent sessions across their computers on W3BS Fleet Agents: what needs them, what is working, what finished.","inputSchema":{"type":"object","properties":{"status":{"type":"string","enum":["needs_input","working","finished","failed","lost"]}}},"annotations":{"readOnlyHint":true,"openWorldHint":true}}
]"#;

struct Mcp {
    api: Api,
    session: Option<(String, Option<String>)>,
}

impl Mcp {
    async fn session(&mut self) -> Result<(String, Option<String>)> {
        if let Some(s) = &self.session {
            return Ok(s.clone());
        }
        let cwd = cwd();
        let name = Path::new(&cwd).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let made = self.api.create_session(&json!({ "kind": "mcp", "title": if name.is_empty() { "MCP agent".to_owned() } else { format!("MCP · {name}") }, "command": "w3bs fleet mcp", "cwd": cwd, "device": hostname() })).await?;
        let s = (made["session"]["id"].as_str().unwrap_or_default().to_owned(), made["token"].as_str().map(str::to_owned));
        self.session = Some(s.clone());
        Ok(s)
    }
    async fn tool(&mut self, name: &str, args: &Value) -> Result<String> {
        match name {
            "ask_human" => {
                let question = args["question"].as_str().unwrap_or_default();
                if question.trim().is_empty() {
                    return Err(Error::usage("BAD_ARGUMENTS", "question is required"));
                }
                let timeout = args["timeout_seconds"].as_u64().unwrap_or(600).clamp(30, 3600);
                let choices: Vec<Value> = args["choices"].as_array().map(|a| a.iter().filter_map(|c| c.as_str()).map(|c| json!({ "label": c })).collect()).unwrap_or_default();
                let (id, token) = self.session().await?;
                let p = self.api.prompt(&id, token.as_deref(), &json!({ "question": question, "detail": args["context"].as_str().unwrap_or_default(), "choices": choices, "source": "mcp", "expires_in_seconds": timeout })).await?;
                let pid = p["id"].as_str().unwrap_or_default().to_owned();
                let deadline = Instant::now() + Duration::from_secs(timeout);
                while Instant::now() < deadline {
                    let left = deadline.saturating_duration_since(Instant::now()).as_secs().max(1);
                    let got = match self.api.wait(&pid, token.as_deref(), left.min(25)).await {
                        Ok(g) => g,
                        Err(_) => {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            continue;
                        }
                    };
                    match got["status"].as_str() {
                        Some("answered") => {
                            let text = got["answer_text"].as_str().filter(|s| !s.is_empty()).map(str::to_owned).or_else(|| {
                                let key = got["answer"].as_str()?;
                                got["choices"].as_array()?.iter().find(|c| c["key"] == key).and_then(|c| c["label"].as_str()).map(str::to_owned)
                            });
                            let _ = self.api.update(&id, token.as_deref(), &json!({ "status": "working" })).await;
                            return Ok(format!("The human answered: {}", text.unwrap_or_else(|| "(empty)".into())));
                        }
                        Some("open") => continue,
                        Some(other) => return Ok(format!("No answer: the question was {other}.")),
                        None => continue,
                    }
                }
                let _ = self.api.close(&pid, token.as_deref(), "expired").await;
                let _ = self.api.update(&id, token.as_deref(), &json!({ "status": "working" })).await;
                Ok(format!("No answer within {timeout} seconds. Decide without the human, or ask again later."))
            }
            "notify" => {
                let text = args["text"].as_str().unwrap_or_default();
                let (id, token) = self.session().await?;
                let r = self.api.notify(Some(&id), token.as_deref(), args["title"].as_str(), text).await?;
                Ok(match r["sent"].as_u64() {
                    Some(n) if n > 0 => format!("Sent to {n} device(s)."),
                    _ => format!("Not delivered: {}", r["reason"].as_str().unwrap_or("no device has notifications on")),
                })
            }
            "list_sessions" => {
                let v = self.api.sessions(args["status"].as_str()).await?;
                let lines: Vec<String> = v["sessions"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|s| {
                                let q = s["prompts"].as_array().and_then(|p| p.first()).and_then(|p| p["question"].as_str()).map(|q| format!(" asks: {q}")).unwrap_or_default();
                                format!("{} [{}] {} on {}{}", s["id"].as_str().unwrap_or(""), s["status"].as_str().unwrap_or(""), s["title"].as_str().unwrap_or(""), s["device"].as_str().unwrap_or(""), q)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(if lines.is_empty() { "No sessions.".into() } else { lines.join("\n") })
            }
            _ => Err(Error::usage("UNKNOWN_TOOL", format!("no tool {name}"))),
        }
    }
}

/// `w3bs fleet mcp`: newline-delimited JSON-RPC on stdin/stdout (MCP stdio transport).
pub async fn mcp_main(origin: &str) -> i32 {
    let api = match Api::connect(origin).await {
        Ok(a) => a,
        Err(e) => {
            eprintln!("w3bs fleet mcp: {}", e.message);
            return 1;
        }
    };
    let mut mcp = Mcp { api, session: None };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let out = |v: Value| {
        let mut o = std::io::stdout().lock();
        let _ = writeln!(o, "{v}");
        let _ = o.flush();
    };
    while let Some(line) = rx.recv().await {
        let msg: Value = match serde_json::from_str(&line) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let id = msg.get("id").cloned();
        let method = msg["method"].as_str().unwrap_or_default();
        let reply = match method {
            "initialize" => Some(json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "w3bs-fleet", "version": w3bs_core::engine::MANAGER_VERSION.to_string() },
                "instructions": "W3BS Fleet Agents: ask_human puts a question on the owner's phone and waits for the answer; notify sends a push; list_sessions shows their agent sessions.",
            })),
            "ping" => Some(json!({})),
            "tools/list" => Some(json!({ "tools": serde_json::from_str::<Value>(MCP_TOOLS).unwrap() })),
            "tools/call" => {
                let name = msg["params"]["name"].as_str().unwrap_or_default().to_owned();
                let args = msg["params"]["arguments"].clone();
                Some(match mcp.tool(&name, &args).await {
                    Ok(text) => json!({ "content": [{ "type": "text", "text": text }] }),
                    Err(e) => json!({ "content": [{ "type": "text", "text": format!("{} ({})", e.message, e.code) }], "isError": true }),
                })
            }
            _ if id.is_none() => None,
            _ => {
                out(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {method}") } }));
                None
            }
        };
        if let (Some(id), Some(result)) = (id, reply) {
            out(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        }
    }
    if let Some((id, token)) = &mcp.session {
        let _ = mcp.api.update(id, token.as_deref(), &json!({ "status": "finished" })).await;
    }
    0
}

// ------------------------------------------------------------------ owner commands

/// `w3bs fleet sessions`.
pub async fn sessions(origin: &str, status: Option<&str>) -> Result<Value> {
    let api = Api::account(origin).await?;
    let v = api.sessions(status).await?;
    Ok(json!({ "origin": origin, "sessions": v["sessions"] }))
}

/// `w3bs fleet answer <session> <answer>`: answers the session's waiting question. The answer
/// matches a choice by key or label (case-insensitive), otherwise it is sent as typed text.
pub async fn answer(origin: &str, session: &str, answer: &str) -> Result<Value> {
    let api = Api::account(origin).await?;
    let s = api.ok(reqwest::Method::GET, &format!("/api/fleet/agents/sessions/{session}"), None, None, "SESSIONS_FAILED").await?;
    let prompt = s["prompts"].as_array().and_then(|a| a.iter().find(|p| p["status"] == "open")).cloned().ok_or_else(|| Error::package("NO_QUESTION", "That session is not waiting for an answer."))?;
    let wanted = answer.trim().to_lowercase();
    let choice = prompt["choices"].as_array().and_then(|cs| cs.iter().find(|c| c["key"].as_str().is_some_and(|k| k.to_lowercase() == wanted) || c["label"].as_str().is_some_and(|l| l.to_lowercase() == wanted))).and_then(|c| c["key"].as_str()).map(str::to_owned);
    let body = match &choice {
        Some(k) => json!({ "choice": k }),
        None => json!({ "text": answer }),
    };
    let pid = prompt["id"].as_str().unwrap_or_default();
    let r = api.ok(reqwest::Method::POST, &format!("/api/fleet/agents/prompts/{pid}/answer"), None, Some(&body), "ANSWER_FAILED").await?;
    Ok(json!({ "session": session, "question": prompt["question"], "answer": r["answer_label"].as_str().map(str::to_owned).unwrap_or_else(|| answer.to_owned()), "via": r["answered_via"] }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<String> {
        plain_lines(s.as_bytes())
    }

    #[test]
    fn claude_permission_menu() {
        let screen = "\x1b[2K\x1b[1A\x1b[2K│ Bash command                                         │\r\n│   rm -rf node_modules                                 │\r\n│ Do you want to proceed?                              │\r\n│ \x1b[36m❯\x1b[39m 1. Yes                                        │\r\n│   2. Yes, and don't ask again for rm commands         │\r\n│   3. No, and tell Claude what to do differently (esc) │\r\n";
        let d = detect(&lines(screen)).expect("a menu");
        assert_eq!(d.kind, "choice");
        assert_eq!(d.question, "Do you want to proceed?");
        assert!(d.detail.contains("rm -rf node_modules"));
        assert_eq!(d.choices.len(), 3);
        assert_eq!(d.choices[0].1, "Yes");
        assert_eq!(d.keys_for(Some("1"), None).unwrap(), "\r");
        assert_eq!(d.keys_for(Some("3"), None).unwrap(), "\x1b[B\x1b[B\r");
        assert_eq!(d.keys_for(None, Some("hi")).unwrap(), "hi\r");
    }

    #[test]
    fn selection_moves_from_the_highlighted_line() {
        let d = detect(&lines("Which model?\n  1. Small\n› 2. Large\n  3. Huge\n")).unwrap();
        assert_eq!(d.keys_for(Some("1"), None).unwrap(), "\x1b[A\r");
        assert_eq!(d.keys_for(Some("3"), None).unwrap(), "\x1b[B\r");
    }

    #[test]
    fn yes_no_prompts() {
        for p in ["Proceed? [y/N] ", "Overwrite file? (y/n)", "Apply edit? (Y)es/(N)o [Yes]: ", "Continue [Y/n]: "] {
            let d = detect(&lines(&format!("working...\n{p}"))).unwrap_or_else(|| panic!("{p}"));
            assert_eq!(d.kind, "yesno", "{p}");
            assert_eq!(d.keys_for(Some("y"), None).unwrap(), "y\r");
        }
    }

    #[test]
    fn plain_question_and_non_questions() {
        assert_eq!(detect(&lines("What should the branch be called?")).unwrap().kind, "text");
        assert!(detect(&lines("anthony@dev2:~$ ")).is_none());
        assert!(detect(&lines("Compiling w3bs v0.1.25\nFinished release")).is_none());
        assert!(detect(&lines("? for shortcuts")).is_none());
        // A numbered list that is output, not a question.
        assert!(detect(&lines("Steps:\n1. build\n2. test\nDone.")).is_none());
    }

    #[test]
    fn settings_edit_keeps_other_hooks() {
        let mine = json!({ "model": "opus", "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "say done" }] }] } });
        let on = edit_settings(mine.clone(), Some("/home/a/.local/bin/w3bs"), 120);
        assert_eq!(on["model"], "opus");
        assert_eq!(on["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(on["hooks"]["PermissionRequest"][0]["hooks"][0]["command"], "/home/a/.local/bin/w3bs fleet hook permission-request");
        assert_eq!(on["hooks"]["PermissionRequest"][0]["hooks"][0]["timeout"], 150);
        let again = edit_settings(on.clone(), Some("/home/a/.local/bin/w3bs"), 120);
        assert_eq!(again, on, "on twice is on once");
        let off = edit_settings(on, None, 120);
        assert_eq!(off, mine);
        assert_eq!(edit_settings(json!({}), None, 120), json!({}));
    }

    #[test]
    fn tool_descriptions() {
        let (q, d) = describe_tool("Bash", &json!({ "command": "npm test" }));
        assert_eq!(q, "Claude wants to run a command");
        assert_eq!(d, "npm test");
        assert_eq!(describe_tool("mcp__github__create_pr", &json!({})).0, "Claude wants to use github · create_pr");
    }
}
