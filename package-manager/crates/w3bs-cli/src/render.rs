//! Human-readable output. Data goes to stdout, diagnostics to stderr.

use serde_json::Value;
use w3bs_schema::result::{OperationResult, Overall};

fn s(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Volumes of 100 GiB or more get this mark, on the page and here.
const LARGE_MARK: &str = "large";
const LARGE_BYTES: f64 = 100.0 * 1024.0 * 1024.0 * 1024.0;

/// A machine's attached volumes as the server lists them (`volumes`; older servers only
/// have what the agent sent, in `info.volumes`).
fn machine_volumes(m: &Value) -> Vec<Value> {
    m["volumes"].as_array().or_else(|| m["info"]["volumes"].as_array()).cloned().unwrap_or_default()
}

/// The VOLUMES cell of `w3bs fleet ls`: "2 (4.1 TB)", or "-" for none.
fn volume_summary(m: &Value) -> String {
    let list = machine_volumes(m);
    if list.is_empty() {
        return "-".into();
    }
    let total: f64 = list.iter().filter_map(|v| v["total"].as_f64()).sum();
    format!("{} ({})", list.len(), crate::volumes::human(total))
}

/// One row per attached volume across the fleet, for the table under `w3bs fleet ls`.
fn volume_rows(machines: &[Value]) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for m in machines {
        for v in machine_volumes(m) {
            let (total, free) = (v["total"].as_f64(), v["available"].as_f64());
            rows.push(vec![
                s(&m["name"]),
                s(&v["mount"]),
                total.map(crate::volumes::human).unwrap_or_else(|| "?".into()),
                free.map(crate::volumes::human).unwrap_or_else(|| "?".into()),
                match (free, total) {
                    (Some(a), Some(t)) if t > 0.0 => format!("{:.0}%", 100.0 * (1.0 - a / t)),
                    _ => "-".into(),
                },
                s(&v["fs"]),
                s(&v["device"]),
                if total.is_some_and(|t| t >= LARGE_BYTES) { LARGE_MARK.into() } else { String::new() },
            ]);
        }
    }
    rows
}

fn table(headers: &[&str], rows: Vec<Vec<String>>) {
    let mut w: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let line = |cells: Vec<String>| {
        let mut out = String::new();
        for (i, c) in cells.iter().enumerate() {
            if i + 1 == cells.len() {
                out.push_str(c);
            } else {
                out.push_str(&format!("{c:<width$}  ", width = w[i]));
            }
        }
        println!("{}", out.trim_end());
    };
    line(headers.iter().map(|h| h.to_string()).collect());
    for r in rows {
        line(r);
    }
}

pub fn human(r: &OperationResult) {
    for w in &r.warnings {
        eprintln!("warning: {w}");
    }
    if let Some(e) = &r.error {
        if e.code == "NOT_SIGNED_IN" {
            eprintln!("{}", e.message);
            return;
        }
        eprintln!("error: {} ({})", e.message, e.code);
        if e.code == "PUBLISHER_KEY_CHANGED" {
            eprintln!("hint: check with the publisher that the key change is genuine before using --accept-new-key");
        } else if r.result == Overall::ApprovalRequired && r.operation != "open" && e.code != "NEEDS_ROOT" {
            eprintln!("hint: re-run interactively, or add --yes (and a pre-provisioned trust root for new repositories)");
        }
        return;
    }
    match r.operation.as_str() {
        "publish.key.add" => {
            let d = &r.data;
            let p = &d["proof"];
            println!("Registered {} for {} on {}{}", s(&d["fingerprint"]), s(&d["namespace"]), s(&d["origin"]), if d["agent"] == true { " (signed through ssh-agent)" } else { "" });
            if d["domain_verified"] == true {
                println!("Domain proof found: this key can sign releases for {} now.", s(&d["namespace"]));
            } else {
                println!("\nProve you control {} with either of these, then run: {}\n", s(&d["namespace"]), s(&d["next"]));
                println!("  1. Serve {} containing the line:\n       {}", s(&p["well_known"]), s(&p["line"]));
                println!("  2. Or add a DNS TXT record:\n       {}  TXT  \"{}\"", s(&p["dns"]), s(&p["line"]));
            }
            return;
        }
        "publish.key.ls" | "publish.key.verify" => {
            let keys = r.data["keys"].as_array().cloned().unwrap_or_default();
            if keys.is_empty() {
                println!("No publisher keys yet. Add one: w3bs publish key add <your-domain>");
                return;
            }
            let rows = keys
                .iter()
                .map(|k| {
                    let state = if !k["revoked_at"].is_null() { "revoked" } else if k["domain_verified"] == true { "verified" } else { "domain proof missing" };
                    vec![s(&k["namespace"]), s(&k["fingerprint"]), s(&k["type"]), state.into()]
                })
                .collect();
            table(&["NAMESPACE", "FINGERPRINT", "TYPE", "STATE"], rows);
            return;
        }
        "publish.key.revoke" => {
            println!("Revoked {}. Releases it signed stay listed, and clients refuse to install them.", s(&r.data["fingerprint"]));
            return;
        }
        "publish.release" => {
            let d = &r.data;
            if d["dry_run"] == true {
                println!("{}", serde_json::to_string_pretty(&d["statement"]).unwrap_or_default());
                print!("{}", s(&d["signature"]));
                println!("Signed {} {} with {} (dry run: not submitted)", s(&d["package"]), s(&d["version"]), s(&d["fingerprint"]));
            } else {
                println!("Published {} {} signed by {}", s(&d["package"]), s(&d["version"]), s(&d["fingerprint"]));
                if !d["url"].is_null() {
                    println!("{}", s(&d["url"]));
                }
            }
            return;
        }
        "login" | "whoami" => {
            let u = &r.data["user"];
            let who = match u["email"].as_str() {
                Some(email) if !email.is_empty() => format!("{} ({email})", s(&u["username"])),
                _ => s(&u["username"]),
            };
            if r.operation == "login" {
                println!("Signed in to {} as {who}", s(&r.data["origin"]));
            } else {
                println!("{who} on {}", s(&r.data["origin"]));
            }
            return;
        }
        "logout" => {
            if r.data["signedIn"] == true {
                println!("Signed out of {}", s(&r.data["origin"]));
                if r.data["revoked"] != true {
                    eprintln!("warning: could not reach {} to revoke the session; the local credentials are deleted", s(&r.data["origin"]));
                }
            } else {
                println!("Not signed in to {}", s(&r.data["origin"]));
            }
            return;
        }
        "open" => {
            println!("Opened a terminal window ({}) to confirm installing {}.", s(&r.data["terminal"]), s(&r.data["package"]));
            return;
        }
        "handler.install" | "handler.uninstall" | "handler.status" => {
            let d = &r.data;
            let place = if d["desktop_file"].is_null() { s(&d["app"]) } else { s(&d["desktop_file"]) };
            match r.operation.as_str() {
                "handler.install" => println!("Registered the w3bs:// handler: {place}"),
                "handler.uninstall" if d["removed"] == true => println!("Removed the w3bs:// handler: {place}"),
                "handler.uninstall" => println!("The w3bs:// handler was not installed ({place})."),
                _ => println!("Handler: {}", if d["installed"] == true { place } else { "not installed (run `w3bs handler install`)".into() }),
            }
            if r.operation != "handler.uninstall" {
                if !d["exec"].is_null() {
                    println!("Runs: {} open <link>", s(&d["exec"]).trim_end_matches(" open %u"));
                }
                println!("Default for w3bs:// links: {}", if d["default"].is_null() { "none".into() } else { s(&d["default"]) });
                if d["installed"] == true && d["registered"] != true {
                    println!("warning: another application, or none, is the default for w3bs:// links");
                }
            }
            return;
        }
        "fleet.join" => {
            let d = &r.data;
            println!("Joined {} to your fleet on {}. It reports every {}s; see {}/fleet", s(&d["name"]), s(&d["origin"]), s(&d["interval"]), s(&d["origin"]));
            match d["service"].as_str() {
                Some("system") => println!("Agent: system service w3bs-fleet.service"),
                Some("user") => println!("Agent: user service w3bs-fleet.service (systemctl --user status w3bs-fleet)"),
                _ => {}
            }
            println!("Remote actions: {}", if d["allow_actions"] == true { "allowed (refresh, update, restart-desktop)" } else { "not allowed" });
            if d["allow_exec"] == true {
                println!("Run commands: allowed on this machine once you grant it on {}/fleet (w3bs fleet allow-exec off to stop)", s(&d["origin"]));
            }
            if let Some(sc) = d["screen"].as_object() {
                let mode = if sc["mode"] == "control" { "view and control" } else { "view only" };
                println!("Screen: shared ({mode}) from {}; watch it at {}/fleet/{}/screen", s(&sc["vnc"]), s(&d["origin"]), s(&d["machine_id"]));
                if sc["reachable"] != true {
                    eprintln!("warning: nothing answers on {} yet; start a VNC server there, see https://w3bs.org/docs/fleet-screen.md", s(&sc["vnc"]));
                }
            }
            for n in d["notes"].as_array().into_iter().flatten() {
                eprintln!("note: {}", s(n));
            }
            return;
        }
        "fleet.screen" => {
            let d = &r.data;
            let sc = &d["screen"];
            if sc.is_null() {
                println!("Screen sharing is off for {}. Turn it on with: w3bs fleet screen on [--control]", s(&d["name"]));
                return;
            }
            let mode = if sc["mode"] == "control" { "view and control" } else { "view only" };
            println!("Screen sharing is on for {} ({mode}), from the VNC server on {}", s(&d["name"]), s(&sc["vnc"]));
            println!("Watch it at {}", s(&d["url"]));
            if sc["reachable"] != true {
                eprintln!("warning: nothing answers on {} yet; start a VNC server there, see https://w3bs.org/docs/fleet-screen.md", s(&sc["vnc"]));
            }
            return;
        }
        "dist-upgrade" => {
            let sys = &r.data["system"];
            let provider = sys["provider"].as_str().unwrap_or("system");
            match sys["status"].as_str() {
                Some("upgraded") => println!("System packages ({provider}) upgraded."),
                Some("planned") => {
                    println!("Would upgrade the system packages ({provider}):");
                    for c in sys["commands"].as_array().into_iter().flatten() {
                        println!("  {}", s(c));
                    }
                }
                Some("done") => {}
                _ => println!("System packages: skipped."),
            }
            if let Some(n) = sys["note"].as_str() {
                eprintln!("note: {n}");
            }
        }
        "fleet.desktop.start" => {
            let d = &r.data;
            println!("The Kubuntu desktop is running (container {}, {})", s(&d["container"]), s(&d["image"]));
            println!("AI agents: desktop layer MCP at {} (register one: w3bs fleet desktop agent <name>)", s(&d["mcp"]));
            if let Some(url) = d["url"].as_str() {
                let mode = if d["screen"]["mode"] == "control" { "view and control" } else { "view only" };
                println!("Watch it ({mode}): {url}");
            }
            for n in d["notes"].as_array().into_iter().flatten() {
                eprintln!("note: {}", s(n));
            }
            return;
        }
        "fleet.desktop.stop" => {
            let d = &r.data;
            println!("{}", if d["removed"] == true { "Stopped the desktop (its home directory is kept)" } else { "No desktop was running" });
            if d["screen_off"] == true {
                println!("Screen sharing is off");
            }
            return;
        }
        "fleet.desktop.status" => {
            let d = &r.data;
            println!("Desktop: {}{}", s(&d["state"]), d["started_at"].as_str().map(|t| format!(" since {t}")).unwrap_or_default());
            if d["image"].is_string() && d["image"] != d["current_image"] {
                println!("Image: {} (a newer one is built in: w3bs fleet desktop start --rebuild)", s(&d["image"]));
            }
            println!("VNC: {} ({})", s(&d["vnc"]), if d["vnc_ready"] == true { "ready" } else { "not ready" });
            println!("MCP: {}", s(&d["mcp"]));
            println!("Shared: {}", if d["screen"].is_null() { "no".to_owned() } else { format!("{} from {}", s(&d["screen"]["mode"]), s(&d["screen"]["vnc"])) });
            println!("Session logs: {}", s(&d["logs"]));
            return;
        }
        "fleet.desktop.logs" => {
            print!("{}", r.data["log"].as_str().unwrap_or_default());
            eprintln!("session logs: {}", s(&r.data["session_logs"]));
            return;
        }
        "fleet.desktop.agent" => {
            let d = &r.data;
            println!("Registered {} ({}) on the desktop. Add it to Claude Code:", s(&d["agent"]), s(&d["preset"]));
            println!("{}", s(&d["claude_code"]));
            return;
        }
        "fleet.view" => {
            let d = &r.data;
            println!("{}", s(&d["url"]));
            if d["screen"].is_null() {
                eprintln!("note: {} does not share its screen; on it, run: w3bs fleet screen on", s(&d["machine"]));
            } else if d["listening"] != true {
                eprintln!("note: {}'s agent is not connected for screen sharing right now", s(&d["machine"]));
            }
            return;
        }
        "fleet.status" => {
            let d = &r.data;
            println!("{} ({}) on {}", s(&d["name"]), s(&d["machine_id"]), s(&d["origin"]));
            println!("Remote actions: {}", if d["allow_actions"] == true { "allowed" } else { "not allowed" });
            println!("Run commands: {}", if d["allow_exec"] == true { "allowed on this machine (w3bs fleet allow-exec off)" } else { "not allowed (w3bs fleet allow-exec on)" });
            let sc = &d["info"]["screen"];
            println!(
                "Screen: {}",
                if sc.is_null() { "not shared (w3bs fleet screen on)".to_owned() } else { format!("{} from {}{}", if sc["mode"] == "control" { "view and control" } else { "view only" }, s(&sc["vnc"]), if sc["reachable"] == true { "" } else { " (nothing answers there)" }) }
            );
            println!("Agent service: {}", if d["service"].is_null() { "not installed".to_owned() } else { s(&d["service"]) });
            println!("Reports: {}", serde_json::to_string_pretty(&d["info"]).unwrap_or_default());
            return;
        }
        "os.status" => {
            let d = &r.data;
            if d["w3bs_os"] == true {
                println!("W3BS OS {} ({})", s(&d["version"]), s(&d["edition"]));
            } else {
                println!("Not W3BS OS (no {})", crate::os::RELEASE_FILE);
            }
            println!("Alpine: {} on branch {} ({})", s(&d["alpine"]["release"]), s(&d["alpine_branch"]), s(&d["alpine"]["arch"]));
            println!("Newest branch: {}{}", s(&d["newest_branch"]), d["qualified_max"].as_str().map(|m| format!(" (W3BS has qualified up to {m})")).unwrap_or_default());
            let up = &d["upgrade"];
            if let Some(b) = up["available"].as_str() {
                println!("Upgrade available: {b}  (w3bs os upgrade)");
            } else if let Some(h) = up["held"].as_str() {
                println!("Upgrade: {h} is released, held: {}", s(&up["reason"]));
            } else {
                println!("Upgrade: none (on the newest branch)");
            }
            println!("Pending updates: {}{}", s(&d["pending_updates"]), if d["pending_updates"].as_u64().unwrap_or(0) > 0 { "  (w3bs os update)" } else { "" });
            let k = &d["kernel"];
            if k["applies"] == false {
                println!("Kernel: {} (container: the host's kernel)", s(&k["running"]));
            } else {
                println!("Kernel: running {}, installed {}{}", s(&k["running"]), k["installed"].as_array().map(|a| a.iter().map(s).collect::<Vec<_>>().join(", ")).unwrap_or_default(), if d["reboot_needed"] == true { " (reboot needed)" } else { "" });
            }
            if let Some(st) = d["journal"]["state"].as_str() {
                println!("Last upgrade: {} -> {} ({st})", s(&d["journal"]["from"]), s(&d["journal"]["to"]));
            }
            println!("w3bs {}", s(&d["w3bs_version"]));
            return;
        }
        "os.setup" => {
            let d = &r.data;
            if d["dry_run"] == true {
                println!("Would run: {}", s(&d["command_line"]));
            }
        }
        "os.update" | "os.upgrade" => {
            let d = &r.data;
            if let Some(m) = d["message"].as_str() {
                println!("{m}");
                return;
            }
            if d["dry_run"] == true {
                println!("Plan (dry run, nothing changed):");
                for l in d["plan"].as_array().cloned().unwrap_or_default() {
                    println!("  {}", s(&l));
                }
                return;
            }
            for st in d["steps"].as_array().cloned().unwrap_or_default() {
                let detail = match &st["detail"] {
                    Value::Array(a) if a.len() > 3 => format!("{} items", a.len()),
                    Value::Null => String::new(),
                    Value::String(x) if x.is_empty() => String::new(),
                    v => s(v),
                };
                println!("{:<18} {:<8} {detail}", s(&st["step"]), s(&st["status"]));
            }
            if d["action"] == "rollback" {
                println!("Restored {}.", s(&d["restored"]));
                println!("{}", s(&d["next"]));
            } else if r.operation == "os.upgrade" {
                println!("Upgraded {} -> {} (Alpine {}).", s(&d["from"]), s(&d["to"]), s(&d["alpine"]));
            } else {
                println!("Updated (Alpine {}).", s(&d["alpine"]));
            }
            return;
        }
        "ask" => {
            // The answer already streamed to stdout while it arrived.
            crate::ask::print_footer(&r.data);
            return;
        }
        "ask.list" => {
            crate::ask::print_list(&r.data);
            return;
        }
        "ask.chat" => return,
        "ab.ls" => {
            let list = r.data["experiments"].as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("No experiments yet. Make one: w3bs ab new <id> --variant control --variant b");
                return;
            }
            let rows = list
                .iter()
                .map(|x| {
                    let variants = x["variants"].as_array().map(|v| v.iter().map(|v| s(&v["id"])).collect::<Vec<_>>().join(", ")).unwrap_or_default();
                    vec![s(&x["slug"]), s(&x["state"]), s(&x["unit"]), variants, s(&x["name"])]
                })
                .collect();
            table(&["ID", "STATE", "UNIT", "VARIANTS", "NAME"], rows);
            return;
        }
        "ab.new" | "ab.state" => {
            let x = &r.data["experiment"];
            println!("{} is {}. {}/ab-testing/{}", s(&x["slug"]), s(&x["state"]), s(&r.data["origin"]), s(&x["slug"]));
            if x["state"] == "draft" {
                println!("Start it with: w3bs ab start {}", s(&x["slug"]));
            }
            return;
        }
        "ab.show" => {
            let res = &r.data["results"];
            let x = &res["experiment"];
            println!("{} ({}) · {} · unit {} · goal {}", s(&x["name"]), s(&x["slug"]), s(&x["state"]), s(&res["unit"]), s(&x["goal"]));
            let pct = |v: &Value| v.as_f64().map(|f| format!("{:.1}%", f * 100.0)).unwrap_or_else(|| "no data".into());
            let rows = res["variants"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|v| {
                    let ci = v["interval95"].as_array().map(|i| format!("{}-{}", pct(&i[0]), pct(&i[1]))).unwrap_or_default();
                    let vs = if v["vsControl"].is_null() {
                        String::new()
                    } else {
                        let d = v["vsControl"]["difference"].as_f64().unwrap_or(0.0) * 100.0;
                        let p = v["vsControl"]["pValue"].as_f64().map(|p| if p < 0.001 { " p<0.001".into() } else { format!(" p={p:.3}") }).unwrap_or_default();
                        format!("{d:+.1} pts{p}")
                    };
                    vec![s(&v["id"]), s(&v["weight"]), s(&v["assigned"]), s(&v["exposed"]), s(&v["converted"]), pct(&v["conversionRate"]), ci, vs]
                })
                .collect();
            table(&["VARIANT", "WEIGHT", "ASSIGNED", "EXPOSED", "CONVERTED", "RATE", "95%", "VS CONTROL"], rows);
            let f = &res["floors"];
            println!(
                "Floors {}: {} per variant, {}s running (so far {}s).",
                if f["met"] == true { "met" } else { "not met" },
                s(&f["minimumEligiblePerVariant"]),
                s(&f["minimumObservationSeconds"]),
                s(&f["observedSeconds"])
            );
            println!("{}", s(&res["note"]));
            return;
        }
        "ab.assign" => {
            let a = &r.data["assignment"];
            if a["variant"].is_null() {
                println!("{}", s(&a["reason"]));
            } else {
                println!("{} -> {} {}{}", s(&a["participant"]), s(&a["variant"]), a["parameters"], if a["new"] == true { " (new)" } else { "" });
            }
            return;
        }
        "ab.export" => {
            println!("{}", serde_json::to_string_pretty(&r.data["document"]).unwrap_or_default());
            return;
        }
        "ab.rm" => {
            println!("Deleted {}.", s(&r.data["slug"]));
            return;
        }
        "fleet.session" => {
            let d = &r.data;
            let files = d["files_changed"].as_i64().map(|n| format!(", {n} file{} changed", if n == 1 { "" } else { "s" })).unwrap_or_default();
            eprintln!("w3bs: {} exited {}{}{}", s(&d["command"]), d["exit_code"], files, d["url"].as_str().map(|u| format!(" ({u})")).unwrap_or_default());
            return;
        }
        "fleet.claude" => {
            let d = &r.data;
            if d["hooks"] == true {
                println!("Claude Code hooks: on ({})", s(&d["settings"]));
                if d["away"] == true {
                    println!("Permission requests go to your phone first; after {}s with no answer Claude asks in the terminal.", d["wait"]);
                    println!("At the keyboard? w3bs fleet claude here   (notifications only)");
                } else {
                    println!("Questions stay in the terminal; your phone is notified when Claude waits or finishes.");
                    println!("Leaving? w3bs fleet claude away");
                }
                println!("Answer on {}/fleet/agents (turn notifications on there once).", s(&d["origin"]));
            } else {
                println!("Claude Code hooks: off. Turn on with: w3bs fleet claude on");
            }
            return;
        }
        "fleet.sessions" => {
            let list = r.data["sessions"].as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("No agent sessions. Start one: w3bs fleet run claude");
                return;
            }
            for x in &list {
                println!("{}  {:<12} {}  ({})", s(&x["id"]), s(&x["status"]), s(&x["title"]), s(&x["device"]));
                if let Some(p) = x["prompts"].as_array().and_then(|a| a.iter().find(|p| p["status"] == "open")) {
                    let choices: Vec<String> = p["choices"].as_array().map(|c| c.iter().map(|c| format!("{}={}", s(&c["key"]), s(&c["label"]))).collect()).unwrap_or_default();
                    println!("    asks: {}{}", s(&p["question"]), if choices.is_empty() { String::new() } else { format!("  [{}]", choices.join(", ")) });
                }
            }
            return;
        }
        "fleet.answer" => {
            println!("Answered \"{}\": {}", s(&r.data["question"]), s(&r.data["answer"]));
            return;
        }
        "fleet.ls" => {
            let list = r.data["machines"].as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("No machines yet. Add one on {}/fleet, then run `w3bs fleet join <token>` on it, or `w3bs login` and `w3bs fleet join` there.", s(&r.data["origin"]));
                return;
            }
            let pct = |part: &Value, total: &Value| match (part.as_f64(), total.as_f64()) {
                (Some(a), Some(t)) if t > 0.0 => format!("{:.0}%", 100.0 * (1.0 - a / t)),
                _ => "-".into(),
            };
            let rows = list
                .iter()
                .map(|m| {
                    let i = &m["info"];
                    vec![
                        s(&m["name"]),
                        m["device"]["profile"].as_str().unwrap_or("-").to_owned(),
                        if m["online"] == true { "yes".into() } else { "no".into() },
                        m["last_seen_at"].as_str().map(crate::fleet::ago).unwrap_or_else(|| "never".into()),
                        s(&i["os"]),
                        i["load"].get(0).and_then(|v| v.as_f64()).map(|v| format!("{v:.2}")).unwrap_or_else(|| "-".into()),
                        pct(&i["mem"]["available"], &i["mem"]["total"]),
                        pct(&i["disk"]["available"], &i["disk"]["total"]),
                        volume_summary(m),
                        s(&m["id"]),
                    ]
                })
                .collect();
            table(&["NAME", "CLASS", "ONLINE", "LAST SEEN", "OS", "LOAD", "MEM%", "DISK%", "VOLUMES", "ID"], rows);
            let volumes = volume_rows(&list);
            if !volumes.is_empty() {
                println!("\nAttached volumes ({LARGE_MARK} = 100 GB or more):");
                table(&["MACHINE", "MOUNT", "SIZE", "FREE", "USED%", "FS", "DEVICE", ""], volumes);
            }
            return;
        }
        "fleet.inventory.import" => {
            let sum = &r.data["summary"];
            let unstated = sum["unstated"].as_array().map(|a| a.len()).unwrap_or(0);
            println!(
                "Imported {} devices from {} into {}/fleet. Monthly: {}{}",
                s(&r.data["devices"]),
                s(&r.data["file"]),
                s(&r.data["origin"]),
                s(&sum["monthly_text"]),
                if unstated > 0 { format!(" ({unstated} unstated)") } else { String::new() }
            );
            for w in r.data["warnings"].as_array().cloned().unwrap_or_default() {
                eprintln!("warning: {}", s(&w));
            }
            return;
        }
        "fleet.inventory.show" => {
            println!("{}", serde_json::to_string_pretty(&r.data["document"]).unwrap_or_default());
            return;
        }
        "fleet.inventory.rm" => {
            println!("Removed the inventory from {}/fleet (joined machines stay).", s(&r.data["origin"]));
            return;
        }
        "fleet.cost" => {
            let sum = &r.data["summary"];
            let class = |d: &Value| d["profile"].as_str().unwrap_or("-").to_owned();
            let mut rows: Vec<Vec<String>> = r.data["machines"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|m| {
                    let d = &m["device"];
                    vec![
                        if d.is_null() { "-".into() } else { class(d) },
                        s(&m["name"]),
                        s(&d["provider"]),
                        if m["online"] == true { "online".into() } else { "offline".into() },
                        if d.is_null() { "not in inventory".into() } else { crate::fleet::monthly_text(&d["monthly"]) },
                        if d.is_null() { "-".into() } else { crate::fleet::monthly_text(&d["sale"]) },
                    ]
                })
                .collect();
            rows.extend(r.data["devices"].as_array().cloned().unwrap_or_default().iter().map(|d| {
                vec![class(d), s(&d["name"]), s(&d["provider"]), "none".into(), crate::fleet::monthly_text(&d["monthly"]), crate::fleet::monthly_text(&d["sale"])]
            }));
            if rows.is_empty() {
                println!("No devices yet. Run `w3bs fleet inventory import opendevice.json`, or join a machine from {}/fleet.", s(&r.data["origin"]));
                return;
            }
            table(&["CLASS", "DEVICE", "PROVIDER", "AGENT", "COST/MO", "SELL/MO"], rows);
            let unstated: Vec<String> = sum["unstated"].as_array().cloned().unwrap_or_default().iter().map(s).collect();
            if sum["devices"].as_u64().unwrap_or(0) == 0 {
                println!("\nNo inventory: import one to see costs (w3bs fleet inventory import opendevice.json).");
            } else {
                println!(
                    "\nMonthly: {}  ({} counted{})",
                    s(&sum["monthly_text"]),
                    s(&sum["counted"]),
                    if unstated.is_empty() { String::new() } else { format!(", unstated: {}", unstated.join(", ")) }
                );
                // Sales price: the server's markup (2x) over cost. Older servers do not send it.
                if let Some(sale) = sum["sale_text"].as_str() {
                    println!("Sell at {}x: {}", s(&sum["markup"]), sale);
                }
            }
            return;
        }
        "fleet.allow_exec" => {
            let d = &r.data;
            if d["allow_exec"] == true {
                let who = if d["root"] == true { "root".to_owned() } else { s(&d["user"]) };
                println!("Run commands: allowed on {} as {who}. Grant the machine's Run commands permission on {} to use it.", s(&d["name"]), s(&d["url"]));
                if d["root"] == true {
                    eprintln!("warning: this agent runs as root, so commands from w3bs.org/fleet run as root");
                }
            } else {
                println!("Run commands: not allowed on {}. To allow: w3bs fleet allow-exec on", s(&d["name"]));
            }
            return;
        }
        "fleet.clean" => {
            let st = &r.data["state"];
            let gb = |v: &Value| v.as_f64().map(|b| format!("{:.1} GB", b / 1e9)).unwrap_or_else(|| "?".into());
            if let Some(d) = st["disk"].as_object() {
                println!("{}: {} free of {} on {}", s(&r.data["machine"]), gb(&d["available"]), gb(&d["total"]), d["mount"].as_str().unwrap_or("/"));
            }
            if r.data["apply"] == true {
                if let Some(a) = st["applied"].as_object() {
                    println!("Freed {} ({} item(s)).", gb(&a["freedBytes"]), a.get("results").and_then(|x| x.as_array()).map(Vec::len).unwrap_or(0));
                    // Per filesystem (diskpush 0.19+): the root, the home and every attached volume.
                    for x in a.get("volumes").and_then(|x| x.as_array()).into_iter().flatten() {
                        println!(
                            "  {}{}: freed {} in {} item(s); free space {} -> {}",
                            s(&x["mount"]),
                            if x["attached"] == true { " (attached volume)" } else { "" },
                            gb(&x["freedBytes"]),
                            x["items"].as_u64().unwrap_or(0),
                            gb(&x["beforeAvailBytes"]),
                            gb(&x["afterAvailBytes"])
                        );
                    }
                }
            } else if let Some(items) = st["report"]["items"].as_array() {
                let attached: Vec<&str> = st["report"]["attachedVolumes"].as_array().into_iter().flatten().filter_map(|v| v["mount"].as_str()).collect();
                for v in st["report"]["attachedVolumes"].as_array().into_iter().flatten() {
                    let kept: Vec<String> = v["kept"].as_array().into_iter().flatten().filter_map(|k| k["path"].as_str().map(str::to_owned)).collect();
                    println!("Attached volume {}: {} free of {}{}", s(&v["mount"]), gb(&v["availBytes"]), gb(&v["sizeBytes"]), if kept.is_empty() { String::new() } else { format!("; never touched: {}", kept.join(", ")) });
                }
                let mut safe = 0.0;
                for i in items {
                    let mark = match (i["safety"].as_str(), i["eligible"] == true) {
                        (Some("safe"), true) => { safe += i["bytes"].as_f64().unwrap_or(0.0); "SAFE " }
                        (Some("safe-if-idle"), _) => "IDLE?",
                        (Some("human"), _) => "HUMAN",
                        _ => "kept ",
                    };
                    let on = i["volume"].as_str().filter(|m| attached.contains(m)).map(|m| format!("  [on {m}]")).unwrap_or_default();
                    println!("  {mark} {:>9}  {}  {}{on}", gb(&i["bytes"]), s(&i["title"]), i["path"].as_str().unwrap_or(""));
                }
                println!("Safe to free now: {}. Free it with: w3bs fleet clean {} --apply", gb(&Value::from(safe)), s(&r.data["machine"]));
                println!("HUMAN items (databases, backups, volumes, containers) are never removed; IDLE? items need a closer look.");
            }
            if r.data["followed"] != true && !r.data["run"].is_null() {
                println!("Queued; follow it with: w3bs fleet runs {} --follow", s(&r.data["run"]["id"]));
            }
            return;
        }
        "fleet.exec" | "fleet.runs" if !r.data["run"].is_null() && r.data["followed"] == true => {
            let run = &r.data["run"];
            let counts = run["counts"].as_object().map(|c| c.iter().map(|(k, v)| format!("{v} {k}")).collect::<Vec<_>>().join(", ")).unwrap_or_default();
            eprintln!("w3bs: run {} finished: {counts}", s(&run["id"]));
            return;
        }
        "fleet.exec" | "fleet.runs" if !r.data["run"].is_null() => {
            let run = &r.data["run"];
            println!("Run {} · {} · {}", s(&run["id"]), s(&run["command"]), s(&run["created_at"]));
            for x in run["results"].as_array().into_iter().flatten() {
                let name = x["machine_name"].as_str().filter(|n| !n.is_empty()).map(str::to_owned).unwrap_or_else(|| s(&x["machine_id"]));
                let exit = x["exit_code"].as_i64().map(|c| format!(" (exit {c})")).unwrap_or_default();
                println!("== {name}: {}{exit}", s(&x["status"]));
                if let Some(why) = x["reason"].as_str().filter(|w| !w.is_empty()) {
                    println!("   {why}");
                }
                if let Some(out) = x["stdout"].as_str().filter(|o| !o.is_empty()) {
                    print!("{out}");
                    if !out.ends_with('\n') {
                        println!();
                    }
                }
                if let Some(err) = x["stderr"].as_str().filter(|o| !o.is_empty()) {
                    eprint!("{err}");
                    if !err.ends_with('\n') {
                        eprintln!();
                    }
                }
            }
            if r.data["waited"] == false && run["queued"].as_u64().unwrap_or(0) > 0 {
                println!("Queued on {}; see the output with: w3bs fleet runs {}", s(&run["queued"]), s(&run["id"]));
            } else if r.data["timed_out"] == true {
                eprintln!("note: still waiting on some machines; see: w3bs fleet runs {}", s(&run["id"]));
            }
            return;
        }
        "fleet.runs" => {
            let list = r.data["runs"].as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("No runs yet. Try: w3bs fleet run \"uptime\" --on all");
                return;
            }
            let rows = list
                .iter()
                .map(|x| {
                    let counts = x["counts"].as_object().map(|m| m.iter().map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(", ")).unwrap_or_default();
                    let cmd: String = s(&x["command"]).replace('\n', " ").chars().take(50).collect();
                    vec![s(&x["id"]), x["created_at"].as_str().map(crate::fleet::ago).unwrap_or_default(), s(&x["via"]), counts, cmd]
                })
                .collect();
            table(&["ID", "WHEN", "VIA", "RESULTS", "COMMAND"], rows);
            return;
        }
        "fleet.run" => {
            println!("Queued {} on {} ({})", s(&r.data["action"]["action"]), s(&r.data["machine"]), s(&r.data["action"]["id"]));
            return;
        }
        "fleet.rm" => {
            println!("Removed {} from your fleet", s(&r.data["machine"]));
            return;
        }
        "fleet.leave" => {
            println!("{} left the fleet on {}", s(&r.data["name"]), s(&r.data["origin"]));
            if r.data["server"] != true {
                eprintln!("warning: could not reach {}; remove the machine on {}/fleet too", s(&r.data["origin"]), s(&r.data["origin"]));
            }
            return;
        }
        "packages" => {
            let pkgs = r.data["packages"].as_array().cloned().unwrap_or_default();
            if pkgs.is_empty() {
                println!("No matching packages.");
                return;
            }
            let long = r.data["long"] == true;
            table(
                &["PACKAGE", "TYPE", "VENDOR", "INSTALL"],
                pkgs.iter()
                    .map(|p| {
                        let ty = if p["agentic"] == true { "agentic" } else { "cli" };
                        vec![s(&p["id"]), ty.into(), s(&p["vendor"]), s(&p["install"])]
                    })
                    .collect(),
            );
            if long {
                println!();
                for p in &pkgs {
                    println!("{}  {}\n    {}", s(&p["id"]), s(&p["title"]), s(&p["description"]));
                }
            }
            eprintln!("{} packages ({}). Install one with: w3bs install <package>", pkgs.len(), s(&r.data["source"]));
            return;
        }
        "resource.search" => {
            let items = r.data["resources"].as_array().cloned().unwrap_or_default();
            table(
                &["RESOURCE", "VERSION", "VERIFIED", "NAME"],
                items.iter().map(|i| vec![s(&i["id"]), s(&i["version"]), if i["verification"]["valid"] == true { "yes".into() } else { "NO".into() }, s(&i["name"])]).collect(),
            );
            return;
        }
        "resource.resolve" | "resource.inspect" | "resource.verify" => {
            let m = &r.data["manifest"];
            let v = &r.data["verification"];
            if !m.is_null() {
                println!("{}\n  {}", s(&r.data["canonicalUri"]), s(&m["description"]));
                println!("  publisher: {} ({})  license: {}", s(&m["publisher"]["name"]), s(&m["publisher"]["namespace"]), s(&m["license"]));
            } else {
                println!("{}", s(&r.data["canonicalUri"]));
            }
            println!(
                "  verification: {}  signature: {}  publisher trusted: {}  revoked: {}  authority: {}",
                if v["valid"] == true { "valid" } else { "INVALID" },
                s(&v["signatureValid"]),
                s(&v["publisherTrusted"]),
                s(&v["revoked"]),
                s(&v["authority"])
            );
            println!("  digest: {}", s(&v["digest"]));
            return;
        }
        // The model's answer when a runner ran, else the rendered instructions.
        "resource.run" => {
            let d = &r.data;
            println!("{}", s(if d["runner"].is_null() { &d["output"] } else { &d["runner"]["answer"] }));
            return;
        }
        op if op.starts_with("resource.") => {
            println!("{}", serde_json::to_string_pretty(&r.data).unwrap());
            return;
        }
        "list" => {
            let pkgs = r.data["packages"].as_array().cloned().unwrap_or_default();
            if pkgs.is_empty() {
                println!("No packages installed. Find some with `w3bs search`.");
                return;
            }
            table(
                &["PACKAGE", "VERSION", "CHANNEL", "PINNED", "SOURCE", "COMMANDS"],
                pkgs.iter()
                    .map(|p| {
                        let ver = match (p["kind"].as_str(), p["version"].as_str()) {
                            (Some("curl"), Some(v)) => format!("{v} (curl)"),
                            (Some("curl"), None) => "(curl)".into(),
                            _ => s(&p["version"]),
                        };
                        let cmds = p["commands"].as_array().map(|a| a.iter().map(s).collect::<Vec<_>>().join(",")).unwrap_or_default();
                        vec![s(&p["id"]), ver, s(&p["channel"]), s(&p["pinned"]), s(&p["repository"]), cmds]
                    })
                    .collect(),
            );
        }
        "search" => {
            let hits = r.data["results"].as_array().cloned().unwrap_or_default();
            if hits.is_empty() {
                println!("No matches{}.", if r.data["complete"] == false { " in the repositories that could be checked" } else { "" });
            }
            table(
                &["PACKAGE", "KIND", "REPOSITORY", "DESCRIPTION"],
                hits.iter().map(|h| vec![s(&h["id"]), s(&h["kind"]), s(&h["repository"]), s(&h["description"])]).collect(),
            );
        }
        "repo.list" => {
            let repos = r.data["repositories"].as_array().cloned().unwrap_or_default();
            if repos.is_empty() {
                println!("No repositories. Add one with `w3bs repo add <alias> <https-url>`.");
                return;
            }
            table(&["ALIAS", "URL", "FINGERPRINT"], repos.iter().map(|x| vec![s(&x["alias"]), s(&x["url"]), s(&x["root_fingerprint"])]).collect());
        }
        "doctor" => {
            let issues = r.data["issues"].as_array().cloned().unwrap_or_default();
            if issues.is_empty() {
                println!("No problems found. Store: {}", s(&r.data["store"]));
            }
            for i in issues {
                println!("{}: {} ({})", s(&i["severity"]), s(&i["message"]), s(&i["code"]));
            }
        }
        "info" | "repo.info" | "repo.add" | "repo.update" | "repo.remove" | "gc" | "repair" | "self.remove" => {
            if let Value::Object(m) = &r.data {
                for (k, v) in m {
                    match v {
                        Value::Array(a) if !a.is_empty() && a[0].is_object() => {
                            println!("{k}:");
                            for x in a {
                                println!("  {}", x);
                            }
                        }
                        _ => println!("{k}: {}", s(v)),
                    }
                }
            }
        }
        _ => {}
    }
    if !r.packages.is_empty() {
        table(
            &["PACKAGE", "INSTALLED", "CANDIDATE", "RESULT"],
            r.packages
                .iter()
                .map(|p| {
                    let st = serde_json::to_value(p.status).unwrap();
                    let mut result = s(&st).replace('_', " ");
                    if let Some(reason) = &p.reason {
                        result = format!("{result}: {reason}");
                    }
                    if let Some(e) = &p.error {
                        result = format!("{result}: {} ({})", e.message, e.code);
                    }
                    if let Some(sig) = &p.signature {
                        result = format!("{result} [{sig}]");
                    }
                    vec![p.id.clone(), p.from.clone().unwrap_or("-".into()), p.to.clone().unwrap_or("-".into()), result]
                })
                .collect(),
        );
    } else if matches!(r.operation.as_str(), "update" | "outdated" | "dist-upgrade") && r.data.get("manager_update").is_none() {
        println!("Everything is up to date.");
    }
    if let Some(n) = r.data.get("manager_update").and_then(|v| v.as_str()) {
        println!("{n}");
    }
}

#[cfg(test)]
mod volume_tests {
    use super::*;
    use serde_json::json;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn fleet_ls_volume_cells() {
        let seed = json!({ "name": "seed.vienna", "volumes": [
            { "mount": "/mnt/vdb", "device": "/dev/vdb", "fs": "ext4", "total": 3700 * GIB, "available": 925 * GIB, "large": true },
            { "mount": "/mnt/scratch", "device": "/dev/vdc", "fs": "xfs", "total": 50 * GIB, "available": 50 * GIB, "large": false },
        ] });
        // A server from before `volumes` was listed: only what the agent sent.
        let old_server = json!({ "name": "old", "info": { "volumes": [{ "mount": "/data", "total": 100 * GIB, "available": 0 }] } });
        let none = json!({ "name": "dev2", "info": {}, "volumes": [] });
        let old_agent = json!({ "name": "legacy", "info": {} });
        assert_eq!(volume_summary(&seed), "2 (3.7 TB)");
        assert_eq!(volume_summary(&old_server), "1 (100 GB)");
        assert_eq!(volume_summary(&none), "-");
        assert_eq!(volume_summary(&old_agent), "-");
        let rows = volume_rows(&[seed, old_server, none, old_agent]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], ["seed.vienna", "/mnt/vdb", "3.6 TB", "925 GB", "75%", "ext4", "/dev/vdb", "large"]);
        assert_eq!(rows[1], ["seed.vienna", "/mnt/scratch", "50 GB", "50 GB", "0%", "xfs", "/dev/vdc", ""]);
        assert_eq!(rows[2], ["old", "/data", "100 GB", "0 B", "100%", "-", "-", "large"]);
    }
}
