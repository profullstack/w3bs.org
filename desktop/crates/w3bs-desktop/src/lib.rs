//! `w3bs desktop`: Agentic Desktop Layer CLI, broker daemon, terminal control and MCP server.
//!
//! The whole program lives in this library so two executables can share it: `w3bs-desktop`
//! (the console CLI) and, on Windows, `w3bs-desktopw` (the same program linked for the GUI
//! subsystem, used to run the broker and the tray at logon without a console window).

mod background;
mod client;
mod control;
mod control_web;
#[cfg(target_os = "linux")]
mod drive_notify;
#[cfg(target_os = "linux")]
mod gnome_ext;
mod http_mcp;
mod mcp;
mod paths;
mod peer;
mod platform;
mod server;
#[cfg(target_os = "linux")]
mod shortcut;
mod transport;
#[cfg(target_os = "linux")]
mod tray;

use adl_broker::audit::Audit;
use adl_broker::store::AgentStore;
use adl_broker::{Broker, Config};
use adl_schema::*;
use base64::Engine as _;
use clap::{Args, Parser, Subcommand, ValueEnum};
use client::Client;
use serde_json::{json, Value};
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

const AFTER_HELP: &str = "\
Agent access starts Disabled. A human enables it from the native control (tray, panel extension
or `w3bs desktop control`); agents cannot enable themselves or approve their own requests.
The control app (`w3bs desktop control --open`, or Open control panel in the tray) shows
agents, tasks, approvals and activity in your browser at http://127.0.0.1:7801/control.
Non-desktop instances (containers, VMs, CI) with nobody at the screen start the broker with
`w3bs desktop daemon --enabled-by-default` instead: Enabled from startup, no native control.

Exit codes: 0 ok, 1 operation failed or outcome unknown, 2 invalid request, 3 human approval
required, 4 disabled or blocked, 5 busy (another agent holds the input lease), 6 the element or window changed
since it was seen (look again).

Docs: https://w3bs.org/desktop";

#[derive(Parser)]
#[command(name = "w3bs desktop", bin_name = "w3bs desktop", version, about = "Agentic Desktop Layer: let authorized agents operate your real desktop, behind your switch", after_help = AFTER_HELP)]
struct Cli {
    /// Print the raw JSON result
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum AdapterKind {
    /// Vela if running, else Hyprland (W3BS DE), else X11 on an X session that is not Plasma or GNOME (XFCE and other EWMH desktops), else the XDG portal backend (KDE Plasma, GNOME; windows from KWin or the W3BS GNOME Shell extension); never the mock
    Auto,
    /// X11 (XFCE and any EWMH desktop on an X server): XTEST input, RandR layout, EWMH windows, GetImage captures
    X11,
    /// Hyprland (W3BS DE): IPC for windows, wlroots virtual pointer/keyboard for input, grim for captures
    Hyprland,
    /// Vela compositor command socket (observation and interlocks; input needs VELA_DEBUG_INPUT)
    Vela,
    /// XDG RemoteDesktop/ScreenCast/Screenshot portals (KDE Plasma, GNOME); windows come from KWin or the GNOME Shell extension
    Portal,
    /// Windows (UI Automation + SendInput) or macOS (Accessibility + CGEvent) native backend
    Native,
    /// Linux: only the accessibility bus. Read and act on elements, start apps; no pointer, keys or screenshots. For containers and CI (Xvfb is enough)
    Accessibility,
    /// Deterministic fake desktop for tests and demos
    Mock,
}

#[derive(Args, Clone)]
struct AgentAuth {
    /// Registered agent name or id whose saved token to use (default: $W3BS_DESKTOP_TOKEN)
    #[arg(long, env = "W3BS_DESKTOP_AGENT")]
    agent: Option<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the local broker (normally started by the user service)
    Daemon {
        #[arg(long, value_enum, default_value = "auto")]
        adapter: AdapterKind,
        /// Allow enabling with no native control attached (headless test rigs only)
        #[arg(long, hide = true)]
        no_native_control: bool,
        /// Non-desktop instances (containers, VMs, CI) with nobody at the screen: start with agent
        /// access Enabled, need no tray/panel/control, and let `enable` skip the confirmation code.
        /// Never use it on a person's own desktop.
        #[arg(long, env = "W3BS_DESKTOP_ENABLED_BY_DEFAULT")]
        enabled_by_default: bool,
        /// Audit metadata retention in days
        #[arg(long, default_value_t = 7)]
        retention_days: u64,
        /// Also serve MCP over HTTP on this loopback address (e.g. 127.0.0.1:7801), so agents
        /// connect to the running broker instead of spawning `mcp serve --stdio`
        #[arg(long, value_name = "ADDR", env = "W3BS_DESKTOP_MCP_HTTP")]
        mcp_http: Option<String>,
        /// Where the browser channel finds DevTools (http://127.0.0.1:9222 or a ws:// browser URL).
        /// Default: TronBrowser's managed session (`w3bs desktop browser launch`), then any
        /// DevToolsActivePort in a TronBrowser, Chromium or Chrome profile, then 127.0.0.1:9222
        #[arg(long, value_name = "URL", env = "W3BS_DESKTOP_BROWSER_CDP")]
        browser_cdp: Option<String>,
    },
    /// Terminal native control: shows state, enable codes and approvals; quitting disables access
    #[command(long_about = "Terminal native control: the on/off switch for agent access, in a terminal.\n\nRun it, then type a command and press Enter:\n  enable            turn agent access on (your desktop may ask for permission the first time)\n  disable           turn it off\n  stop              cancel all agent activity but stay enabled\n  approvals         list requests waiting for you\n  approve <id>      allow one request; deny <id> refuses it\n  allow | deny      answer an agent asking to drive (the latest; add its id to pick one)\n  postpone [min]    ask again later (10 minutes, or the minutes given)\n  always            allow every agent without asking; `always off` turns asking back on\n  confirm           confirm an enable request started from another terminal\n  tasks, status     what agents are doing\n  open              open the control app in your browser\n  quit              leave (this also turns agent access off)\n\nKeep it open while agents work. The tray icon or GNOME panel menu does the same thing.\n\nWith --open it does not start the terminal control: it opens the control app (agents, tasks,\napprovals, activity) in your browser with a one-time sign-in link and exits. Closing the app\ndoes not turn agent access off; its Quit and disable button does.")]
    Control {
        /// Open the control app in your browser (one-time sign-in link, valid 60 s) and exit
        #[arg(long)]
        open: bool,
        /// With --open: print the sign-in link instead of starting a browser
        #[arg(long, requires = "open")]
        no_browser: bool,
    },
    /// Tray/menu-bar native control (StatusNotifierItem on Linux, a menu-bar item on macOS) with an emergency-stop shortcut; quitting disables access
    Tray {
        /// Wait up to this many seconds for the broker to come up (login items start together).
        /// Defaults to 60 so a session autostart that predates the flag still waits.
        #[arg(long, value_name = "SECONDS", default_value_t = 60)]
        wait_for_broker: u64,
    },
    /// Show the layer state
    Status {
        /// One line of waybar custom-module JSON (text, class off|on|driving|waiting, tooltip), for the W3BS DE bar
        #[arg(long)]
        waybar: bool,
    },
    /// Ask to enable agent access (confirm in the native control or with its code)
    Enable,
    /// Disable agent access and stop everything mediated by the layer
    Disable,
    /// Stop all agent activity (cancel tasks, revoke the lease) but stay enabled
    Stop {
        #[arg(long)]
        all: bool,
    },
    /// Diagnose the session, backend and permissions
    Doctor {
        /// Show the operating system's permission prompts for anything missing (macOS)
        #[arg(long)]
        prompt: bool,
    },
    /// What this desktop backend can do
    Capabilities,
    /// Register and manage agents
    #[command(subcommand)]
    Agents(AgentsCmd),
    /// Human approvals for requests that need them
    #[command(subcommand)]
    Approvals(ApprovalsCmd),
    /// Agents asking to drive this desktop: allow, deny, postpone, or always allow (away from the desk)
    #[command(subcommand)]
    Drive(DriveCmd),
    /// Steps an agent hands to you (CAPTCHA, 2FA code, sign-in, payment): list, done, cancel; `ask` is the agent side
    #[command(subcommand)]
    Human(HumanCmd),
    /// Screen memory: targets agents saved for the fast locate path (list, forget; remember and locate are the agent side)
    #[command(subcommand)]
    Memory(MemoryCmd),
    /// The browser channel: agents drive web pages through DevTools instead of screenshots
    #[command(subcommand)]
    Browser(BrowserCmd),
    /// Inspect and cancel tasks
    #[command(subcommand)]
    Tasks(TasksCmd),
    /// Local audit metadata (no screenshots, text or message bodies are kept)
    #[command(subcommand)]
    Audit(AuditCmd),
    /// Desktop Training Mode: record demonstrations of your own work for W3BS Training
    #[command(subcommand)]
    Training(TrainingCmd),
    /// Displays, their logical geometry and the layout generation (agent)
    Layout {
        #[command(flatten)]
        auth: AgentAuth,
    },
    /// Windows: list, focus, close, minimize, maximize, restore, move, resize (agent)
    #[command(subcommand)]
    Windows(WindowsCmd),
    /// Native applications by element: read a window as text, press and fill by reference (agent)
    #[command(subcommand)]
    Ui(UiCmd),
    /// Installed applications: list, launch (agent)
    #[command(subcommand)]
    Apps(AppsCmd),
    /// Clipboard text: get, set (agent; needs its own grant, see `agents add --grant`)
    #[command(subcommand)]
    Clipboard(ClipboardCmd),
    /// (agent) Run any MCP tool by name, e.g. `call ui_snapshot '{"app":"kate"}'`; `-` reads the JSON from stdin
    Call {
        tool: String,
        #[arg(default_value = "{}")]
        args: String,
        #[command(flatten)]
        auth: AgentAuth,
    },
    /// Print the guide for agents (a skill file: save it as SKILL.md, or let your agent read it here)
    Guide,
    /// Accessibility tree of a window (agent)
    Inspect {
        #[arg(long)]
        window: String,
        #[command(flatten)]
        auth: AgentAuth,
    },
    /// Screen capture (agent)
    #[command(subcommand)]
    Screen(ScreenCmd),
    /// Pointer control (agent; acquires the input lease for the duration of the command)
    #[command(subcommand)]
    Mouse(MouseCmd),
    /// Keyboard control (agent; acquires the input lease for the duration of the command)
    #[command(subcommand)]
    Keyboard(KeyboardCmd),
    /// Agent transport
    #[command(subcommand)]
    Mcp(McpCmd),
    /// Print the MCP setup for an agent client, or install the GNOME Shell extension
    Setup {
        #[arg(value_enum)]
        client: SetupClient,
        /// Registered agent name whose token file to use
        #[arg(long)]
        agent: Option<String>,
        /// Connect over HTTP to a broker started with `daemon --mcp-http` instead of stdio
        #[arg(long, value_name = "URL", num_args = 0..=1, default_missing_value = "http://127.0.0.1:7801/mcp")]
        http: Option<String>,
    },
}

#[derive(Subcommand)]
enum TrainingCmd {
    /// What the recorder is doing
    Status,
    /// Applications with open windows (ids to pass to --app)
    Apps,
    /// Observe my work: record approved applications until you finish
    Observe {
        /// Application id whose windows may be recorded (repeat); nothing else is captured
        #[arg(long = "app", required = true)]
        apps: Vec<String>,
        /// Let agents keep their input lease while recording (steps become mixed-origin)
        #[arg(long)]
        allow_agents: bool,
    },
    /// Teach this task: one deliberate demonstration with a goal
    Teach {
        /// File holding the goal (what you are about to do); sensitive text never goes in arguments
        #[arg(long)]
        goal_file: PathBuf,
        #[arg(long = "app", required = true)]
        apps: Vec<String>,
        #[arg(long)]
        allow_agents: bool,
    },
    /// Pause recording (anything may pause; resuming needs you)
    Pause,
    /// Resume a paused recording
    Resume,
    /// Mark a task boundary (observe mode starts a new task here)
    Mark,
    /// Add your own explanation from a file
    Explain {
        #[arg(long)]
        from_file: PathBuf,
    },
    /// Finish and hand the recording to W3BS Training for review
    Finish {
        #[arg(long, value_enum)]
        outcome: Option<TrainingOutcome>,
    },
    /// Throw the current recording away
    Discard,
    /// Delete recent activity: what the recorder holds, then (in a terminal) W3BS Training's copy
    Forget {
        /// How far back, e.g. 10m, 2h, 1d
        #[arg(long)]
        last: String,
    },
    /// Retry handing finished recordings to W3BS Training
    Handoff,
    /// Open the Training section of the control app (one-time sign-in link)
    Open {
        #[arg(long)]
        no_browser: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum TrainingOutcome {
    Success,
    Partial,
    Failure,
    Interrupted,
    Unknown,
}

fn parse_last(s: &str) -> Result<u64> {
    let (n, unit) = s.trim().split_at(s.trim().len().saturating_sub(1));
    let n: u64 = n.parse().map_err(|_| AdlError::invalid("--last takes a duration like 30s, 10m, 2h or 1d"))?;
    let ms = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(AdlError::invalid("--last takes a duration like 30s, 10m, 2h or 1d")),
    };
    Ok(n * ms)
}

fn training_line(v: &Value) -> String {
    let mut s = format!("Training: {}", v["state"].as_str().unwrap_or("?").to_uppercase());
    if let Some(r) = v["reason"].as_str() {
        s += &format!(" ({r})");
    }
    if let Some(r) = v["recording"].as_object() {
        s += &format!(
            "\n{} · {} frame(s), {} step(s), {} gap(s){} · apps: {}",
            if r["mode"] == "teach" { format!("Teach: {}", r["goal"].as_str().unwrap_or("")) } else { "Observe my work".into() },
            r["frames"], r["steps"], r["gaps"],
            if r["excluded_now"].is_string() { " · not capturing (outside approved apps)" } else { "" },
            r["applications"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).unwrap_or_default()
        );
    }
    if let Some(p) = v["pending_handoffs"].as_array().filter(|p| !p.is_empty()) {
        s += &format!("\n{} recording(s) waiting for W3BS Training: `w3bs desktop training handoff`", p.len());
    }
    s += &format!("\nAgent input leases: {}", v["agent_leases"].as_str().unwrap_or(""));
    s
}

#[derive(Clone, Copy, ValueEnum)]
enum SetupClient {
    ClaudeCode,
    Opencode,
    Codex,
    /// Install and enable the bundled GNOME Shell extension (top-bar control + window data)
    GnomeExtension,
}

#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum Preset {
    /// Windows, accessibility and screenshots only; no input
    Observe,
    /// Pointer and keyboard confined to the --app allowlist
    Restricted,
    /// Whole-desktop observation and input, and the browser through DevTools (business-intent limits cannot be enforced)
    Broad,
    /// Nothing until updated
    None,
}

#[derive(Subcommand)]
enum AgentsCmd {
    /// Register an agent and save its token (0600) for MCP setup
    Add {
        name: String,
        #[arg(long, value_enum, default_value = "observe")]
        preset: Preset,
        /// App id (or prefix*) the agent may act on in restricted mode; repeatable
        #[arg(long = "app")]
        apps: Vec<String>,
        /// Action kinds or `input` that need per-request approval, e.g. type, shortcut
        #[arg(long = "approve-for")]
        approve_for: Vec<String>,
        /// Also grant something no preset includes, e.g. clipboard_read, clipboard_write; repeatable
        #[arg(long = "grant")]
        grants: Vec<String>,
        /// Grant expiry in hours
        #[arg(long)]
        hours: Option<u64>,
        /// Print the token instead of saving it
        #[arg(long)]
        print_token: bool,
    },
    List,
    /// Replace an agent's policy with a preset or a JSON policy file
    Update {
        agent: String,
        #[arg(long)]
        policy: String,
        #[arg(long = "app")]
        apps: Vec<String>,
        /// Also grant something no preset includes, e.g. clipboard_read, clipboard_write; repeatable
        #[arg(long = "grant")]
        grants: Vec<String>,
    },
    Revoke { agent: String },
    Remove { agent: String },
}

#[derive(Subcommand)]
enum ApprovalsCmd {
    List,
    Approve { id: String },
    Deny { id: String },
}

#[derive(Subcommand)]
enum DriveCmd {
    /// Agents waiting for your answer, and the answers you gave
    List,
    /// Let this agent drive for its current task
    Allow { id: String },
    /// Refuse this agent for its current task
    Deny { id: String },
    /// Ask again later; until then the agent is told to wait
    Postpone {
        id: String,
        /// Minutes to wait before asking again (1-240)
        #[arg(long, default_value_t = 10)]
        minutes: u64,
    },
    /// Allow this request and every later one without asking, until `always-allow off`
    Always { id: String },
    /// Turn "always allow" on (you are away) or off (ask before every agent drives)
    AlwaysAllow {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
}

#[derive(Subcommand)]
enum HumanCmd {
    /// Steps agents handed you, and how they ended
    List,
    /// You did the step; the agent looks at the screen again and carries on
    Done { id: String },
    /// You will not do it; the agent stops and tells its user
    Cancel { id: String },
    /// (agent) Hand a step to the person and wait for them. Agents never solve CAPTCHAs themselves.
    Ask {
        #[arg(long, value_parser = ["captcha", "two_factor", "login", "payment", "other"], default_value = "other")]
        kind: String,
        /// What the person should do, e.g. "Solve the CAPTCHA in Firefox, then press Done"
        message: String,
        #[command(flatten)]
        auth: AgentAuth,
    },
}

#[derive(Subcommand)]
enum BrowserCmd {
    /// Can DevTools control a browser right now (which one, where, how many pages)
    Status,
    /// Start the agents' own TronBrowser with a loopback DevTools port (`tron browser launch`).
    /// It is a separate profile: your everyday browser is never opened to DevTools
    Launch {
        /// TronBrowser profile name (~/.tronbrowser-NAME); keeps its sign-ins between launches
        #[arg(long, default_value = "agent")]
        profile: String,
        /// DevTools port on 127.0.0.1 (0 picks a free one)
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// No window (servers and rigs)
        #[arg(long)]
        headless: bool,
    },
    /// (agent) Run one browser_* tool, e.g. `call browser_snapshot` or `call browser_click '{"uid": 42}'`
    Call {
        /// Tool name as the MCP server lists it (browser_snapshot, browser_click, browser_fill, ...)
        tool: String,
        /// Tool arguments as a JSON object
        #[arg(default_value = "{}")]
        args: String,
        /// browser_screenshot: write the PNG here instead of printing base64
        #[arg(long)]
        out: Option<PathBuf>,
        #[command(flatten)]
        auth: AgentAuth,
    },
}

#[derive(Subcommand)]
enum MemoryCmd {
    /// Saved targets (metadata only), for every agent or one
    List {
        #[arg(long)]
        of: Option<String>,
    },
    /// Delete an agent's saved targets: one label, or all of them
    Forget { agent: String, label: Option<String> },
    /// (agent) Find a saved target on a fresh capture of a display
    Locate {
        #[arg(long)]
        display: String,
        #[arg(long)]
        min_score: Option<f32>,
        label: String,
        #[command(flatten)]
        auth: AgentAuth,
    },
    /// (agent) Save the patch around a point of your latest capture under a label
    Remember {
        #[arg(long)]
        capture: String,
        #[arg(long)]
        x: f64,
        #[arg(long)]
        y: f64,
        #[arg(long)]
        radius: Option<u32>,
        label: String,
        #[command(flatten)]
        auth: AgentAuth,
    },
}

#[derive(Subcommand)]
enum TasksCmd {
    List,
    Inspect { id: String },
    Cancel { id: String },
}

#[derive(Subcommand)]
enum AuditCmd {
    Export,
    Delete,
}

#[derive(Subcommand)]
enum WindowsCmd {
    List {
        #[command(flatten)]
        auth: AgentAuth,
    },
    Focus(OnWindow),
    /// Ask it to close, as its close button does
    Close(OnWindow),
    Minimize(OnWindow),
    Maximize(OnWindow),
    Restore(OnWindow),
    Move {
        #[arg(long, allow_hyphen_values = true)]
        x: f64,
        #[arg(long, allow_hyphen_values = true)]
        y: f64,
        #[command(flatten)]
        on: OnWindow,
    },
    Resize {
        #[arg(long)]
        width: f64,
        #[arg(long)]
        height: f64,
        #[command(flatten)]
        on: OnWindow,
    },
}

#[derive(Args, Clone)]
struct OnWindow {
    /// Window id (`windows list`); default: the focused window
    #[arg(long)]
    window: Option<String>,
    /// Or an application id or window title, when that leaves one window
    #[arg(long, conflicts_with = "window")]
    app: Option<String>,
    #[command(flatten)]
    auth: AgentAuth,
}

#[derive(Args, Clone)]
struct InWindow {
    #[command(flatten)]
    on: OnWindow,
    /// Only the part under this reference
    #[arg(long)]
    root: Option<String>,
}

#[derive(Args, Clone)]
struct Pick {
    /// button, textbox, checkbox, menuitem, ...
    #[arg(long)]
    role: Option<String>,
    /// The element's name contains this
    #[arg(long)]
    name: Option<String>,
    /// Its name or value contains this
    #[arg(long)]
    text: Option<String>,
    /// It is checked, selected, expanded, focused, disabled, ... (`!checked` for not)
    #[arg(long)]
    state: Option<String>,
    /// Equal, not just contained
    #[arg(long)]
    exact: bool,
}

#[derive(Args, Clone)]
struct OnRef {
    /// Element reference, e.g. @e12
    #[arg(value_name = "REF")]
    reference: String,
    #[command(flatten)]
    auth: AgentAuth,
}

#[derive(Args, Clone)]
struct TextIn {
    /// Read the text from a file (text is never taken from arguments)
    #[arg(long, conflicts_with = "stdin")]
    from_file: Option<PathBuf>,
    /// Read the text from standard input
    #[arg(long)]
    stdin: bool,
}

impl TextIn {
    fn read(&self) -> Result<String> {
        match (&self.from_file, self.stdin) {
            (Some(f), _) => std::fs::read_to_string(f).map_err(|e| AdlError::invalid(format!("{}: {e}", f.display()))),
            (None, true) => {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s).map_err(|e| AdlError::invalid(e.to_string()))?;
                Ok(s)
            }
            (None, false) => Err(AdlError::invalid("pass --from-file PATH or --stdin; text is never taken from arguments")),
        }
    }
}

#[derive(Subcommand)]
enum UiCmd {
    /// Read a window as an outline of elements with references
    Snapshot {
        /// Only elements that can be acted on
        #[arg(long, short)]
        interactive: bool,
        #[arg(long)]
        depth: Option<usize>,
        #[arg(long)]
        max_lines: Option<usize>,
        /// Add each element's rectangle
        #[arg(long)]
        bounds: bool,
        #[command(flatten)]
        at: InWindow,
    },
    /// Find elements by role, name, text or state
    Find {
        #[command(flatten)]
        pick: Pick,
        #[arg(long)]
        limit: Option<usize>,
        #[command(flatten)]
        at: InWindow,
    },
    /// One element now, or one thing about it (name, value, role, states, actions, bounds)
    Get {
        #[command(flatten)]
        on: OnRef,
        #[arg(long, value_parser = ["name", "value", "role", "states", "actions", "bounds", "window"])]
        field: Option<String>,
    },
    /// Is the element checked, focused, ...? Prints true or false; exit code 1 for false
    Is {
        #[arg(value_name = "REF")]
        reference: String,
        /// enabled, checked, selected, expanded, focused, ... or any of them with ! in front
        state: String,
        #[command(flatten)]
        auth: AgentAuth,
    },
    /// Wait for an element, an element's state, or a window; exit code 1 when time runs out
    Wait {
        #[command(flatten)]
        pick: Pick,
        /// Wait for this element to have --state
        #[arg(long = "ref")]
        reference: Option<String>,
        /// Wait until it is gone instead
        #[arg(long)]
        gone: bool,
        /// Wait for a window whose title contains this
        #[arg(long)]
        window_title: Option<String>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[command(flatten)]
        at: InWindow,
    },
    /// Press it through its accessibility action (--pointer: with the real mouse)
    Click {
        #[arg(long)]
        pointer: bool,
        #[command(flatten)]
        on: OnRef,
    },
    /// Replace a field's text
    Fill {
        #[command(flatten)]
        on: OnRef,
        #[command(flatten)]
        text: TextIn,
    },
    /// Focus it and type with the real keyboard
    Type {
        #[command(flatten)]
        on: OnRef,
        #[command(flatten)]
        text: TextIn,
    },
    /// Focus it and press a key, e.g. Enter or Ctrl+A
    Press {
        #[command(flatten)]
        on: OnRef,
        key: String,
    },
    Clear(OnRef),
    Focus(OnRef),
    Toggle(OnRef),
    Check(OnRef),
    Uncheck(OnRef),
    Select(OnRef),
    Expand(OnRef),
    Collapse(OnRef),
    /// Bring it into view
    ScrollTo(OnRef),
    /// Turn the wheel over it (positive is down)
    Scroll {
        #[command(flatten)]
        on: OnRef,
        #[arg(long, default_value_t = 3, allow_hyphen_values = true)]
        steps: i32,
    },
    /// Set a slider or number box
    SetValue {
        #[command(flatten)]
        on: OnRef,
        #[arg(allow_hyphen_values = true)]
        value: f64,
    },
    DoubleClick(OnRef),
    RightClick(OnRef),
    Hover(OnRef),
    /// Run several tool calls from a JSON array on stdin or in a file; stops at the first failure
    Batch {
        #[arg(long)]
        from_file: Option<PathBuf>,
        #[command(flatten)]
        auth: AgentAuth,
    },
}

#[derive(Subcommand)]
enum AppsCmd {
    List {
        #[command(flatten)]
        auth: AgentAuth,
    },
    /// Start an application by id or name and wait for its window
    Launch {
        app: String,
        #[command(flatten)]
        auth: AgentAuth,
    },
}

#[derive(Subcommand)]
enum ClipboardCmd {
    Get {
        #[command(flatten)]
        auth: AgentAuth,
    },
    Set {
        #[command(flatten)]
        text: TextIn,
        #[command(flatten)]
        auth: AgentAuth,
    },
}

/// A CLI command that is one MCP tool call: its name, arguments and who makes it.
type ToolCall = (&'static str, Value, AgentAuth);

/// An object without its empty fields.
fn compact(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.retain(|_, v| !v.is_null() && *v != json!(false));
    }
    v
}

fn on_window(on: &OnWindow, mut v: Value) -> Value {
    v["window"] = json!(on.window);
    v["app"] = json!(on.app);
    compact(v)
}

fn in_window(at: &InWindow, mut v: Value) -> Value {
    v["root"] = json!(at.root);
    on_window(&at.on, v)
}

fn picked(p: &Pick, mut v: Value) -> Value {
    v["role"] = json!(p.role);
    v["name"] = json!(p.name);
    v["text"] = json!(p.text);
    v["state"] = json!(p.state);
    v["exact"] = json!(p.exact);
    v
}

fn ui_call(c: &UiCmd) -> Result<ToolCall> {
    let act = |on: &OnRef, op: &str, mut v: Value| {
        v["ref"] = json!(on.reference);
        v["op"] = json!(op);
        Ok(("ui_act", v, on.auth.clone()))
    };
    let none = || json!({});
    match c {
        UiCmd::Snapshot { interactive, depth, max_lines, bounds, at } => Ok(("ui_snapshot", in_window(at, json!({"interactive": interactive, "depth": depth, "max_lines": max_lines, "bounds": bounds})), at.on.auth.clone())),
        UiCmd::Find { pick, limit, at } => Ok(("ui_find", in_window(at, picked(pick, json!({"limit": limit}))), at.on.auth.clone())),
        UiCmd::Get { on, .. } => Ok(("ui_get", json!({"ref": on.reference}), on.auth.clone())),
        UiCmd::Is { reference, auth, .. } => Ok(("ui_get", json!({"ref": reference}), auth.clone())),
        UiCmd::Wait { pick, reference, gone, window_title, timeout_ms, at } => Ok(("ui_wait", in_window(at, picked(pick, json!({"ref": reference, "gone": gone, "window_title": window_title, "timeout_ms": timeout_ms}))), at.on.auth.clone())),
        UiCmd::Click { pointer, on } => act(on, if *pointer { "pointer_click" } else { "press" }, none()),
        UiCmd::Fill { on, text } => act(on, "set_text", json!({"text": text.read()?})),
        UiCmd::Type { on, text } => act(on, "type", json!({"text": text.read()?})),
        UiCmd::Press { on, key } => act(on, "press_key", json!({"key": key})),
        UiCmd::Clear(on) => act(on, "clear", none()),
        UiCmd::Focus(on) => act(on, "focus", none()),
        UiCmd::Toggle(on) => act(on, "toggle", none()),
        UiCmd::Check(on) => act(on, "check", none()),
        UiCmd::Uncheck(on) => act(on, "uncheck", none()),
        UiCmd::Select(on) => act(on, "select", none()),
        UiCmd::Expand(on) => act(on, "expand", none()),
        UiCmd::Collapse(on) => act(on, "collapse", none()),
        UiCmd::ScrollTo(on) => act(on, "scroll_to", none()),
        UiCmd::Scroll { on, steps } => act(on, "scroll", json!({"steps": steps})),
        UiCmd::SetValue { on, value } => act(on, "set_value", json!({"value": value})),
        UiCmd::DoubleClick(on) => act(on, "double_click", none()),
        UiCmd::RightClick(on) => act(on, "right_click", none()),
        UiCmd::Hover(on) => act(on, "hover", none()),
        UiCmd::Batch { from_file, auth } => {
            let text = TextIn { from_file: from_file.clone(), stdin: true }.read()?;
            let steps: Value = serde_json::from_str(&text).map_err(|e| AdlError::invalid(format!("a batch is a JSON array of {{tool, args}}: {e}")))?;
            Ok(("desktop_batch", json!({"steps": steps}), auth.clone()))
        }
    }
}

fn window_call(c: &WindowsCmd) -> Option<ToolCall> {
    let on = |on: &OnWindow, v: Value| Some(("window_act", on_window(on, v), on.auth.clone()));
    match c {
        WindowsCmd::List { .. } => None,
        WindowsCmd::Focus(w) => on(w, json!({"op": "focus"})),
        WindowsCmd::Close(w) => on(w, json!({"op": "close"})),
        WindowsCmd::Minimize(w) => on(w, json!({"op": "minimize"})),
        WindowsCmd::Maximize(w) => on(w, json!({"op": "maximize"})),
        WindowsCmd::Restore(w) => on(w, json!({"op": "restore"})),
        WindowsCmd::Move { x, y, on: w } => on(w, json!({"op": "move", "x": x, "y": y})),
        WindowsCmd::Resize { width, height, on: w } => on(w, json!({"op": "resize", "width": width, "height": height})),
    }
}

/// Run one tool for a one-shot command.
fn run_tool(tool: &str, args: &Value, auth: &AgentAuth) -> Result<Value> {
    mcp::Session::open(&token_for(auth)?, json!({"client": "cli"}))?.one_shot(tool, args)
}

/// What a finished `ui` command prints, and its exit code.
fn ui_output(c: &UiCmd, v: Value, json_out: bool) -> (Value, i32) {
    match c {
        UiCmd::Is { state, .. } => {
            let (neg, want) = state.strip_prefix('!').map_or((false, state.as_str()), |s| (true, s));
            let has = |s: &str| v["states"].as_array().is_some_and(|a| a.iter().any(|x| x == s));
            let yes = (match want {
                "enabled" => !has("disabled"),
                "visible" => !has("offscreen"),
                s => has(s),
            }) != neg;
            (if json_out { json!({"is": yes, "element": v}) } else { json!(yes.to_string()) }, !yes as i32)
        }
        UiCmd::Get { field: Some(f), .. } => (v.get(f).cloned().unwrap_or(json!("")), 0),
        UiCmd::Wait { .. } => {
            let code = (v["met"] != true) as i32;
            (v, code)
        }
        UiCmd::Batch { .. } => {
            let code = (v["outcome"] != "completed") as i32;
            (v, code)
        }
        UiCmd::Snapshot { .. } if !json_out => (json!(format!("window {} ({}) {:?}{}\n{}", v["window"].as_str().unwrap_or(""), v["app"].as_str().unwrap_or(""), v["title"].as_str().unwrap_or(""), if v["complete"] == true { "" } else { " (incomplete)" }, v["snapshot"].as_str().unwrap_or("").trim_end())), 0),
        UiCmd::Find { .. } if !json_out => {
            let one = |e: &Value| {
                let s = |k: &str| e[k].as_str().unwrap_or("").to_string();
                let states: Vec<_> = e["states"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                format!("{} {} {:?}{}{}", s("ref"), s("role"), s("name"), e["value"].as_str().map(|v| format!(" value={v:?}")).unwrap_or_default(), states.iter().map(|s| format!(" {s}")).collect::<String>())
            };
            (json!(v["elements"].as_array().into_iter().flatten().map(one).collect::<Vec<_>>().join("\n")), 0)
        }
        _ => (v, 0),
    }
}

#[derive(Subcommand)]
enum ScreenCmd {
    Capture {
        #[arg(long)]
        display: String,
        #[arg(long)]
        output: PathBuf,
        /// Box this window's elements and number them with their references (id, or application)
        #[arg(long, value_name = "WINDOW")]
        annotate: Option<String>,
        #[command(flatten)]
        auth: AgentAuth,
    },
    /// Wait for a display to change and settle, then save only the rectangle that changed
    /// (the whole display the first time)
    Watch {
        #[arg(long)]
        display: String,
        /// Where to write the PNG, when there is one
        #[arg(long)]
        output: Option<PathBuf>,
        /// Longest wait
        #[arg(long, default_value_t = 3000)]
        timeout_ms: u64,
        /// How long the display must be still
        #[arg(long, default_value_t = 250)]
        settle_ms: u64,
        /// Smallest change worth reporting
        #[arg(long, default_value_t = 200)]
        min_pixels: u32,
        /// Forget what was seen before and return the whole display
        #[arg(long)]
        reset: bool,
        #[command(flatten)]
        auth: AgentAuth,
    },
}

#[derive(Args, Clone)]
struct Where {
    #[arg(long, allow_hyphen_values = true)]
    x: Option<f64>,
    #[arg(long, allow_hyphen_values = true)]
    y: Option<f64>,
    /// Coordinates are relative to this display
    #[arg(long, conflicts_with_all = ["window", "capture"])]
    display: Option<String>,
    /// Coordinates are relative to this window, which must be the one under the pointer
    #[arg(long, conflicts_with = "capture")]
    window: Option<String>,
    /// Coordinates are pixels of this screenshot
    #[arg(long)]
    capture: Option<String>,
}

impl Where {
    fn space(&self) -> Value {
        match (&self.display, &self.window, &self.capture) {
            (Some(d), _, _) => json!({"space": "display", "display": d}),
            (_, Some(w), _) => json!({"space": "window", "window": w}),
            (_, _, Some(c)) => json!({"space": "capture", "capture": c}),
            _ => json!({"space": "desktop"}),
        }
    }
    fn at(&self, x: f64, y: f64) -> Value {
        let mut p = self.space();
        p["x"] = json!(x);
        p["y"] = json!(y);
        p
    }
    fn point(&self) -> Option<Value> {
        Some(self.at(self.x?, self.y?))
    }
}

fn pair(s: &str) -> Result<(f64, f64), String> {
    let (a, b) = s.split_once(',').ok_or("expected X,Y")?;
    Ok((a.trim().parse().map_err(|_| "bad X")?, b.trim().parse().map_err(|_| "bad Y")?))
}

#[derive(Subcommand)]
enum MouseCmd {
    Move {
        #[command(flatten)]
        at: Where,
        #[command(flatten)]
        auth: AgentAuth,
    },
    Click {
        #[arg(long, default_value = "left")]
        button: String,
        #[arg(long, default_value_t = 1)]
        count: u8,
        #[command(flatten)]
        at: Where,
        #[command(flatten)]
        auth: AgentAuth,
    },
    Drag {
        #[arg(long, value_parser = pair, allow_hyphen_values = true)]
        from: (f64, f64),
        #[arg(long, value_parser = pair, allow_hyphen_values = true)]
        to: (f64, f64),
        #[arg(long, default_value_t = 20)]
        steps: u32,
        #[command(flatten)]
        at: Where,
        #[command(flatten)]
        auth: AgentAuth,
    },
    Scroll {
        #[arg(long, default_value = "vertical")]
        axis: String,
        #[arg(long, allow_hyphen_values = true)]
        steps: i32,
        #[command(flatten)]
        at: Where,
        #[command(flatten)]
        auth: AgentAuth,
    },
}

#[derive(Subcommand)]
enum KeyboardCmd {
    /// Type text from a file or stdin (never from arguments, to keep it out of shell history)
    Type {
        #[arg(long)]
        window: Option<String>,
        #[arg(long, conflicts_with = "stdin")]
        from_file: Option<PathBuf>,
        #[arg(long)]
        stdin: bool,
        #[command(flatten)]
        auth: AgentAuth,
    },
    Press {
        #[arg(long)]
        window: Option<String>,
        #[arg(long)]
        key: String,
        #[command(flatten)]
        auth: AgentAuth,
    },
    Shortcut {
        #[arg(long)]
        window: Option<String>,
        #[arg(long)]
        keys: String,
        #[command(flatten)]
        auth: AgentAuth,
    },
}

#[derive(Subcommand)]
enum McpCmd {
    /// Serve MCP over stdio for one agent
    Serve {
        #[arg(long)]
        stdio: bool,
        #[command(flatten)]
        auth: AgentAuth,
    },
}

fn exit_code(e: &AdlError) -> i32 {
    match e.code {
        ErrorCode::Invalid | ErrorCode::NotFound => 2,
        ErrorCode::ApprovalRequired => 3,
        ErrorCode::Disabled | ErrorCode::Blocked | ErrorCode::Unauthenticated | ErrorCode::Denied => 4,
        ErrorCode::Busy => 5,
        ErrorCode::TargetStale => 6,
        _ => 1,
    }
}

fn fail(e: AdlError, json_out: bool) -> ! {
    if json_out {
        println!("{}", json!({"error": e}));
    } else {
        eprintln!("error: {e}");
        if !e.details.is_null() {
            eprintln!("       {}", e.details);
        }
    }
    std::process::exit(exit_code(&e));
}

fn control_client() -> Result<Client> {
    Client::connect(&paths::control_socket())
}

fn token_for(auth: &AgentAuth) -> Result<String> {
    if let Some(name) = &auth.agent {
        let path = paths::token_file(name);
        return std::fs::read_to_string(&path).map(|s| s.trim().to_string()).map_err(|e| AdlError::new(ErrorCode::Unauthenticated, format!("{}: {e}; register with `w3bs desktop agents add {name}`", path.display())));
    }
    std::env::var("W3BS_DESKTOP_TOKEN").map_err(|_| AdlError::new(ErrorCode::Unauthenticated, "pass --agent NAME or set W3BS_DESKTOP_TOKEN"))
}

fn agent_client(auth: &AgentAuth) -> Result<Client> {
    let token = token_for(auth)?;
    let mut c = Client::connect(&paths::agent_socket())?;
    c.call("hello", json!({"token": token, "client": "cli"}))?;
    Ok(c)
}

/// Take the input lease, waiting (bounded) while the person at the desktop answers the drive
/// prompt, so an agent's first click does not fail just because nobody has looked yet.
/// `W3BS_DESKTOP_DRIVE_WAIT_S` sets the wait (default 120, 0 = do not wait).
pub(crate) fn acquire_lease(c: &mut Client, task: &str, ttl_ms: Option<&Value>) -> Result<Value> {
    let wait = std::env::var("W3BS_DESKTOP_DRIVE_WAIT_S").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(120);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait);
    let mut said = false;
    loop {
        match c.call("lease.acquire", json!({"task": task, "ttl_ms": ttl_ms})) {
            Err(e) if e.code == ErrorCode::ApprovalRequired && e.details.get("drive_request_id").is_some() && std::time::Instant::now() < deadline => {
                if !said {
                    eprintln!("w3bs desktop: waiting for the person at the desktop to allow this agent to drive (Allow, Deny, Postpone or Always allow)");
                    said = true;
                }
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
            r => return r,
        }
    }
}

/// Wait (bounded) for the person to finish a step an agent handed them. Returns the step as it
/// stands: `done`, `cancelled`, `expired`, or still `pending` when the wait ran out.
/// `W3BS_DESKTOP_HUMAN_WAIT_S` sets the wait (default 120, 0 = do not wait).
pub(crate) fn wait_human_step(c: &mut Client, id: &str) -> Result<Value> {
    let wait = std::env::var("W3BS_DESKTOP_HUMAN_WAIT_S").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(120);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait);
    loop {
        let h = c.call("human_step.status", json!({"human_step": id}))?;
        if h["status"] != "pending" || std::time::Instant::now() >= deadline {
            return Ok(h);
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

/// One CLI input command = begin task, take lease, run one batch, end task.
fn run_input(auth: &AgentAuth, what: &str, window: Option<String>, actions: Vec<Value>) -> Result<Value> {
    let mut c = agent_client(auth)?;
    let task = c.call("task.begin", json!({"description": format!("cli: {what}")}))?;
    let id = task["id"].as_str().unwrap_or_default().to_string();
    let result = acquire_lease(&mut c, &id, None).and_then(|_| c.call("input", json!({"task": id, "target": {"window": window}, "actions": actions})));
    let outcome = match &result {
        Ok(r) if r["outcome"] == "completed" => "completed",
        Ok(_) => "failed",
        Err(_) => "cancelled",
    };
    let _ = c.call("task.end", json!({"task": id, "outcome": outcome}));
    let r = result?;
    if r["outcome"] != "completed" {
        let e: AdlError = serde_json::from_value(r["error"].clone()).unwrap_or_else(|_| AdlError::internal(format!("batch {}", r["outcome"])));
        return Err(e.with_details(json!({"outcome": r["outcome"], "actions_completed": r["actions_completed"]})));
    }
    Ok(r)
}

/// `w3bs desktop browser launch`: TronBrowser's managed session is the agent browser. The broker
/// finds it through the session descriptor `tron` writes, so nothing else needs configuring.
fn browser_launch(profile: &str, port: u16, headless: bool) -> Result<Value> {
    let mut cmd = std::process::Command::new("tron");
    cmd.args(["browser", "launch", "--profile", profile, "--port", &port.to_string(), "--force"]);
    if headless {
        cmd.arg("--headless");
    }
    let status = cmd.status().map_err(|e| {
        AdlError::new(ErrorCode::Blocked, format!("could not run `tron` ({e}). Install TronBrowser (curl -fsSL https://tronbrowser.dev/install.sh | sh), or start Chrome/Chromium with --remote-debugging-port=9222 --user-data-dir=<a separate profile> and set W3BS_DESKTOP_BROWSER_CDP=http://127.0.0.1:9222 for the daemon"))
    })?;
    if !status.success() {
        return Err(AdlError::new(ErrorCode::Blocked, format!("`tron browser launch` failed ({status})")));
    }
    match control_client().and_then(|mut c| c.call("browser.probe", json!({}))) {
        Ok(v) if v["available"] == true => Ok(v),
        Ok(v) => Err(AdlError::new(ErrorCode::Blocked, "TronBrowser started but the desktop layer cannot reach its DevTools port").with_details(v)),
        Err(_) => Ok(json!({"launched": true, "note": "the desktop layer daemon is not running; it will find this browser when it starts"})),
    }
}

fn preset_policy(p: Preset, apps: Vec<String>, approve_for: Vec<String>, hours: Option<u64>) -> Policy {
    use Capability::*;
    let (mode, caps): (ControlMode, &[Capability]) = match p {
        Preset::Observe => (ControlMode::BroadDesktop, &[Windows, Accessibility, ScreenCapture]),
        Preset::Restricted => (ControlMode::Restricted, &[Windows, Accessibility, Pointer, Keyboard]),
        Preset::Broad => (ControlMode::BroadDesktop, &[Windows, Accessibility, ScreenCapture, Pointer, Keyboard, Browser]),
        Preset::None => (ControlMode::Restricted, &[]),
    };
    Policy {
        capabilities: caps.iter().copied().collect(),
        mode,
        apps,
        approval_required_for: approve_for.into_iter().collect(),
        max_actions_per_minute: 0,
        expires_at_ms: hours.map(|h| adl_broker::util::now_ms() + h * 3_600_000),
    }
}

fn with_grants(mut p: Policy, grants: &[String]) -> Result<Policy> {
    for g in grants {
        p.capabilities.insert(serde_json::from_value(json!(g)).map_err(|_| AdlError::invalid(format!("unknown grant {g:?}; for example clipboard_read or clipboard_write")))?);
    }
    Ok(p)
}

fn save_token(name: &str, token: &str) -> std::io::Result<PathBuf> {
    let path = paths::token_file(name);
    let dir = path.parent().unwrap();
    let mut db = std::fs::DirBuilder::new();
    db.recursive(true);
    let mut oo = std::fs::OpenOptions::new();
    oo.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        db.mode(0o700);
        oo.mode(0o600);
    }
    // Windows: %LOCALAPPDATA% is already private to the user.
    db.create(dir)?;
    let mut f = oo.open(&path)?;
    f.write_all(token.as_bytes())?;
    Ok(path)
}

fn print(v: &Value, json_out: bool) {
    if json_out || !v.is_string() {
        println!("{}", serde_json::to_string_pretty(v).unwrap());
    } else {
        println!("{}", v.as_str().unwrap());
    }
}

/// The W3BS DE bar's agent indicator: off, on, which agent is driving, or a person is needed.
fn waybar_status(v: &Value, agents: &Value) -> Value {
    let name = |id: &str| agents.as_array().and_then(|a| a.iter().find(|x| x["id"] == id)).and_then(|x| x["name"].as_str()).unwrap_or(id).to_string();
    let n = |k: &str| v[k].as_u64().unwrap_or(0);
    let waiting = n("pending_drive_requests") + n("pending_human_steps") + n("pending_approvals");
    let state = v["state"].as_str().unwrap_or("disabled");
    let (text, class) = if waiting > 0 {
        ("agent needs you".to_string(), "waiting")
    } else if let Some(agent) = v["lease"]["agent"].as_str() {
        (format!("{} driving", name(agent)), "driving")
    } else if state == "enabled" {
        ("agents on".to_string(), "on")
    } else {
        ("agents off".to_string(), "off")
    };
    let mut tip = status_line(v);
    tip += "\nClick: control app (SUPER+A). Right-click: turn agent access off (SUPER+ALT+Escape).";
    json!({"text": text, "class": class, "tooltip": tip})
}

fn status_line(v: &Value) -> String {
    let mut s = format!("Agent access: {}", v["state"].as_str().unwrap_or("?").to_uppercase());
    if let Some(r) = v["blocked_reason"].as_str() {
        s += &format!(" ({r})");
    }
    s += &format!("\nAdapter: {}  Agents: {}  Pending approvals: {}", v["adapter"].as_str().unwrap_or(""), v["agents"], v["pending_approvals"]);
    if v["pending_drive_requests"].as_u64().unwrap_or(0) > 0 {
        s += &format!("\nAgents asking to drive: {} (w3bs desktop drive list)", v["pending_drive_requests"]);
    }
    if v["pending_human_steps"].as_u64().unwrap_or(0) > 0 {
        s += &format!("\nSteps waiting for you: {} (w3bs desktop human list)", v["pending_human_steps"]);
    }
    if v["drive_always_allow"].as_bool().unwrap_or(false) {
        s += "\nDrive prompt: off, always allow is on (w3bs desktop drive always-allow off)";
    }
    match v["lease"].as_object() {
        Some(l) => s += &format!("\nInput lease: agent {} task {}", l["agent"].as_str().unwrap_or(""), l["task"].as_str().unwrap_or("")),
        None => s += "\nInput lease: free",
    }
    for t in v["running_tasks"].as_array().into_iter().flatten() {
        s += &format!("\n  task {} [{}] {}", t["id"].as_str().unwrap_or(""), t["agent"].as_str().unwrap_or(""), t["description"].as_str().unwrap_or(""));
    }
    s
}

/// Poll the control endpoint until the broker answers or `secs` pass.
fn wait_for_broker(secs: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < deadline && transport::connect(&paths::control_socket()).is_err() {
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// Entry point of the console executable `w3bs-desktop`.
pub fn run() {
    run_with(Cli::parse())
}

/// Entry point of the GUI-subsystem executable `w3bs-desktopw` (Windows background launcher for
/// `daemon` and `tray`). It has no console, so when nobody handed it standard handles its
/// output goes to a log file under the state directory instead.
pub fn run_background() {
    // Redirect before parsing, so even a usage error lands in the log.
    let name = std::env::args().skip(1).find(|a| a == "daemon" || a == "tray").unwrap_or_else(|| "w3bs-desktopw".into());
    background::redirect_output(&paths::state_dir().join("logs"), &name);
    run_with(Cli::parse())
}

fn run_with(cli: Cli) {
    let j = cli.json;
    let envelope = match &cli.cmd {
        Cmd::Ui(_) => Some("ui"),
        Cmd::Apps(_) => Some("apps"),
        Cmd::Clipboard(_) => Some("clipboard"),
        Cmd::Call { .. } => Some("call"),
        Cmd::Windows(w) if window_call(w).is_some() => Some("windows"),
        _ => None,
    }
    .filter(|_| j);
    let mut code = 0;
    let r: Result<Value> = (|| match cli.cmd {
        Cmd::Daemon { adapter, no_native_control, enabled_by_default, retention_days, mcp_http, browser_cdp } => {
            let mcp_addr = mcp_http.filter(|s| !s.is_empty()).map(|s| http_mcp::parse_addr(&s)).transpose().map_err(AdlError::invalid)?;
            let adapter = platform::make_adapter(adapter)?;
            let store = AgentStore::open(paths::config_dir().join("agents.json"))?;
            let audit = Audit::open(paths::state_dir().join("audit"), retention_days);
            let mut cfg = Config { require_native_control: !no_native_control && !enabled_by_default, enabled_by_default, browser_cdp, ..Config::default() };
            cfg.training.spill_dir = paths::memory_backed_spill_dir();
            let memory = adl_broker::screen_memory::ScreenMemory::open(paths::state_dir().join("screen-memory.json"))?;
            let broker = Arc::new(Broker::new(adapter, store, audit, cfg).with_screen_memory(memory));
            let restored = broker.training_restore_pending();
            if restored > 0 {
                eprintln!("w3bs-desktop: {restored} recording(s) from before the restart are waiting for W3BS Training");
            }
            control_web::init(broker.clone());
            if enabled_by_default {
                match broker.enable_unattended() {
                    Ok(_) => eprintln!("w3bs-desktop: agent access ENABLED by default (non-desktop instance)"),
                    Err(e) => eprintln!("w3bs-desktop: --enabled-by-default could not enable ({}); retry with `w3bs desktop enable`", e.message),
                }
            }
            // A busy port must not take the broker down with it: stdio MCP and the controls still work.
            if let Some(addr) = mcp_addr
                && let Err(e) = http_mcp::spawn(addr, true)
            {
                eprintln!("w3bs-desktop: MCP HTTP endpoint {addr} not started ({e}); stdio MCP still works");
            }
            server::serve(broker).map_err(|e| AdlError::new(ErrorCode::Blocked, e.to_string()))?;
            Ok(Value::Null)
        }
        Cmd::Tray { wait_for_broker: secs } => {
            wait_for_broker(secs);
            platform::run_tray().map_err(|e| AdlError::new(ErrorCode::Blocked, e.to_string()))?;
            Ok(Value::Null)
        }
        Cmd::Control { open: true, no_browser } => {
            let v = control_client()?.call("control.login", json!({"via": "cli"}))?;
            let url = v["url"].as_str().unwrap_or_default().to_string();
            if no_browser {
                return Ok(if j { v } else { json!(format!("{url}\n(one-time sign-in link, valid {} s)", v["expires_in_s"])) });
            }
            match control_web::open_url(&url) {
                Ok(()) => Ok(if j { json!({"opened": v["app"]}) } else { json!(format!("Opened the control app ({}). Closing it does not turn agent access off.", v["app"].as_str().unwrap_or_default())) }),
                Err(e) => Ok(json!(format!("{e}. Open this one-time link in your browser within {} s:\n{url}", v["expires_in_s"]))),
            }
        }
        Cmd::Control { .. } => {
            control::run().map_err(|e| AdlError::new(ErrorCode::Blocked, e.to_string()))?;
            Ok(Value::Null)
        }
        Cmd::Status { waybar } => {
            let mut c = control_client()?;
            let v = c.call("status", json!({}))?;
            if waybar {
                let agents = c.call("agents.list", json!({})).unwrap_or(Value::Null);
                return Ok(json!(waybar_status(&v, &agents).to_string()));
            }
            Ok(if j { v } else { json!(status_line(&v)) })
        }
        Cmd::Enable => {
            let mut c = control_client()?;
            let ch = c.call("enable.request", json!({}))?;
            if ch.get("state").is_some() {
                return Ok(if j { ch } else { json!(status_line(&ch)) });
            }
            if !std::io::stdin().is_terminal() {
                return Ok(json!({"requested": ch, "next": "confirm in the native control"}));
            }
            eprint!("Enter the code shown in your tray, panel or `w3bs desktop control` (blank to cancel): ");
            let mut code = String::new();
            std::io::stdin().read_line(&mut code).ok();
            if code.trim().is_empty() {
                return Ok(json!("not enabled"));
            }
            let s = c.call("enable.confirm", json!({"code": code.trim()}))?;
            Ok(if j { s } else { json!(status_line(&s)) })
        }
        Cmd::Disable => {
            let v = control_client()?.call("disable", json!({"reason": "disabled from the CLI"}))?;
            Ok(if j { v } else { json!(format!("Agent access: DISABLED ({} tasks cancelled, {} inputs released). {}", v["tasks_cancelled"], v["synthetic_inputs_released"].as_array().map_or(0, Vec::len), v["note"].as_str().unwrap_or(""))) })
        }
        Cmd::Stop { all: _ } => control_client()?.call("stop", json!({"reason": "stopped from the CLI"})),
        Cmd::Doctor { prompt } => control_client()?.call("doctor", json!({"prompt": prompt})),
        Cmd::Capabilities => control_client()?.call("capabilities", json!({})),
        Cmd::Agents(a) => {
            let mut c = control_client()?;
            match a {
                AgentsCmd::Add { name, preset, apps, approve_for, grants, hours, print_token } => {
                    if preset == Preset::Restricted && apps.is_empty() {
                        return Err(AdlError::invalid("restricted agents need at least one --app"));
                    }
                    if preset == Preset::Broad {
                        eprintln!("warning: broad desktop control lets {name} see and operate every application. Per-app or draft-only limits cannot be enforced in this mode.");
                    }
                    let v = c.call("agents.add", json!({"name": name, "policy": with_grants(preset_policy(preset, apps, approve_for, hours), &grants)?}))?;
                    let token = v["token"].as_str().unwrap_or_default();
                    if print_token {
                        return Ok(v);
                    }
                    let path = save_token(&name, token).map_err(|e| AdlError::internal(e.to_string()))?;
                    Ok(json!({"agent": v["agent"], "token_file": path, "next": format!("w3bs desktop setup <claude-code|opencode|codex> --agent {name}")}))
                }
                AgentsCmd::List => c.call("agents.list", json!({})),
                AgentsCmd::Update { agent, policy, apps, grants } => {
                    let pol: Policy = match policy.as_str() {
                        "observe" => preset_policy(Preset::Observe, apps, vec![], None),
                        "restricted" => preset_policy(Preset::Restricted, apps, vec![], None),
                        "broad" => preset_policy(Preset::Broad, apps, vec![], None),
                        "none" => preset_policy(Preset::None, apps, vec![], None),
                        file => serde_json::from_slice(&std::fs::read(file).map_err(|e| AdlError::invalid(format!("{file}: {e}")))?).map_err(|e| AdlError::invalid(format!("{file}: {e}")))?,
                    };
                    c.call("agents.update", json!({"agent": agent, "policy": with_grants(pol, &grants)?}))
                }
                AgentsCmd::Revoke { agent } => c.call("agents.revoke", json!({"agent": agent})),
                AgentsCmd::Remove { agent } => {
                    let v = c.call("agents.remove", json!({"agent": agent}))?;
                    let _ = std::fs::remove_file(paths::token_file(&agent));
                    Ok(v)
                }
            }
        }
        Cmd::Approvals(a) => {
            let mut c = control_client()?;
            match a {
                ApprovalsCmd::List => c.call("approvals.list", json!({})),
                ApprovalsCmd::Approve { id } => c.call("approvals.decide", json!({"approval": id, "approve": true})),
                ApprovalsCmd::Deny { id } => c.call("approvals.decide", json!({"approval": id, "approve": false})),
            }
        }
        Cmd::Drive(d) => {
            let mut c = control_client()?;
            let decide = |id: &str, decision: &str| json!({"drive": id, "decision": decision});
            match d {
                DriveCmd::List => c.call("drive.list", json!({})),
                DriveCmd::Allow { id } => c.call("drive.decide", decide(&id, "allow")),
                DriveCmd::Deny { id } => c.call("drive.decide", decide(&id, "deny")),
                DriveCmd::Postpone { id, minutes } => {
                    let mut p = decide(&id, "postpone");
                    p["postpone_ms"] = json!(minutes.clamp(1, 240) * 60_000);
                    c.call("drive.decide", p)
                }
                DriveCmd::Always { id } => c.call("drive.decide", decide(&id, "always_allow")),
                DriveCmd::AlwaysAllow { state } => c.call("drive.always_allow", json!({"on": state == "on"})),
            }
        }
        Cmd::Memory(MemoryCmd::Locate { display, min_score, label, auth }) => agent_client(&auth)?.call("memory.locate", json!({"label": label, "display": display, "min_score": min_score})),
        Cmd::Memory(MemoryCmd::Remember { capture, x, y, radius, label, auth }) => agent_client(&auth)?.call("memory.remember", json!({"label": label, "capture": capture, "x": x, "y": y, "radius": radius})),
        Cmd::Browser(BrowserCmd::Status) => control_client()?.call("browser.probe", json!({})),
        Cmd::Browser(BrowserCmd::Launch { profile, port, headless }) => browser_launch(&profile, port, headless),
        Cmd::Browser(BrowserCmd::Call { tool, args, out, auth }) => {
            if !tool.starts_with("browser_") {
                return Err(AdlError::invalid("only browser_* tools run here; the other tools have their own commands"));
            }
            let a: Value = serde_json::from_str(&args).map_err(|e| AdlError::invalid(format!("args must be a JSON object: {e}")))?;
            let mut s = mcp::Session::open(&token_for(&auth)?, json!({"client": "cli"}))?;
            let mut v = s.one_shot(&tool, &a)?;
            if let (Some(path), Some(png)) = (out, v.get("png_base64").and_then(Value::as_str)) {
                use base64::Engine as _;
                let bytes = base64::engine::general_purpose::STANDARD.decode(png).map_err(|e| AdlError::internal(e.to_string()))?;
                std::fs::write(&path, bytes).map_err(|e| AdlError::internal(format!("{}: {e}", path.display())))?;
                v["png_base64"] = json!(path.display().to_string());
            }
            // The outline reads better as text than as a JSON string.
            if !j && let Some(text) = v.get("snapshot").and_then(Value::as_str) {
                return Ok(json!(format!("page {} {}\n{}", v["page"].as_str().unwrap_or(""), v["url"].as_str().unwrap_or(""), text.trim_end())));
            }
            Ok(v)
        }
        Cmd::Memory(MemoryCmd::List { of }) => control_client()?.call("memory.all", json!({"agent": of})),
        Cmd::Memory(MemoryCmd::Forget { agent, label }) => control_client()?.call("memory.forget", json!({"agent": agent, "label": label})),
        Cmd::Human(HumanCmd::Ask { kind, message, auth }) => {
            let mut c = agent_client(&auth)?;
            let h = c.call("human_step.request", json!({"kind": kind, "message": message}))?;
            eprintln!("w3bs desktop: waiting for the person at the desktop ({}); they press Done or Cancel", h["id"].as_str().unwrap_or(""));
            wait_human_step(&mut c, h["id"].as_str().unwrap_or_default())
        }
        Cmd::Human(h) => {
            let mut c = control_client()?;
            match h {
                HumanCmd::Done { id } => c.call("human_steps.resolve", json!({"human_step": id, "done": true})),
                HumanCmd::Cancel { id } => c.call("human_steps.resolve", json!({"human_step": id, "done": false})),
                _ => c.call("human_steps.list", json!({})),
            }
        }
        Cmd::Tasks(t) => {
            let mut c = control_client()?;
            match t {
                TasksCmd::List => c.call("tasks.list", json!({})),
                TasksCmd::Inspect { id } => c.call("tasks.inspect", json!({"task": id})),
                TasksCmd::Cancel { id } => c.call("tasks.cancel", json!({"task": id})),
            }
        }
        Cmd::Audit(a) => {
            let mut c = control_client()?;
            match a {
                AuditCmd::Export => c.call("audit.export", json!({})),
                AuditCmd::Delete => c.call("audit.delete", json!({})),
            }
        }
        Cmd::Training(t) => {
            let mut c = control_client()?;
            let read = |p: &PathBuf| std::fs::read_to_string(p).map_err(|e| AdlError::invalid(format!("{}: {e}", p.display())));
            let v = match t {
                TrainingCmd::Status => c.call("training.status", json!({}))?,
                TrainingCmd::Apps => return c.call("training.apps", json!({})),
                TrainingCmd::Observe { apps, allow_agents } => c.call("training.start", json!({"mode": "observe", "applications": apps, "allow_agents": allow_agents}))?,
                TrainingCmd::Teach { goal_file, apps, allow_agents } => c.call("training.start", json!({"mode": "teach", "goal": read(&goal_file)?, "applications": apps, "allow_agents": allow_agents}))?,
                TrainingCmd::Pause => c.call("training.pause", json!({}))?,
                TrainingCmd::Resume => c.call("training.resume", json!({}))?,
                TrainingCmd::Mark => c.call("training.mark", json!({}))?,
                TrainingCmd::Explain { from_file } => c.call("training.explain", json!({"text": read(&from_file)?}))?,
                TrainingCmd::Finish { outcome } => {
                    let o = outcome.map(|o| match o {
                        TrainingOutcome::Success => "success",
                        TrainingOutcome::Partial => "partial",
                        TrainingOutcome::Failure => "failure",
                        TrainingOutcome::Interrupted => "interrupted",
                        TrainingOutcome::Unknown => "unknown",
                    });
                    return c.call("training.finish", json!({"outcome": o}));
                }
                TrainingCmd::Discard => c.call("training.discard", json!({}))?,
                TrainingCmd::Handoff => return c.call("training.handoff", json!({})),
                TrainingCmd::Forget { last } => {
                    let since = adl_broker::util::now_ms().saturating_sub(parse_last(&last)?);
                    let r = c.call("training.forget", json!({"since_ms": since}))?;
                    // What was already handed over lives in W3BS Training, which asks the person
                    // in this terminal to confirm.
                    if std::io::stdin().is_terminal() {
                        let bin = ["w3bs-training", "w3bs"].into_iter().find(|b| std::process::Command::new(b).arg("--help").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok());
                        match bin {
                            Some("w3bs-training") => drop(std::process::Command::new("w3bs-training").args(["forget", "--last", &last]).status()),
                            Some(_) => drop(std::process::Command::new("w3bs").args(["training", "forget", "--last", &last]).status()),
                            None => eprintln!("W3BS Training is not installed here; nothing else to delete."),
                        }
                    }
                    return Ok(r);
                }
                TrainingCmd::Open { no_browser } => {
                    let v = c.call("control.login", json!({"via": "cli"}))?;
                    let url = format!("{}#training", v["url"].as_str().unwrap_or_default());
                    if no_browser {
                        return Ok(json!(url));
                    }
                    return match control_web::open_url(&url) {
                        Ok(()) => Ok(json!("Opened Training in the control app.")),
                        Err(e) => Ok(json!(format!("{e}. Open this one-time link within {} s:\n{url}", v["expires_in_s"]))),
                    };
                }
            };
            Ok(if j { v } else { json!(training_line(&v)) })
        }
        Cmd::Layout { auth } => agent_client(&auth)?.call("layout", json!({})),
        Cmd::Windows(WindowsCmd::List { auth }) => agent_client(&auth)?.call("windows", json!({})),
        Cmd::Windows(w) => {
            let (tool, args, auth) = window_call(&w).expect("only list has no tool");
            run_tool(tool, &args, &auth)
        }
        Cmd::Ui(u) => {
            let (tool, args, auth) = ui_call(&u)?;
            let (v, c) = ui_output(&u, run_tool(tool, &args, &auth)?, j);
            code = c;
            Ok(v)
        }
        Cmd::Apps(AppsCmd::List { auth }) => run_tool("app_list", &json!({}), &auth),
        Cmd::Apps(AppsCmd::Launch { app, auth }) => run_tool("app_launch", &json!({"app": app}), &auth),
        Cmd::Clipboard(ClipboardCmd::Get { auth }) => {
            let v = run_tool("clipboard_read", &json!({}), &auth)?;
            Ok(if j { v } else { v["text"].clone() })
        }
        Cmd::Clipboard(ClipboardCmd::Set { text, auth }) => run_tool("clipboard_write", &json!({"text": text.read()?}), &auth),
        Cmd::Call { tool, args, auth } => {
            let args = if args == "-" { TextIn { from_file: None, stdin: true }.read()? } else { args };
            let a: Value = serde_json::from_str(&args).map_err(|e| AdlError::invalid(format!("args must be a JSON object: {e}")))?;
            run_tool(&tool, &a, &auth)
        }
        Cmd::Guide => Ok(json!(mcp::GUIDE.trim_end())),
        Cmd::Inspect { window, auth } => agent_client(&auth)?.call("inspect", json!({"window": window})),
        Cmd::Screen(ScreenCmd::Capture { display, output, annotate, auth }) => {
            let mut c = agent_client(&auth)?;
            let scope = match annotate {
                None => Value::Null,
                Some(w) => {
                    let ws = c.call("windows", json!({}))?;
                    let is_id = ws["data"].as_array().is_some_and(|a| a.iter().any(|x| x["id"] == json!(w)));
                    if is_id { json!({"window": w}) } else { json!({"app": w}) }
                }
            };
            let mut v = c.call("screenshot", json!({"display": display, "annotate": scope}))?;
            let png = base64::engine::general_purpose::STANDARD.decode(v["png_base64"].as_str().unwrap_or_default()).map_err(|e| AdlError::internal(e.to_string()))?;
            std::fs::write(&output, png).map_err(|e| AdlError::internal(format!("{}: {e}", output.display())))?;
            v.as_object_mut().unwrap().remove("png_base64");
            v["output"] = json!(output);
            Ok(v)
        }
        Cmd::Screen(ScreenCmd::Watch { display, output, timeout_ms, settle_ms, min_pixels, reset, auth }) => {
            let mut v = agent_client(&auth)?.call("watch", json!({"display": display, "timeout_ms": timeout_ms, "settle_ms": settle_ms, "min_pixels": min_pixels, "reset": reset}))?;
            if let Some(Value::String(b64)) = v.as_object_mut().and_then(|o| o.remove("png_base64"))
                && let Some(output) = output
            {
                let png = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| AdlError::internal(e.to_string()))?;
                std::fs::write(&output, png).map_err(|e| AdlError::internal(format!("{}: {e}", output.display())))?;
                v["output"] = json!(output);
            }
            Ok(v)
        }
        Cmd::Mouse(m) => match m {
            MouseCmd::Move { at, auth } => {
                let to = at.point().ok_or_else(|| AdlError::invalid("--x and --y are required"))?;
                run_input(&auth, "mouse move", None, vec![json!({"type": "move", "to": to})])
            }
            MouseCmd::Click { button, count, at, auth } => {
                let mut a = json!({"type": "click", "button": button, "count": count});
                if let Some(p) = at.point() {
                    a["at"] = p;
                }
                run_input(&auth, "mouse click", at.window.clone(), vec![a])
            }
            MouseCmd::Drag { from, to, steps, at, auth } => run_input(&auth, "mouse drag", at.window.clone(), vec![json!({"type": "drag", "from": at.at(from.0, from.1), "to": at.at(to.0, to.1), "steps": steps})]),
            MouseCmd::Scroll { axis, steps, at, auth } => {
                let mut a = json!({"type": "scroll", "axis": axis, "steps": steps});
                if let Some(p) = at.point() {
                    a["at"] = p;
                }
                run_input(&auth, "mouse scroll", at.window.clone(), vec![a])
            }
        },
        Cmd::Keyboard(k) => match k {
            KeyboardCmd::Type { window, from_file, stdin, auth } => {
                let text = match (from_file, stdin) {
                    (Some(f), _) => std::fs::read_to_string(&f).map_err(|e| AdlError::invalid(format!("{}: {e}", f.display())))?,
                    (None, true) => {
                        let mut s = String::new();
                        std::io::stdin().read_to_string(&mut s).map_err(|e| AdlError::invalid(e.to_string()))?;
                        s
                    }
                    (None, false) => return Err(AdlError::invalid("pass --from-file PATH or --stdin; text is never taken from arguments")),
                };
                run_input(&auth, "keyboard type", window, vec![json!({"type": "type", "text": text})])
            }
            KeyboardCmd::Press { window, key, auth } => run_input(&auth, "keyboard press", window, vec![json!({"type": "key_press", "key": key})]),
            KeyboardCmd::Shortcut { window, keys, auth } => run_input(&auth, "keyboard shortcut", window, vec![json!({"type": "shortcut", "keys": keys})]),
        },
        Cmd::Mcp(McpCmd::Serve { stdio, auth }) => {
            if !stdio {
                return Err(AdlError::invalid("only --stdio is supported; HTTP transport is not offered"));
            }
            mcp::serve_stdio(token_for(&auth)?)?;
            Ok(Value::Null)
        }
        Cmd::Setup { client: SetupClient::GnomeExtension, .. } => {
            #[cfg(target_os = "linux")]
            {
                let v = gnome_ext::install()?;
                Ok(if j { v } else { json!(v["message"].as_str().unwrap_or_default()) })
            }
            #[cfg(not(target_os = "linux"))]
            Err(AdlError::unsupported("the GNOME Shell extension is Linux-only"))
        }
        Cmd::Setup { client, agent, http } => {
            let name = agent.unwrap_or_else(|| "claude-code".into());
            if !paths::token_file(&name).exists() {
                return Err(AdlError::not_found(format!("no saved token for {name}; run `w3bs desktop agents add {name}` first")));
            }
            let bin = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "w3bs-desktop".into());
            if let Some(url) = http {
                let tok = paths::token_file(&name).display().to_string();
                return Ok(json!(match client {
                    SetupClient::ClaudeCode => format!("claude mcp add --transport http w3bs-desktop {url} --header \"Authorization: Bearer $(cat '{tok}')\""),
                    SetupClient::Opencode => serde_json::to_string_pretty(&json!({"mcp": {"w3bs-desktop": {"type": "remote", "url": url, "headers": {"Authorization": format!("Bearer {{file:{tok}}}")}, "enabled": true}}})).unwrap(),
                    SetupClient::Codex => format!("# ~/.codex/config.toml (needs a Codex version with streamable HTTP MCP)\n[mcp_servers.w3bs-desktop]\nurl = \"{url}\"\nbearer_token_env_var = \"W3BS_DESKTOP_TOKEN\"\n# then: export W3BS_DESKTOP_TOKEN=$(cat '{tok}')"),
                    SetupClient::GnomeExtension => unreachable!("handled above"),
                }));
            }
            Ok(json!(match client {
                SetupClient::ClaudeCode => format!("claude mcp add w3bs-desktop -- {bin} mcp serve --stdio --agent {name}"),
                SetupClient::Opencode => serde_json::to_string_pretty(&json!({"mcp": {"w3bs-desktop": {"type": "local", "command": [bin, "mcp", "serve", "--stdio", "--agent", name], "enabled": true}}})).unwrap(),
                SetupClient::Codex => format!("# ~/.codex/config.toml\n[mcp_servers.w3bs-desktop]\ncommand = \"{bin}\"\nargs = [\"mcp\", \"serve\", \"--stdio\", \"--agent\", \"{name}\"]"),
                SetupClient::GnomeExtension => unreachable!("handled above"),
            }))
        }
    })();
    match r {
        // The element, window and application commands answer in one shape, success or failure.
        Ok(v) if envelope.is_some() => println!("{}", json!({"ok": code == 0, "command": envelope, "data": v})),
        Err(e) if envelope.is_some() => {
            println!("{}", json!({"ok": false, "command": envelope, "error": e, "retry": e.retry()}));
            code = exit_code(&e);
        }
        Ok(Value::Null) => {}
        Ok(v) => print(&v, j),
        Err(e) => fail(e, j),
    }
    if code != 0 {
        std::process::exit(code);
    }
}
