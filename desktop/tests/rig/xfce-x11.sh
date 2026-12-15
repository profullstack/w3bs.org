#!/bin/sh
# Agentic Desktop Layer: prove the X11 backend (linux-x11) drives a real XFCE session (xfwm4,
# xfce4-panel, xfdesktop, xfce4-terminal on an Xvfb X server), inside a disposable container.
# Nothing is installed on the host.
#
#   desktop/tests/rig/xfce-x11.sh [SCRATCH_DIR]
#   MEMORY=2g CPUS=2 desktop/tests/rig/xfce-x11.sh          # container limits (the defaults)
#   W3BS_DESKTOP_BIN=/path/to/w3bs-desktop desktop/tests/rig/xfce-x11.sh   # skip the build inside
#   KEEP=1 desktop/tests/rig/xfce-x11.sh                    # leave the container for a look around
#
# Needs only docker: Xvfb has no GPU, DRM or uinput requirement. w3bs-desktop is built inside the
# container (debug profile, to fit the memory limit) into desktop/target/rig-xfce, so the build
# cache survives between runs and stays inside the workspace's own target directory.
#
# The person's keyboard and mouse. A container has no hardware, and everything xdotool injects
# with `key`, `type` and `click` goes through the server's XTEST devices: exactly the events the
# adapter must not count, which the typing checks prove (thousands of our own XTEST events and no
# takeover). Two other paths stand in for the person:
# - `xdotool mousemove` is XWarpPointer: no raw event at all, caught by the adapter's "the
#   pointer is not where I left it" check.
# - devkey.py presses a key on "Xvfb keyboard", the server's own non-XTEST keyboard device, with
#   XTestFakeDeviceKeyEvent. The X server delivers that as a raw event from that device, which is
#   what a real keyboard's key press looks like to the adapter.
#
# What cannot be shown here: a real polkit prompt (the rig runs as root, whom polkit never asks;
# xfce-polkit's own start-up dialog and a stand-in window with a polkit agent's class are used)
# and a real unlock (no password; the real xfce4-screensaver lock runs last).
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
SRC=${SRC:-$(cd "$HERE/../.." && pwd)}            # the desktop/ workspace
RIG=${1:-${CLAUDE_JOB_DIR:-$HOME/scratch}/xfce-rig}
NAME=${NAME:-adl-xfce-rig}
IMAGE=${IMAGE:-fedora:44}
MEMORY=${MEMORY:-2g}
CPUS=${CPUS:-2}
TARGET=${TARGET:-$SRC/target/rig-xfce}
mkdir -p "$RIG" "$TARGET"

cleanup() { docker rm -f "$NAME" >/dev/null 2>&1 || true; }
[ "${KEEP:-0}" = 1 ] || trap cleanup EXIT

set -- --memory "$MEMORY" --cpus "$CPUS" --init -e HOST_IDS="$(id -u):$(id -g)" -e JOBS="${JOBS:-2}" \
  -v "$SRC":/src:ro -v "$RIG":/rig -v "$TARGET":/target
if [ -n "${W3BS_DESKTOP_BIN:-}" ]; then
  cp "$W3BS_DESKTOP_BIN" "$RIG/w3bs-desktop"
  set -- "$@" -e PREBUILT=1
fi
docker run -d --name "$NAME" "$@" "$IMAGE" sleep infinity >/dev/null

# ---------------------------------------------------------------- inner helpers
cat > "$RIG/env.sh" <<'EOF'
export DISPLAY=:99 XDG_SESSION_TYPE=x11 XDG_CURRENT_DESKTOP=XFCE XDG_SESSION_DESKTOP=xfce
export XDG_RUNTIME_DIR=/run/user/0
export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/0/bus
export LANG=C.UTF-8
export W3BS_DESKTOP_RUNTIME_DIR=/root/w3bs/run W3BS_DESKTOP_CONFIG_DIR=/root/w3bs/config W3BS_DESKTOP_STATE_DIR=/root/w3bs/state
export PATH=/rig/bin:$PATH
EOF

# win.py TITLE FIELD < windows-list JSON -> that window's field (bounds as "x y w h")
cat > "$RIG/win.py" <<'EOF'
import json, math, sys
def find(v):
    if isinstance(v, list) and v and isinstance(v[0], dict) and "app_id" in v[0]: return v
    for c in (v.values() if isinstance(v, dict) else v if isinstance(v, list) else []):
        r = find(c)
        if r is not None: return r
    return None
ws = find(json.load(sys.stdin)) or []
title, field = sys.argv[1], sys.argv[2]
if title == "-":   # summary
    print(len(ws), sum(1 for w in ws if w["focused"]), " ".join(sorted(w["title"] for w in ws)))
    sys.exit()
for w in ws:
    if w["title"] == title:
        v = w.get(field)
        if field == "bounds" and v: v = " ".join(str(math.floor(v[k] + 0.5)) for k in ("x", "y", "width", "height"))
        print(v if v is not None else "")
        break
EOF

# geom.sh WINDOW_ID -> "x y w h" of the window manager's frame: the client's ancestor that is a
# child of the root window, as xwininfo measures it (an independent path: the adapter adds
# _NET_FRAME_EXTENTS to the client's own box instead).
cat > "$RIG/geom.sh" <<'EOF'
#!/bin/sh
w=$1
while :; do
  set -- $(xwininfo -id "$w" -tree | awk '/Root window id:/ {r=$4} /Parent window id:/ {p=$4} END {print r, p}')
  [ "$1" = "$2" ] && break
  w=$2
done
xwininfo -id "$w" | awk '/Absolute upper-left X:/ {x=$NF} /Absolute upper-left Y:/ {y=$NF} /^  Width:/ {w=$NF} /^  Height:/ {h=$NF} END {print x, y, w, h}'
EOF

# patch.py CLASS X Y W H RRGGBB SECONDS: an override-redirect window (no frame, not in the window
# manager's list) with a class and a flat colour. A screen locker's window is exactly this; so is
# the colour patch the screenshot check reads back.
cat > "$RIG/patch.py" <<'EOF'
import ctypes, sys, time
from ctypes import c_int, c_long, c_ulong, c_uint, c_void_p, c_char_p, byref
cls, x, y, w, h, rgb, secs = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5]), int(sys.argv[6], 16), float(sys.argv[7])
X = ctypes.CDLL("libX11.so.6")
X.XOpenDisplay.restype = c_void_p
X.XDefaultRootWindow.restype = c_ulong
X.XDefaultRootWindow.argtypes = [c_void_p]
X.XCreateWindow.restype = c_ulong
X.XCreateWindow.argtypes = [c_void_p, c_ulong, c_int, c_int, c_uint, c_uint, c_uint, c_int, c_uint, c_void_p, c_ulong, c_void_p]
X.XSetClassHint.argtypes = [c_void_p, c_ulong, c_void_p]
X.XMapRaised.argtypes = [c_void_p, c_ulong]
X.XFlush.argtypes = [c_void_p]
class Attr(ctypes.Structure):
    _fields_ = [("background_pixmap", c_ulong), ("background_pixel", c_ulong), ("border_pixmap", c_ulong), ("border_pixel", c_ulong),
                ("bit_gravity", c_int), ("win_gravity", c_int), ("backing_store", c_int), ("backing_planes", c_ulong), ("backing_pixel", c_ulong),
                ("save_under", c_int), ("event_mask", c_long), ("do_not_propagate_mask", c_long), ("override_redirect", c_int), ("colormap", c_ulong), ("cursor", c_ulong)]
class Hint(ctypes.Structure):
    _fields_ = [("res_name", c_char_p), ("res_class", c_char_p)]
d = X.XOpenDisplay(None)
a = Attr(); a.background_pixel = rgb; a.override_redirect = 1
win = X.XCreateWindow(d, X.XDefaultRootWindow(d), x, y, w, h, 0, 0, 1, None, (1 << 1) | (1 << 9), byref(a))
X.XSetClassHint(d, win, byref(Hint(cls.encode(), cls.encode())))
X.XMapRaised(d, win); X.XFlush(d)
time.sleep(secs)
EOF

# devkey.py DEVICE_ID KEYCODE: press and release a key on one input device (not the XTEST one).
cat > "$RIG/devkey.py" <<'EOF'
import ctypes, sys
from ctypes import c_int, c_uint, c_ulong, c_void_p
X, Xi, Xtst = ctypes.CDLL("libX11.so.6"), ctypes.CDLL("libXi.so.6"), ctypes.CDLL("libXtst.so.6")
X.XOpenDisplay.restype = c_void_p
X.XSync.argtypes = [c_void_p, c_int]
Xi.XOpenDevice.restype = c_void_p
Xi.XOpenDevice.argtypes = [c_void_p, c_ulong]
Xtst.XTestFakeDeviceKeyEvent.argtypes = [c_void_p, c_void_p, c_uint, c_int, c_void_p, c_int, c_ulong]
d = X.XOpenDisplay(None)
dev = Xi.XOpenDevice(d, int(sys.argv[1]))
assert dev, "cannot open device " + sys.argv[1]
for press in (1, 0):
    Xtst.XTestFakeDeviceKeyEvent(d, dev, int(sys.argv[2]), press, None, 0, 0)
X.XSync(d, 0)
EOF

# pixel.py PNG X Y -> "WIDTH HEIGHT rrggbb" of that pixel (8-bit RGB or RGBA, no interlace).
cat > "$RIG/pixel.py" <<'EOF'
import struct, sys, zlib
data = open(sys.argv[1], "rb").read(); px, py = int(sys.argv[2]), int(sys.argv[3])
assert data[:8] == b"\x89PNG\r\n\x1a\n"
pos, idat = 8, b""
while pos < len(data):
    n, kind = struct.unpack(">I4s", data[pos:pos + 8])
    body = data[pos + 8:pos + 8 + n]; pos += 12 + n
    if kind == b"IHDR": w, h, depth, color, _, _, lace = struct.unpack(">IIBBBBB", body)
    if kind == b"IDAT": idat += body
assert depth == 8 and color in (2, 6) and lace == 0, (depth, color, lace)
bpp = 3 if color == 2 else 4
raw = zlib.decompress(idat); stride = w * bpp
prev = bytearray(stride)
for row in range(py + 1):
    f = raw[row * (stride + 1)]; cur = bytearray(raw[row * (stride + 1) + 1:(row + 1) * (stride + 1)])
    for i in range(stride):
        a = cur[i - bpp] if i >= bpp else 0; b = prev[i]; c = prev[i - bpp] if i >= bpp else 0
        if f == 1: cur[i] = (cur[i] + a) & 255
        elif f == 2: cur[i] = (cur[i] + b) & 255
        elif f == 3: cur[i] = (cur[i] + (a + b) // 2) & 255
        elif f == 4:
            p = a + b - c; pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
            cur[i] = (cur[i] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
    prev = cur
print(w, h, prev[px * bpp:px * bpp + 3].hex())
EOF

cat > "$RIG/inner.sh" <<'EOF'
#!/bin/sh
set -eu
L=/rig/logs; mkdir -p $L /rig/bin
pass=0; fail=0
ok()  { pass=$((pass+1)); echo "PASS: $*"; }
bad() { fail=$((fail+1)); echo "FAIL: $*"; }
# Files made here are root's; hand the mounted directories back to the person who ran the rig.
trap 'chown -R "$HOST_IDS" /rig /target 2>/dev/null || true' EXIT

echo "== packages"
dnf -y install --setopt=install_weak_deps=False xorg-x11-server-Xvfb xfce4-session xfwm4 xfce4-panel xfdesktop xfce4-settings \
  xfce4-terminal xfce4-screensaver xterm dbus-daemon xdotool xprop xwininfo xinput xrandr xmodmap setxkbmap \
  procps-ng diffutils file python3 >$L/dnf.log 2>&1 || { tail -5 $L/dnf.log; exit 1; }

echo "== build"
if [ "${PREBUILT:-}" = 1 ]; then
  cp /rig/w3bs-desktop /rig/bin/w3bs-desktop
else
  dnf -y install --setopt=install_weak_deps=False cargo rust gcc >>$L/dnf.log 2>&1 || { tail -5 $L/dnf.log; exit 1; }
  (cd /src && CARGO_HOME=/rig/cargo CARGO_TARGET_DIR=/target CARGO_PROFILE_DEV_DEBUG=0 cargo build -j "${JOBS:-2}" -p w3bs-desktop >$L/build.log 2>&1) || { tail -30 $L/build.log; exit 1; }
  cp /target/debug/w3bs-desktop /rig/bin/w3bs-desktop
fi

. /rig/env.sh
mkdir -p -m 0700 $XDG_RUNTIME_DIR /root/w3bs

echo "== session"
setsid Xvfb :99 -screen 0 1920x1080x24 -nolisten tcp >$L/xvfb.log 2>&1 &
for i in $(seq 1 50); do [ -S /tmp/.X11-unix/X99 ] && break; sleep 0.2; done
setsid dbus-daemon --session --address=$DBUS_SESSION_BUS_ADDRESS --nofork --nopidfile >$L/dbus.log 2>&1 &
sleep 1
setsid xfce4-session >$L/xfce4-session.log 2>&1 &
until_() { for i in $(seq 1 ${2:-25}); do eval "$1" && return 0; sleep 0.2; done; return 1; }
until_ 'xprop -root _NET_SUPPORTING_WM_CHECK 2>/dev/null | grep -q "window id"' 150 || { echo "no window manager"; tail -20 $L/xfce4-session.log; exit 1; }
until_ 'pgrep -x xfce4-panel >/dev/null && pgrep -x xfdesktop >/dev/null' 100 || true
sleep 3
WM=$(xprop -id "$(xprop -root _NET_SUPPORTING_WM_CHECK | awk '{print $NF}')" _NET_WM_NAME | cut -d'"' -f2)
[ "$WM" = Xfwm4 ] && pgrep -x xfce4-panel >/dev/null && pgrep -x xfdesktop >/dev/null && ok "XFCE session up: xfce4-session, $WM, xfce4-panel, xfdesktop on Xvfb 1920x1080" || bad "session: wm=$WM $(pgrep -l xfce | tr '\n' ' ')"
echo "compositor: $(xprop -root _NET_WM_CM_S0 >/dev/null 2>&1; xdotool getselectionowner 2>/dev/null || true) $(xfconf-query -c xfwm4 -p /general/use_compositing 2>/dev/null | sed 's/^/use_compositing=/')"
echo "input devices: $(xinput list --name-only | tr '\n' ',' )"
xmodmap -pke > /root/keymap-before.txt

echo "== targets"
term() { setsid xfce4-terminal --disable-server --title="$1" --dynamic-title-mode=none --geometry="80x24+$2+$3" -x sh -c "stty -icanon -echo; exec cat > /root/$4.txt" >$L/term-$4.log 2>&1 & }
term T1 100 100 t1
until_ 'xdotool search --name "^T1$" >/dev/null 2>&1' 50 || true
term T2 400 300 t2
until_ 'xdotool search --name "^T2$" >/dev/null 2>&1' 50 || true
sleep 1
active() { xdotool getactivewindow getwindowname 2>/dev/null || echo none; }
cursor() { xdotool getmouselocation | sed 's/x:\([0-9]*\) y:\([0-9]*\).*/\1,\2/'; }

echo "== broker"
setsid w3bs-desktop daemon --adapter auto >$L/daemon.log 2>&1 &
until_ '[ -S /root/w3bs/run/control.sock ]' 100 || { cat $L/daemon.log; exit 1; }
W() { w3bs-desktop --json "$@"; }
state() { w3bs-desktop --json status | grep -o '"state": "[a-z]*"' | head -1 | cut -d'"' -f4; }
reason() { tail -n 8 /root/w3bs/state/audit/* | grep -o '"reason":"[^"]*"' | tail -1; }
type_() { printf '%s' "$1" | W keyboard type --agent tester --stdin >/dev/null; }
w3bs-desktop agents add tester --preset broad >/dev/null
# The person at this rig said "Always allow" (the drive prompt has its own conformance tests).
w3bs-desktop drive always-allow on >/dev/null
w3bs-desktop --json status | grep -q '"adapter": "linux-x11"' && ok "--adapter auto picked linux-x11 on XDG_SESSION_TYPE=x11, XDG_CURRENT_DESKTOP=XFCE" || { bad "adapter: $(w3bs-desktop --json status | grep adapter)"; cat $L/daemon.log; }
rm -f /root/ctl.fifo; mkfifo /root/ctl.fifo
setsid sh -c 'exec sleep infinity > /root/ctl.fifo' &
setsid w3bs-desktop control < /root/ctl.fifo > $L/control.log 2>&1 &
sleep 1
echo enable > /root/ctl.fifo
until_ '[ "$(state)" = enabled ]' 50 && ok "enabled from the native control" || { bad "enable: $(state)"; cat $L/control.log; }
W capabilities > /root/caps.json
python3 - <<'PY' && ok "capabilities: $(cat /root/caps.txt)" || bad "capabilities: $(cat /root/caps.json)"
import json
def find(v):
    if isinstance(v, list) and v and isinstance(v[0], dict) and "capability" in v[0]: return v
    for c in (v.values() if isinstance(v, dict) else v if isinstance(v, list) else []):
        r = find(c)
        if r is not None: return r
caps = {c["capability"]: c for c in find(json.load(open("/root/caps.json")))}
want = ["pointer", "keyboard", "screen_capture", "windows"]
open("/root/caps.txt", "w").write(", ".join("%s %s" % (k, caps[k]["availability"]) for k in want + ["accessibility"] if k in caps))
assert all(caps[k]["availability"] == "available" and caps[k]["backend"] == "linux-x11" for k in want), caps
f = caps["keyboard"].get("features", [])
assert "physical_input_detection" in f and "emergency_hotkey:Super+Alt+Escape" in f and "unicode_text" in f, f
assert "frame_stream" in caps["screen_capture"].get("features", []), caps["screen_capture"]
PY
W layout --agent tester > /root/layout.json
DISP=$(python3 -c 'import json; d=json.load(open("/root/layout.json"))["data"]["displays"]; assert len(d)==1 and d[0]["logical"]=={"x":0.0,"y":0.0,"width":1920.0,"height":1080.0} and d[0]["scale"]==1.0, d; print(d[0]["id"])' 2>/root/layout.err) \
  && ok "layout from RandR: display $DISP 1920x1080 at 0,0, scale 1" || bad "layout: $(cat /root/layout.json /root/layout.err)"

echo "== interlock: the real xfce-polkit agent's dialog"
# xfce4-session autostarts xfce-polkit. With no system bus in the container it cannot register,
# and says so in a dialog of its own: a real window of the real agent, which must stop input.
if until_ 'xdotool search --class "^xfce-polkit$" >/dev/null 2>&1' 25; then
  set +e; W mouse move --agent tester --x 400 --y 300 >/root/pk0.out 2>&1; rc=$?; set -e
  [ $rc = 4 ] && grep -q "authentication dialog (xfce-polkit)" /root/pk0.out && [ "$(state)" = enabled ] \
    && ok "xfce-polkit dialog on screen: input refused ($(grep -o 'input paused: [^;"]*' /root/pk0.out | head -1)), broker stays enabled" || bad "xfce-polkit dialog rc=$rc $(cat /root/pk0.out)"
  pkill -x xfce-polkit || true
  until_ '! xdotool search --class "^xfce-polkit$" >/dev/null 2>&1' 25 || true
else
  echo "xfce-polkit showed no dialog here; the stand-in prompt below covers the interlock"
fi

echo "== pointer"
for p in "400 300" "1500 900"; do
  set -- $p
  W mouse move --agent tester --x $1 --y $2 --display $DISP >/dev/null
  got=$(cursor)
  [ "$got" = "$1,$2" ] && ok "pointer at $got (read back with xdotool)" || bad "pointer: wanted $1,$2 got $got"
done

echo "== click switches focus, keyboard lands in the clicked window"
W windows list --agent tester > /root/wins.json
T1=$(python3 /rig/win.py T1 id < /root/wins.json); T2=$(python3 /rig/win.py T2 id < /root/wins.json)
set -- $(sh /rig/geom.sh $T1); x1=$(( $1 + 15 )); y1=$(( $2 + $4 / 2 ))     # left strip of T1 (T2 cascades right)
set -- $(sh /rig/geom.sh $T2); x2=$(( $1 + $3 - 15 )); y2=$(( $2 + $4 / 2 ))
W mouse click --agent tester --x $x1 --y $y1 >/dev/null; sleep 0.3
[ "$(active)" = T1 ] && ok "click focused T1" || bad "click did not focus T1: $(active)"
type_ "hello from w3bs desktop 123"; W keyboard press --agent tester --key Enter >/dev/null
type_ "héllo üß €"; W keyboard press --agent tester --key Enter >/dev/null
# Every ASCII key on both levels, then more distinct characters off the layout (48) than the
# adapter borrows keycodes for (32), so the typing-in-parts path runs too.
cat > /root/text.txt <<'TXT'
abcdefghijklmnopqrstuvwxyz ABCDEFGHIJKLMNOPQRSTUVWXYZ 0123456789
!@#$%^&*()_+-=[]{};':",./<>?\|`~
Привет мир ✓ 日本語 αβγδεζηθικλμνξοπρστυφχψω
一二三四五六七八九十百千万円年月日時分秒
TXT
W keyboard type --agent tester --from-file /root/text.txt >/root/type.out 2>&1 || cat /root/type.out
W mouse click --agent tester --x $x2 --y $y2 >/dev/null; sleep 0.3
[ "$(active)" = T2 ] && ok "click focused T2" || bad "click did not focus T2: $(active)"
type_ "into T2"; sleep 1
[ "$(sed -n 1p /root/t1.txt)" = "hello from w3bs desktop 123" ] && ok "ASCII typed exactly" || bad "ASCII: $(sed -n 1p /root/t1.txt | od -c | head -2)"
[ "$(sed -n 2p /root/t1.txt)" = "héllo üß €" ] && ok "non-ASCII text typed exactly through borrowed keycodes: $(sed -n 2p /root/t1.txt)" || bad "non-ASCII: $(sed -n 2p /root/t1.txt | od -c | head -2)"
[ "$(sed -n '3,$p' /root/t1.txt | sha256sum)" = "$(sha256sum < /root/text.txt)" ] && ok "4 more lines exact: both levels of every ASCII key, Cyrillic, Greek, 20 CJK (typed in parts)" || { bad "long text differs"; sed -n '3,$p' /root/t1.txt | diff - /root/text.txt | head -6; }
[ "$(cat /root/t2.txt)" = "into T2" ] && ok "second window got only its text" || bad "T2: $(cat /root/t2.txt)"
[ "$(state)" = enabled ] && ok "our own XTEST events were not taken for the person (still enabled)" || bad "state after typing: $(state) $(reason)"

echo "== screenshot"
python3 /rig/patch.py rig-patch 1700 900 100 100 336699 6 &
patch=$!
sleep 1
W screen capture --agent tester --display $DISP --output /rig/shot.png >/dev/null
file /rig/shot.png | grep -q "PNG image data, 1920 x 1080" && ok "$(file -b /rig/shot.png)" || bad "screenshot: $(file /rig/shot.png)"
px=$(python3 /rig/pixel.py /rig/shot.png 1750 950)
[ "$px" = "1920 1080 336699" ] && ok "a #336699 patch at 1750,950 reads back as $px (channel order right)" || bad "pixel: $px"
px=$(python3 /rig/pixel.py /rig/shot.png 1500 900)
echo "pixel under the pointer (1500,900): $px"
wait $patch

echo "== live view"
# The first look is the whole display, read through the DAMAGE frame stream. Then a window
# appears: only its rectangle comes back, and the same colour reads back from the small image.
sleep 0.5
W screen watch --agent tester --display $DISP --reset --timeout-ms 0 --output /rig/w0.png > /root/w0.json
grep -q '"keyframe": true' /root/w0.json && grep -q '"source": "stream"' /root/w0.json && file /rig/w0.png | grep -q "1920 x 1080" \
  && ok "live view: first look is the whole display from the frame stream" || bad "watch keyframe: $(cat /root/w0.json)"
python3 /rig/patch.py rig-patch 1200 300 100 100 993366 5 &
patch=$!
W screen watch --agent tester --display $DISP --timeout-ms 4000 --settle-ms 500 --output /rig/w1.png > /root/w1.json
python3 - <<'PY' && ok "live view: a new window came back as $(cat /root/w1.txt)" || bad "watch after a window appeared: $(cat /root/w1.json)"
import json, subprocess
w = json.load(open("/root/w1.json"))
r = w["region"]
assert w["changed"] and w["source"] == "stream" and not w["keyframe"], w
assert r["x"] <= 1200 and r["y"] <= 300 and r["x"] + r["width"] >= 1300 and r["y"] + r["height"] >= 400, r
assert r["width"] * r["height"] < 1920 * 1080 // 4, r
px = subprocess.check_output(["python3", "/rig/pixel.py", "/rig/w1.png", str(1250 - r["x"]), str(350 - r["y"])]).decode().split()
assert px == [str(r["width"]), str(r["height"]), "993366"], px
open("/root/w1.txt", "w").write(f'{r["width"]}x{r["height"]} at {r["x"]},{r["y"]} of 1920x1080 after {w["waited_ms"]} ms, colour {px[2]}')
PY
wait $patch

echo "== windows (EWMH list, focus, stacking)"
W windows list --agent tester > /root/wins.json
set -- $(python3 /rig/win.py - - < /root/wins.json)
[ "$1" = 2 ] && [ "$2" = 1 ] && [ "$3 $4" = "T1 T2" ] && ok "windows list: T1, T2, exactly one focused (panel and desktop left out)" || bad "windows list: $(cat /root/wins.json)"
[ "$(python3 /rig/win.py T1 bounds < /root/wins.json)" = "$(sh /rig/geom.sh $T1)" ] && [ "$(python3 /rig/win.py T2 bounds < /root/wins.json)" = "$(sh /rig/geom.sh $T2)" ] \
  && ok "geometry matches the xfwm4 frame window as xwininfo measures it ($(python3 /rig/win.py T1 bounds < /root/wins.json) / $(python3 /rig/win.py T2 bounds < /root/wins.json))" || bad "geometry: ours $(python3 /rig/win.py T1 bounds < /root/wins.json) / $(python3 /rig/win.py T2 bounds < /root/wins.json), xwininfo $(sh /rig/geom.sh $T1) / $(sh /rig/geom.sh $T2)"
APP=$(python3 /rig/win.py T1 app_id < /root/wins.json); echo "terminal app id: $APP"
[ "$APP" = xfce4-terminal ] && ok "app id from WM_CLASS: $APP" || bad "app id: $APP"
[ "$(python3 /rig/win.py T2 focused < /root/wins.json)" = True ] && ok "T2 (clicked last) is the focused one" || bad "focus: $(cat /root/wins.json)"
printf '%s' "to focused T2" | W keyboard type --agent tester --window "$T2" --stdin >/dev/null; sleep 0.5
[ "$(cat /root/t2.txt)" = "into T2to focused T2" ] && ok "type --window <focused> delivered" || bad "T2: $(cat /root/t2.txt)"
before=$(cat /root/t1.txt)
set +e; printf '%s' "MUST NOT APPEAR" | W keyboard type --agent tester --window "$T1" --stdin >/root/stale.out 2>&1; rc=$?; set -e
sleep 0.5
[ $rc != 0 ] && grep -q target_stale /root/stale.out && [ "$(cat /root/t1.txt)" = "$before" ] && ! grep -q "MUST NOT" /root/t2.txt \
  && ok "type --window <unfocused> refused: $(grep -o 'focus moved[^"]*' /root/stale.out | head -1)" || bad "unfocused type rc=$rc $(cat /root/stale.out)"
set -- $(python3 /rig/win.py T1 bounds < /root/wins.json); t1x=$1 t1y=$2 t1w=$3 t1h=$4
set -- $(python3 /rig/win.py T2 bounds < /root/wins.json); t2x=$1 t2y=$2 t2w=$3 t2h=$4
W mouse click --agent tester --window "$T1" --x 15 --y $(( t1h / 2 )) >/root/click1.out 2>&1 && sleep 0.3 && [ "$(active)" = T1 ] \
  && ok "click --window T1 on its visible strip focused T1" || bad "click T1: $(cat /root/click1.out)"
# T1 is raised now, so it covers T2 where they overlap; aim at T2 inside that overlap.
ox=$(( (t2x > t1x ? t2x : t1x) )); oy=$(( (t2y > t1y ? t2y : t1y) ))
ex=$(( (t2x + t2w < t1x + t1w ? t2x + t2w : t1x + t1w) )); ey=$(( (t2y + t2h < t1y + t1h ? t2y + t2h : t1y + t1h) ))
cx=$(( (ox + ex) / 2 - t2x )); cy=$(( (oy + ey) / 2 - t2y ))
echo "overlap ($ox,$oy)-($ex,$ey); T2-relative target ($cx,$cy)"
set +e; W mouse click --agent tester --window "$T2" --x $cx --y $cy >/root/covered.out 2>&1; rc=$?; set -e
sleep 0.3
[ $rc != 0 ] && grep -q target_stale /root/covered.out && grep -q covered /root/covered.out && [ "$(active)" = T1 ] \
  && ok "click on the covered part of T2 refused: $(grep -o 'target is covered[^"]*' /root/covered.out | head -1)" || bad "covered click rc=$rc $(cat /root/covered.out)"
# Minimized: no box, covers nothing, and the window under it is the one at that point.
W windows minimize --agent tester --window "$T1" >/root/min.out 2>&1 || cat /root/min.out
until_ '! xprop -id $T1 _NET_WM_STATE | grep -q "window state: Normal" && xprop -id $T1 _NET_WM_STATE | grep -q HIDDEN' 25 || true
W windows list --agent tester > /root/wins-min.json
[ -z "$(python3 /rig/win.py T1 bounds < /root/wins-min.json)" ] && [ -n "$(python3 /rig/win.py T1 id < /root/wins-min.json)" ] && ok "windows minimize: T1 listed without an on-screen box" || bad "minimized: $(cat /root/min.out) $(cat /root/wins-min.json)"
W mouse click --agent tester --window "$T2" --x $cx --y $cy >/root/uncovered.out 2>&1 && ok "the same point of T2 is clickable once T1 is minimized" || bad "uncovered click: $(cat /root/uncovered.out)"
W windows focus --agent tester --window "$T1" >/root/focus.out 2>&1 || cat /root/focus.out
until_ '[ "$(active)" = T1 ]' 25 && ok "windows focus brought T1 back and focused it" || bad "windows focus: $(active) $(cat /root/focus.out)"
printf '%s' "x11 T1" | W keyboard type --agent tester --window "$T1" --stdin >/dev/null; sleep 0.5
[ "$(tail -c 6 /root/t1.txt)" = "x11 T1" ] && ok "type --window T1 after focusing it" || bad "T1: $(tail -c 40 /root/t1.txt)"

echo "== restricted agent (app grant enforced against WM_CLASS)"
w3bs-desktop agents add r --preset restricted --app "$APP" >/dev/null
setsid xterm -class RigOther -T T3 -geometry 60x12+1100+600 -e sh -c 'stty -icanon -echo; exec cat > /root/t3.txt' >$L/xterm3.log 2>&1 &
until_ 'xdotool search --name "^T3$" >/dev/null 2>&1' 50 || true
sleep 1
W windows list --agent tester > /root/wins3.json
T3=$(python3 /rig/win.py T3 id < /root/wins3.json); A3=$(python3 /rig/win.py T3 app_id < /root/wins3.json); echo "T3 app id: $A3"
W windows list --agent r > /root/winsr.json
[ -n "$T3" ] && [ "$(python3 /rig/win.py - - < /root/winsr.json | cut -d' ' -f1)" = 2 ] && [ -z "$(python3 /rig/win.py T3 id < /root/winsr.json)" ] \
  && ok "restricted agent sees only the granted app's 2 windows" || bad "restricted list: $(cat /root/winsr.json)"
set +e; printf '%s' "NOPE" | W keyboard type --agent r --window "$T3" --stdin >/root/r3.out 2>&1; rc=$?; set -e
sleep 0.3
[ $rc = 4 ] && grep -q "not in this agent's application grant" /root/r3.out && [ ! -s /root/t3.txt ] && ok "restricted type into another app denied" || bad "restricted T3 rc=$rc $(cat /root/r3.out)"
set -- $(python3 /rig/win.py T3 bounds < /root/wins3.json)
set +e; W mouse click --agent r --x $(( $1 + $3 / 2 )) --y $(( $2 + $4 / 2 )) >/root/r3c.out 2>&1; rc=$?; set -e
[ $rc = 4 ] && grep -q "$A3 is not in this agent's application grant" /root/r3c.out && ok "restricted click on another app's window denied" || bad "restricted click rc=$rc $(cat /root/r3c.out)"
W mouse click --agent r --window "$T1" --x 15 --y $(( t1h / 2 )) >/dev/null; sleep 0.3
printf '%s' " restricted ok" | W keyboard type --agent r --window "$T1" --stdin >/root/r1.out 2>&1; sleep 0.5
[ "$(tail -c 14 /root/t1.txt)" = " restricted ok" ] && ok "restricted agent typed into the granted terminal" || bad "restricted T1: $(cat /root/r1.out) / $(tail -c 40 /root/t1.txt)"
# xterm is a plain Xlib client (the terminals above are GTK): borrowed keycodes reach it too.
W mouse click --agent tester --window "$T3" --x 40 --y 40 >/dev/null; sleep 0.3
type_ "xterm: héllo €"; sleep 0.5
[ "$(cat /root/t3.txt)" = "xterm: héllo €" ] && ok "an Xlib client (xterm) got non-ASCII text exactly" || bad "xterm: $(od -c /root/t3.txt | head -3)"
pkill -x xterm || true; sleep 0.5

echo "== frame stream (DAMAGE)"
W mouse click --agent tester --x $x1 --y $y1 >/dev/null; sleep 0.5      # T1 (approved app) in front
printf '%s' "Type a note into the rig terminal" > /root/goal.txt
rec() { w3bs-desktop --json training status | python3 -c 'import json,sys; r=json.load(sys.stdin)["recording"]; print(r["'"$1"'"])'; }
tstate() { w3bs-desktop --json training status | python3 -c 'import json,sys; print(json.load(sys.stdin)["state"])'; }
# Starting a recording is the person's act: the broker wants a terminal of their own, so a pty.
python3 -c 'import pty, sys; pty.spawn(sys.argv[1:])' w3bs-desktop --json training teach --goal-file /root/goal.txt --app "$APP" </dev/null >/root/teach.out 2>&1 || true
if [ "$(tstate)" = recording ]; then
  sleep 2
  cap=$(rec capture); f0=$(rec frames)
  [ "$cap" = screencast ] && [ "$f0" -ge 1 ] && ok "a recording reads frames from the DAMAGE stream, not screenshots ($f0 frame(s))" || bad "capture=$cap frames=$f0 $(tail -3 $L/daemon.log)"
  sleep 3; f1=$(rec frames)
  [ "$f1" = "$f0" ] && ok "idle approved window: no new frames in 3 s ($f1)" || bad "idle window kept adding frames: $f0 -> $f1"
  # The terminals do not echo what is typed, so nothing typed changes a pixel. Text written to
  # T1's own pty does: the application draws, damage is reported, the sequence number moves.
  for pid in $(pgrep -x cat); do
    [ "$(readlink /proc/$pid/fd/1)" = /root/t1.txt ] && printf 'the application draws this\r\nand this\r\nand this\r\n' > "$(readlink /proc/$pid/fd/0)"
  done
  sleep 2
  f2=$(rec frames)
  [ "$f2" -gt "$f1" ] && ok "new pixels in the approved window -> new frames ($f1 -> $f2)" || bad "frames did not advance: $f1 -> $f2"
  w3bs-desktop training discard >/dev/null 2>&1 || true
else
  bad "could not start a recording: $(cat /root/teach.out)"
fi

echo "== disable during a long type"
until_ '[ "$(state)" = enabled ]' 10 || { echo enable > /root/ctl.fifo; until_ '[ "$(state)" = enabled ]' 50 || true; }
W mouse click --agent tester --x $x1 --y $y1 >/dev/null; sleep 0.3
: > /root/t1.txt
# 4000 characters cycling through 64 that are not on the layout: every 32-character chunk needs
# borrowed keycodes rebound, which takes a settle pause, so this types for many seconds on any
# machine and a stop always lands mid-way.
python3 -c 'print("".join(chr(0x4e00 + i % 64) for i in range(4000)), end="")' > /root/long.txt
typed() { python3 -c 'print(len(open("/root/t1.txt", encoding="utf-8", errors="ignore").read().replace("\0", "")))'; }
( W keyboard type --agent tester --stdin < /root/long.txt > /root/long.out 2>&1 || true ) &
tpid=$!
sleep 1.5
W disable > /root/disable.json
wait $tpid; sleep 1
n=$(typed)
[ "$n" -gt 0 ] && [ "$n" -lt 4000 ] && ok "typing stopped at $n/4000 chars" || bad "typed $n of 4000 chars"
grep -q '"tasks_cancelled": 1' /root/disable.json && ok "daemon cancelled the task" || bad "disable: $(cat /root/disable.json)"
grep -q '"cancelled"' /root/long.out && ok "type call reported cancelled" || bad "type: $(cat /root/long.out)"
set +e; printf hi | W keyboard type --agent tester --stdin >/root/after.out 2>&1; rc=$?; set -e
[ $rc = 4 ] && grep -q disabled /root/after.out && ok "input after disable: exit 4 disabled" || bad "after disable rc=$rc $(cat /root/after.out)"
xmodmap -pke > /root/keymap-after.txt
cmp -s /root/keymap-before.txt /root/keymap-after.txt && ok "disable gave every borrowed keycode back (xmodmap -pke is as before)" || bad "keymap changed: $(diff /root/keymap-before.txt /root/keymap-after.txt | head -6)"
set +e; xdotool key super+alt+Escape; sleep 0.5; set -e
[ "$(state)" = disabled ] && ok "the emergency shortcut is not grabbed while disabled" || bad "state: $(state)"

echo "== the person takes over"
enable() { echo enable > /root/ctl.fifo; until_ '[ "$(state)" = enabled ]' 50; }
enable || bad "could not re-enable: $(state)"
W mouse click --agent tester --x $x1 --y $y1 >/dev/null; sleep 0.3
: > /root/t1.txt
( W keyboard type --agent tester --stdin < /root/long.txt > /root/long2.out 2>&1 || true ) &
tpid=$!
sleep 1.5
xdotool mousemove 60 700       # XWarpPointer: the pointer leaves where the agent put it
wait $tpid; sleep 1
n=$(typed)
[ "$n" -gt 0 ] && [ "$n" -lt 4000 ] && [ "$(state)" = disabled ] && reason | grep -q "human takeover" && ok "pointer moved by someone else mid-type -> stopped at $n/4000, disabled: $(reason)" || bad "takeover: typed $n, state $(state), $(reason)"
enable || bad "could not re-enable: $(state)"
W mouse click --agent tester --x $x1 --y $y1 >/dev/null; sleep 0.3
: > /root/t1.txt
( W keyboard type --agent tester --stdin < /root/long.txt > /root/long3.out 2>&1 || true ) &
tpid=$!
sleep 1.5
KBD=$(xinput list --id-only "Xvfb keyboard")
python3 /rig/devkey.py "$KBD" 50       # Shift, from the server's own keyboard device, not XTEST
wait $tpid; sleep 1
n=$(typed)
[ "$n" -gt 0 ] && [ "$n" -lt 4000 ] && [ "$(state)" = disabled ] && reason | grep -q "human takeover" && [ "$(cursor)" = "$x1,$y1" ] \
  && ok "a key pressed on the keyboard device (id $KBD, raw event, pointer untouched) mid-type -> stopped at $n/4000, disabled: $(reason)" || bad "keyboard takeover: typed $n, state $(state), $(reason), pointer $(cursor)"
enable || bad "could not re-enable: $(state)"
W mouse move --agent tester --x 800 --y 500 >/dev/null
xdotool mousemove 900 600; python3 /rig/devkey.py "$KBD" 50; sleep 0.5
[ "$(state)" = enabled ] && ok "the person using pointer and keyboard while no agent is working is not a takeover" || bad "idle pointer move disabled access: $(reason)"

echo "== emergency stop"
E0=$(cat /root/w3bs/state/audit/* | grep -c '"reason":"emergency stop"' || true)
xdotool key super+alt+Escape
until_ '[ "$(state)" = disabled ]' 25 && [ "$(cat /root/w3bs/state/audit/* | grep -c '"reason":"emergency stop"')" -gt "$E0" ] \
  && ok "Super+Alt+Escape (passive XGrabKey on the root window) -> disabled, audited as emergency stop" || bad "emergency: $(state) $(reason)"

echo "== interlock: authentication prompt"
enable || bad "could not re-enable: $(state)"
W mouse click --agent tester --x $x1 --y $y1 >/dev/null; sleep 0.3
setsid xterm -class polkit-gnome-authentication-agent-1 -T "Authentication Required" -geometry 50x8+1200+700 -e sleep 120 >$L/xterm-pk.log 2>&1 &
until_ 'xdotool search --name "^Authentication Required$" >/dev/null 2>&1' 50 || true
sleep 0.5
mark1=$(wc -c < /root/t1.txt)
set +e; printf '%s' "POLKIT" | W keyboard type --agent tester --stdin >/root/pk.out 2>&1; rc=$?
W mouse click --agent tester --x 960 --y 540 >/root/pkc.out 2>&1; rc2=$?; set -e
[ $rc != 0 ] && [ $rc2 != 0 ] && grep -q -i "authentication" /root/pk.out && grep -q -i "authentication" /root/pkc.out && [ "$(wc -c < /root/t1.txt)" = "$mark1" ] && [ "$(state)" = enabled ] \
  && ok "polkit-agent window up: type and click refused ($(grep -o 'input paused: [^;"]*' /root/pk.out | head -1)), broker stays enabled" || bad "polkit interlock rc=$rc/$rc2 $(cat /root/pk.out) state=$(state)"
pkill -x xterm || true
until_ '! xdotool search --name "^Authentication Required$" >/dev/null 2>&1' 25 || true
W mouse click --agent tester --x $x1 --y $y1 >/dev/null; sleep 0.3
printf '%s' " after polkit" | W keyboard type --agent tester --stdin >/dev/null 2>&1 || true; sleep 0.5
[ "$(tail -c 13 /root/t1.txt)" = " after polkit" ] && ok "prompt gone -> input flows again" || bad "after polkit: $(tail -c 30 /root/t1.txt)"

echo "== interlock: a screen locker's window"
python3 /rig/patch.py i3lock 0 0 1920 1080 101010 4 &
patch=$!
sleep 1
mark1=$(wc -c < /root/t1.txt)
set +e; printf '%s' "LOCKED" | W keyboard type --agent tester --stdin >/root/lkw.out 2>&1; rc=$?; set -e
[ $rc != 0 ] && grep -q "session is locked (i3lock)" /root/lkw.out && [ "$(wc -c < /root/t1.txt)" = "$mark1" ] \
  && ok "a locker's override-redirect window is up: input refused ($(grep -o 'the session is locked[^"]*' /root/lkw.out | head -1))" || bad "locker window rc=$rc $(cat /root/lkw.out)"
wait $patch

echo "== lock: xfce4-screensaver"
[ "$(state)" = enabled ] || enable || true
pgrep -f '^xfce4-screensaver' >/dev/null || { setsid xfce4-screensaver >$L/screensaver.log 2>&1 & sleep 2; }
xfce4-screensaver-command --lock >/root/lock.out 2>&1 || echo "lock: $(cat /root/lock.out)"
if until_ '[ "$(state)" = disabled ]' 50; then
  ok "xfce4-screensaver locked (org.xfce.ScreenSaver ActiveChanged) -> broker disabled: $(reason)"
  set +e; printf '%s' "LOCKED" | W keyboard type --agent tester --stdin >/root/lk.out 2>&1; rc=$?; set -e
  [ $rc = 4 ] && ok "input while locked: exit 4 ($(grep -o '"code": *"[a-z_]*"' /root/lk.out | head -1))" || bad "while locked rc=$rc $(cat /root/lk.out)"
else
  bad "lock: state $(state); xfce4-screensaver-command: $(cat /root/lock.out); $(xfce4-screensaver-command --query 2>&1 | tr '\n' ' ')"
fi

echo "== $pass passed, $fail failed"
[ $fail = 0 ]
EOF

docker exec "$NAME" sh /rig/inner.sh
