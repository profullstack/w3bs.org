"""Drives the CLI and the MCP server against the two target applications."""
import json, os, subprocess, sys, tempfile, time

BIN, HERE = sys.argv[1:3]
D = tempfile.mkdtemp()
env = dict(os.environ, W3BS_DESKTOP_RUNTIME_DIR=D + "/run", W3BS_DESKTOP_CONFIG_DIR=D + "/config", W3BS_DESKTOP_STATE_DIR=D + "/state", XDG_DATA_HOME=D + "/share", W3BS_DESKTOP_AGENT="rig")
good = bad = 0


def check(ok, what, why=""):
    global good, bad
    good, bad = good + bool(ok), bad + (not ok)
    print(("ok   " if ok else "FAIL ") + what + ("" if ok else f"   [{why}]"), flush=True)


def run(*a, text=None):
    p = subprocess.run([BIN, "--json", *a], env=env, input=text, capture_output=True, text=True, timeout=90)
    try:
        return p.returncode, json.loads(p.stdout)
    except ValueError:
        return p.returncode, {"raw": p.stdout, "err": p.stderr}


def data(*a, **k):
    return run(*a, **k)[1].get("data") or {}


def until(f, secs=8):
    end = time.time() + secs
    while time.time() < end:
        try:
            v = f()
            if v:
                return v
        except Exception:
            pass
        time.sleep(0.15)
    return None


apps = os.path.join(D, "share", "applications")
os.makedirs(apps)
for n in ("gtk", "qt"):
    open(f"{apps}/{n}-target.desktop", "w").write(f"[Desktop Entry]\nType=Application\nName={n} target\nExec=python3 {HERE}/{n}_app.py {D}/{n}.json\n")
daemon = subprocess.Popen([BIN, "daemon", "--adapter", "accessibility", "--enabled-by-default"], env=env)
check(until(lambda: run("status")[1].get("state") == "enabled"), "broker up on the accessibility bus")
run("agents", "add", "rig", "--preset", "broad", "--grant", "clipboard_read", "--grant", "clipboard_write")
run("agents", "add", "watcher", "--preset", "observe")


def got(app):
    return json.load(open(f"{D}/{app}.json"))


def ref(app, role, name):
    els = data("ui", "find", "--app", f"{app} target", "--role", role, "--name", name).get("elements", [])
    return els[0]["ref"] if els else "@e999999"


rc, v = run("apps", "list")
check({"gtk-target", "qt-target"} <= {a["id"] for a in v["data"]["result"] if True} if isinstance(v.get("data"), dict) else {"gtk-target", "qt-target"} <= {a["id"] for a in v["data"]}, "apps list reads desktop entries", str(v)[:200])
for app in ("gtk", "qt"):
    v = data("apps", "launch", f"{app}-target")
    check(v.get("opened"), f"{app}: apps launch starts it and reports its window", str(v)[:300])
    t0 = time.time()
    v = until(lambda: (s := data("ui", "snapshot", "--app", f"{app} target")) and "Save" in s.get("snapshot", "") and s) or {}
    snap = v.get("snapshot", "")
    print("     " + snap.replace("\n", "\n     "))
    check('button "Save"' in snap and 'checkbox "Wrap lines"' in snap and v.get("complete"), f"{app}: snapshot reads the window ({v.get('elements')} elements)")
    check("hunter2" not in snap and '"Secret"' in snap and "protected" in snap, f"{app}: the password field is there, its value is not")
    check('"Print" disabled' in snap, f"{app}: a disabled button says so")
    one = data("ui", "snapshot", "--app", f"{app} target", "-i").get("snapshot", "")
    check("Plain words" in snap and "Plain words" not in one and '"Save"' in one, f"{app}: interactive-only drops plain text")
    check(data("ui", "snapshot", "--app", f"{app} target").get("snapshot") == snap, f"{app}: references are stable")

    n = ref(app, "textbox", "Name")
    v = data("ui", "fill", n, "--stdin", text="Ada Lovelace")
    check(v.get("verified") is True and until(lambda: got(app)["name"] == "Ada Lovelace"), f"{app}: fill, read back", f"{v} {got(app)}")
    check(data("ui", "get", n).get("value") == "Ada Lovelace", f"{app}: get reads the value")
    v = data("ui", "clear", n)
    check(v.get("verified") is True and until(lambda: got(app)["name"] == ""), f"{app}: clear", str(v))
    w = ref(app, "checkbox", "Wrap")
    check(run("ui", "is", w, "checked")[0] == 1, f"{app}: is checked says false with exit code 1")
    v = data("ui", "check", w)
    check(v.get("verified") is True and until(lambda: got(app)["wrap"] is True), f"{app}: check", str(v))
    v = data("ui", "check", w)
    check(v.get("already") is True and got(app)["wrap"] is True, f"{app}: checking again changes nothing", str(v))
    check(run("ui", "is", w, "checked")[0] == 0, f"{app}: is checked says true")
    v = data("ui", "set-value", ref(app, "slider", "Volume"), "42")
    check(v.get("verified") is True and until(lambda: got(app)["volume"] == 42), f"{app}: set a slider", f"{v} {got(app)}")
    rc, v = run("ui", "fill", ref(app, "textbox", "Secret"), "--stdin", text="x")
    check(rc == 4 and v["error"]["code"] == "denied", f"{app}: filling a password is refused", str(v))
    rc, v = run("ui", "click", ref(app, "button", "Print"))
    check(rc == 2 and v["error"]["details"]["kind"] == "element_disabled", f"{app}: pressing a disabled button is refused", str(v))

    v = data("ui", "click", ref(app, "button", "Save"))
    check(until(lambda: got(app)["saved"] == 1), f"{app}: click presses the button once", f"{v} {got(app)}")
    check(any(o["title"] == "Saved!" for o in v.get("opened", [])), f"{app}: the dialog it opened is reported", str(v.get("opened")))
    rc, v = run("ui", "wait", "--app", "Saved!", "--role", "button", "--name", "OK", "--timeout-ms", "5000")
    check(rc == 0, f"{app}: wait finds the dialog's button", str(v))
    ok = (v.get("data", {}).get("found") or {}).get("ref", "@e999999")
    run("ui", "click", ok)
    rc, v = run("ui", "wait", "--app", "Saved!", "--name", "OK", "--gone", "--timeout-ms", "5000")
    check(rc == 0, f"{app}: and then it is gone", str(v))
    rc, v = run("ui", "get", ok)
    check(rc == 6 and v["error"]["details"].get("kind") == "ref_stale" and v["retry"] == "observe", f"{app}: a reference into it is stale now (exit 6)", str(v))
    rc, v = run("ui", "wait", "--app", f"{app} target", "--name", "Never", "--timeout-ms", "400")
    check(rc == 1 and v["ok"] is False and v["data"]["met"] is False, f"{app}: a wait that fails exits 1")

g = ref("gtk", "button", "Remove me")
run("ui", "click", g)
rc, v = run("ui", "click", g)
check(rc == 6, "gtk: an element removed by its application is stale", str(v))
run("ui", "click", ref("gtk", "menuitem", "File"))
m = until(lambda: (r := ref("gtk", "menuitem", "Mark saved")) != "@e999999" and r, 3)
run("ui", "click", m or "@e999999")
check(until(lambda: got("gtk")["saved"] == 100), "gtk: a menu item", f"{m} {got('gtk')}")
v = data("ui", "select", ref("qt", "listitem", "Pear"))
check(until(lambda: got("qt")["pick"] == "Pear"), "qt: select a list item", f"{v} {got('qt')}")

# Several steps in one call, and stopping at the first failure.
n, w = ref("qt", "textbox", "Name"), ref("qt", "checkbox", "Wrap")
steps = [{"tool": "ui_fill", "args": {"ref": n, "text": "batch"}}, {"tool": "ui_act", "args": {"ref": w, "op": "uncheck"}}]
rc, v = run("ui", "batch", text=json.dumps(steps))
check(rc == 0 and until(lambda: got("qt")["name"] == "batch" and not got("qt")["wrap"]), "batch does every step", str(v)[:300])
rc, v = run("ui", "batch", text=json.dumps([{"tool": "ui_click", "args": {"ref": "@e999999"}}, steps[0]]))
check(rc == 1 and v["data"]["steps_done"] == 0, "batch stops at the first failure", str(v)[:300])

rc, v = run("clipboard", "set", "--stdin", text="from the agent")
if rc == 0:
    check(data("clipboard", "get").get("text") == "from the agent", "clipboard round trip")
else:
    check(False, "clipboard round trip", str(v))
rc, v = run("ui", "snapshot", "--app", "gtk target", "--agent", "watcher")
check(rc == 0, "an observe agent may look")
rc, v = run("ui", "click", "@e1", "--agent", "watcher")
check(rc == 4, "and may not act", str(v))
rc, v = run("clipboard", "get", "--agent", "watcher")
check(rc == 4, "nor read the clipboard", str(v))

# The same through MCP, with a task.
p = subprocess.Popen([BIN, "mcp", "serve", "--stdio", "--agent", "rig"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)


def mcp(method, **params):
    p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}) + "\n")
    p.stdin.flush()
    return json.loads(p.stdout.readline())["result"]


def tool(name, **a):
    return mcp("tools/call", name=name, arguments=a)


names = {t["name"] for t in mcp("tools/list")["tools"]}
check({"ui_snapshot", "ui_find", "ui_get", "ui_wait", "ui_click", "ui_fill", "ui_act", "window_act", "app_list", "app_launch", "clipboard_read", "clipboard_write", "desktop_batch", "desktop_guide"} <= names, "MCP lists the tools")
r = tool("ui_snapshot", app="qt target")
check('button "Save"' in r["content"][0]["text"], "MCP ui_snapshot is readable text")
check(tool("ui_fill", ref=n, text="mcp").get("isError"), "MCP: no act before task_begin")
tool("task_begin", description="rig")
check(not tool("ui_fill", ref=n, text="mcp").get("isError") and until(lambda: got("qt")["name"] == "mcp"), "MCP ui_fill")
check(tool("desktop_guide")["content"][0]["text"].startswith("---"), "MCP desktop_guide")
run("disable")
check(tool("ui_fill", ref=n, text="late").get("isError") and got("qt")["name"] == "mcp", "nothing lands after disable")
p.stdin.close()
daemon.terminate()
print(f"\n{good} ok, {bad} failed")
sys.exit(bad > 0)
