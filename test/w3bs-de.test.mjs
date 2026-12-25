// W3BS DE: a click must do something. Runs the real scripts with a stand-in fuzzel, in the bare
// environment greetd's automatic login gives a session (no LANG).
import { test, expect, beforeAll, afterAll } from 'bun:test';
import { chmodSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const root = join(import.meta.dir, '..');
let dir;
const stub = (name, body) => { const f = join(dir, 'bin', name); writeFileSync(f, `#!/bin/sh\n${body}\n`); chmodSync(f, 0o755); };
const run = (args, env = {}) => {
  const r = Bun.spawnSync(['sh', join(dir, 'share/bin/w3bs-de'), ...args], {
    env: { PATH: `${dir}/bin:/usr/bin:/bin`, HOME: dir, XDG_RUNTIME_DIR: join(dir, 'run'), T: dir, ...env }, stdin: 'ignore', stdout: 'pipe', stderr: 'pipe' });
  return { code: r.exitCode, out: r.stdout.toString() + r.stderr.toString() };
};
const read = (f) => existsSync(join(dir, f)) ? readFileSync(join(dir, f), 'utf8') : '';

beforeAll(() => {
  dir = mkdtempSync(join(tmpdir(), 'w3bs-de-'));
  for (const d of ['bin', 'run', '.local/share']) mkdirSync(join(dir, d), { recursive: true });
  cpSync(join(root, 'de/share'), join(dir, 'share'), { recursive: true });
  mkdirSync(join(dir, '.local/share'), { recursive: true });
  cpSync(join(dir, 'share'), join(dir, '.local/share/w3bs-de'), { recursive: true });
  // Never touch the menus of the person running the tests.
  stub('pkill', 'exit 1'); stub('pgrep', 'exit 1'); stub('sleep', 'exit 0');
  stub('notify-send', 'echo "$*" >> "$T/notes"');
  // What fuzzel 1.12 does: a prompt it cannot decode in this locale is an error, and no window.
  stub('fuzzel', `echo "$LANG|$*" >> "$T/calls"
case "\${LC_ALL:-\${LC_CTYPE:-\${LANG:-}}}" in *UTF-8*|*utf8*) ;; *) echo "invalid prompt" >&2; exit 1 ;; esac
if [ -n "$BUSY" ] && [ "$(wc -l < "$T/calls")" -le "$BUSY" ]; then echo "err: failed to acquire lock: fuzzel already running?" >&2; exit 1; fi
[ -n "$BROKEN" ] && { echo "err: no compositor" >&2; exit 1; }
cat > "$T/menu"; exit 2`);
  stub('iwctl', `case "$*" in
"device list") printf '  wlan0  e4:0d:36:79:d1:69  on  phy0  station\\n' ;;
"station wlan0 show") printf '  Connected network     My Net Guest   \\n' ;;
"station wlan0 get-networks") printf '\\n Available\\n---\\n Network\\n---\\n  > My Net Guest    open    ****\\n    My Net    psk    ***\\n' ;;
esac`);
});
afterAll(() => rmSync(dir, { recursive: true, force: true }));
const reset = () => { for (const f of ['calls', 'menu', 'notes']) rmSync(join(dir, f), { force: true }); };

for (const LANG of [undefined, 'C']) test(`Settings and its pages open with LANG=${LANG}`, () => {
  for (const page of [[], ['wifi'], ['power'], ['time'], ['trackpad']]) {
    if (page[0] === 'time' && !Bun.which('timedatectl')) continue;
    reset();
    const r = run(['settings', ...page], LANG ? { LANG } : {});
    expect(r.code).toBe(0);
    expect(read('calls')).toMatch(/^[^|]*UTF-8\|/i);
    expect(read('menu').length).toBeGreaterThan(10);
    expect(read('notes')).toBe('');
  }
});

test('the Wi-Fi page lists the networks', () => {
  reset(); run(['settings', 'wifi']);
  expect(read('menu')).toContain('Connected to: My Net Guest\n');
  expect(read('menu')).toContain('My Net   (password)\n');
});

test('a menu waits for the one before it to close', () => {
  reset(); run(['settings'], { BUSY: '3' });
  expect(read('calls').trim().split('\n').length).toBe(4);
  expect(read('menu')).toContain('Wi-Fi');
});

test('a menu that cannot open says why', () => {
  reset(); run(['settings'], { BROKEN: '1' });
  expect(read('notes')).toContain('no compositor');
});

test('screen off uses the Lua dispatch, then the old words', () => {
  stub('hyprctl', `echo "$2 $3" >> "$T/calls"; case "$2" in hl.*) echo error ;; *) echo ok ;; esac`);
  reset(); expect(run(['screen', 'off']).code).toBe(0);
  expect(read('calls')).toBe('hl.dsp.dpms({ action = "off" }) \ndpms off\n');
  stub('hyprctl', 'echo error: nope'); expect(run(['screen', 'off']).code).toBe(1);
});

test('every item in the bar answers a left and a right click, with a command that exists', () => {
  const bar = JSON.parse(readFileSync(join(root, 'de/share/default/waybar/config.jsonc'), 'utf8').replace(/^\s*\/\/.*$/gm, ''));
  const sub = readFileSync(join(root, 'de/share/bin/w3bs-de'), 'utf8'), set = readFileSync(join(root, 'de/share/bin/w3bs-de-settings'), 'utf8');
  const own = ['tray', 'hyprland/window', 'hyprland/workspaces'];
  for (const m of [...bar['modules-left'], ...bar['modules-center'], ...bar['modules-right']]) {
    if (own.includes(m)) continue;
    for (const k of ['on-click', 'on-click-right']) {
      expect([m, k, typeof bar[m][k]]).toEqual([m, k, 'string']);
      const [cmd, a, b] = bar[m][k].split(' ');
      if (cmd !== 'w3bs-de') continue;
      expect(sub).toMatch(new RegExp(`^  ${a}\\)`, 'm'));
      if (b) expect(set).toMatch(new RegExp(`^  ${b}\\)`, 'm'));
    }
  }
});
