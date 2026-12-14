// w3bs.org/fleet: the signed-in fleet page, the account API it and `w3bs fleet ls/run/rm`
// use (session or a `w3bs login` bearer), the agent API (`fm_` machine keys), and the screen
// viewer /fleet/<id>/screen with its WebSocket relay (src/fleet-screen.mjs).
// The "SSH access checks" section is @profullstack/fleetbar, mounted as published (the same
// panel threatcrush.com/fleet mounts): <fleet-bar> talks to /api/fleetbar, which proxies to
// the user's crawlproof Fleet project with the w3bs partner token (CRAWLPROOF_UPTIME_TOKEN).
import express from 'express';
import { createHash } from 'node:crypto';
import { dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { fleetbarExpress } from '@profullstack/fleetbar/server';
import { STYLES as FLEETBAR_STYLES } from '@profullstack/fleetbar/element';
import { W3bsError } from './core.mjs';
import { placeholderEmail } from './accounts.mjs';
import { ACTIONS, FLEET_LIMITS, HISTORY, PERMISSIONS, SCREEN_MODES } from './fleet.mjs';
import { createScreenRelay } from './fleet-screen.mjs';
import { createRunStream } from './fleet-stream.mjs';
import { bearerOf } from './auth-routes.mjs';
import { escapeHtml as e } from './site.mjs';

const fleetbarDist = dirname(
  fileURLToPath(import.meta.resolve('@profullstack/fleetbar/dist/fleetbar.js')),
);
const cspHash = (text) => `'sha256-${createHash('sha256').update(text).digest('base64')}'`;
// <fleet-bar> writes its stylesheet as a <style> in its shadow root and one inline style
// attribute. The site CSP is style-src 'self', so /fleet allows exactly those two by hash.
export const FLEETBAR_STYLE_SRC = `'self' ${cspHash(FLEETBAR_STYLES)} 'unsafe-hashes' ${cspHash('gap: var(--fleetbar-gap)')}`;

export function mountFleet(app, { store, origin, helpers, fleetbar = {} }) {
  const { accountUser, currentUser, page, onMainHost } = helpers;
  const mainHost = new URL(origin).hostname;
  // The panel acts as the signed-in person on their crawlproof account, so only a browser
  // session on the main host counts: any bearer (even `w3bs login`'s) gets 401 here.
  // w3bs.org proves every address: an account exists only once its emailed link was opened
  // (accounts.consumeLink), and the address cannot be changed afterwards.
  // An account CoinPay created has no confirmed address until its owner adds one
  // (accounts.startEmailAdd), so user.emailVerified is false for it.
  const emailVerified =
    fleetbar.emailVerified ?? ((user) => Boolean(user.email) && user.emailVerified);
  app.use(
    fleetbarExpress({
      token: fleetbar.token ?? (() => process.env.CRAWLPROOF_UPTIME_TOKEN),
      crawlproofUrl:
        fleetbar.crawlproofUrl ?? process.env.CRAWLPROOF_URL ?? 'https://crawlproof.com',
      ...(fleetbar.fetch ? { fetch: fleetbar.fetch } : {}),
      getUser: async (_request, { req }) => {
        if (bearerOf(req) || req.hostname !== mainHost) return null;
        const user = await currentUser(req);
        if (!user) return null;
        // With CoinPay linked, the panel also gets the CoinPay sub (fleetbar >= 0.2.0
        // forwards it to crawlproof as X-Fleet-User-CoinPay-Sub).
        const coinpayId = await helpers.accounts.coinpayIdentity(user.id);
        return {
          email: user.email ?? placeholderEmail(user.id),
          emailVerified: emailVerified(user) === true,
          ...(coinpayId ? { coinpaySub: coinpayId.sub } : {}),
        };
      },
    }),
  );
  app.use(
    '/vendor/fleetbar',
    express.static(fleetbarDist, { maxAge: '1h', index: false, fallthrough: false }),
  );
  const fleet = store.fleet;
  const screen = createScreenRelay({ fleet, origin, currentUser });
  const withScreen = (machines) =>
    machines.map((m) => ({ ...m, screen_listening: screen.listening(m.id) }));
  const owner = async (req) => {
    const user = await accountUser(req);
    if (!user) throw new W3bsError('SIGNED_OUT', 'Sign in first (w3bs login).', 401);
    return user;
  };
  const agentKey = (req) => {
    const key = bearerOf(req);
    if (!key?.startsWith('fm_')) throw new W3bsError('UNKNOWN_MACHINE', 'Agent key required.', 401);
    return key;
  };

  // Agent API: called by `w3bs fleet join` and `w3bs fleet agent` on the machine.
  app.post('/api/fleet/join', async (req, res) => res.json(await fleet.join(req.body ?? {})));
  app.post('/api/fleet/heartbeat', async (req, res) =>
    res.json(await fleet.heartbeat(agentKey(req), req.body?.info)),
  );
  app.post('/api/fleet/actions/:id/result', async (req, res) => {
    const result = await fleet.actionResult(agentKey(req), req.params.id, req.body ?? {});
    fleet.forgetCancel(req.params.id);
    res.json(result);
  });
  // Live output (w3bs 0.1.26+ agents): stdout/stderr batches while an action runs. The answer
  // tells the agent to stop when the owner cancelled (or the action is no longer running).
  const live = createRunStream(fleet);
  app.post('/api/fleet/actions/:id/output', async (req, res) => {
    const key = agentKey(req);
    const target = await fleet.streamTarget(key, req.params.id);
    if (!target) return res.json({ cancel: true, reason: 'not running' });
    live.push(target, req.body?.chunks);
    res.json({ cancel: fleet.isCancelled(target.action_id) });
  });
  // An agent waiting for work: answers at once when something is queued for it, else after
  // up to 25 s, so a new command starts in about a second instead of at the next report.
  app.get('/api/fleet/wait', async (req, res) => {
    const machine = await fleet.machineByKey(agentKey(req));
    if (!machine) throw new W3bsError('UNKNOWN_MACHINE', 'This machine is not in a fleet.', 401);
    const ms = Math.min(Math.max(Number(req.query.seconds) || 25, 1), 25) * 1000;
    res.json({ queued: await live.wait(machine.id, ms) });
  });
  app.post('/api/fleet/leave', async (req, res) => {
    const machine = await fleet.machineByKey(agentKey(req));
    if (machine) screen.drop(machine.id);
    res.json(await fleet.leave(agentKey(req)));
  });

  // Owner API.
  const overview = async (userId) => {
    const view = await fleet.overview(userId);
    return { ...view, machines: withScreen(view.machines) };
  };
  // Enrolled machines, each with its inventory device (or null). `w3bs fleet ls` reads this.
  app.get('/api/fleet/machines', async (req, res) =>
    res.json((await overview((await owner(req)).id)).machines),
  );
  // The whole fleet: machines, inventory devices without an agent, and the monthly cost.
  app.get('/api/fleet', async (req, res) => res.json(await overview((await owner(req)).id)));
  // The account's OpenDevice inventory, whole, so `fleet list <url>` can read it back.
  app.get('/api/fleet/inventory', async (req, res) => {
    const stored = await fleet.inventory((await owner(req)).id);
    if (!stored)
      throw new W3bsError(
        'NO_INVENTORY',
        'No inventory yet. Import one: w3bs fleet inventory import opendevice.json',
        404,
      );
    res.set('Last-Modified', new Date(stored.updated_at).toUTCString()).json(stored.document);
  });
  app.put('/api/fleet/inventory', async (req, res) => {
    const user = await owner(req);
    const saved = await fleet.setInventory(user.id, req.body);
    res.json({ ...saved, summary: (await fleet.overview(user.id)).summary });
  });
  app.delete('/api/fleet/inventory', async (req, res) =>
    res.json(await fleet.deleteInventory((await owner(req)).id)),
  );
  app.post('/api/fleet/tokens', async (req, res) => {
    const user = await owner(req);
    const { token, expiresAt } = await fleet.createToken(user.id, {
      name: req.body?.name,
      allowActions: req.body?.allowActions === true,
    });
    const api = origin === 'https://w3bs.org' ? '' : ` --api ${origin}`;
    const share = SCREEN_MODES.includes(req.body?.screen) ? ` --screen ${req.body.screen}` : '';
    // The machine's own opt-in to Run commands; the owner still grants it per machine here.
    const exec = req.body?.allowExec === true ? ' --allow-exec' : '';
    res.json({
      token,
      expiresAt,
      command: `curl -fsSL ${origin}/install.sh | W3BS_YES=1 sh && ~/.local/bin/w3bs fleet join ${token}${share}${exec}${api}`,
    });
  });
  // A browser session is the web page; a bearer is `w3bs login` (the CLI or a script).
  const via = (req) => (bearerOf(req) ? 'cli' : 'web');
  app.post('/api/fleet/machines/:id/actions', async (req, res) =>
    res.json(
      await fleet.queueAction((await owner(req)).id, req.params.id, req.body?.action, {
        command: req.body?.command,
        timeoutSec: req.body?.timeoutSec,
        via: via(req),
      }),
    ),
  );
  // Run commands: one shell command on many machines. Machines without the Run commands
  // permission (or the agent's local opt-in) are listed as skipped with the reason.
  app.post('/api/fleet/runs', async (req, res) =>
    res.json(
      await fleet.createRun((await owner(req)).id, {
        command: req.body?.command,
        timeoutSec: req.body?.timeoutSec,
        machineIds: req.body?.machineIds,
        via: via(req),
      }),
    ),
  );
  app.get('/api/fleet/runs', async (req, res) =>
    res.json(await fleet.runs((await owner(req)).id, { limit: req.query.limit })),
  );
  app.get('/api/fleet/runs/:id', async (req, res) =>
    res.json(await fleet.run((await owner(req)).id, req.params.id)),
  );
  // Follow a run live: Server-Sent Events (see src/fleet-stream.mjs).
  app.get('/api/fleet/runs/:id/stream', async (req, res) =>
    live.subscribe(req, res, (await owner(req)).id, req.params.id),
  );
  app.post('/api/fleet/runs/:id/cancel', async (req, res) =>
    res.json(await fleet.cancelRun((await owner(req)).id, req.params.id)),
  );
  // The DiskPush cleaner on one machine: a report (read-only), or a clean of exactly the
  // safe items of the latest report. Both are runs, so they stream live and are audited.
  app.get('/api/fleet/machines/:id/clean', async (req, res) =>
    res.json(await fleet.cleanState((await owner(req)).id, req.params.id)),
  );
  app.post('/api/fleet/machines/:id/clean', async (req, res) => {
    const user = await owner(req);
    // report: read-only; apply: the latest report's safe items; run: `diskpush clean run --apply`.
    const mode = ['apply', 'run'].includes(req.body?.mode) ? req.body.mode : 'report';
    const ids = mode === 'apply' ? await fleet.safeIds(user.id, req.params.id) : undefined;
    const run = await fleet.createRun(user.id, {
      kind: { apply: 'clean-apply', run: 'clean-run', report: 'clean-report' }[mode],
      ids,
      machineIds: [String(req.params.id)],
      via: via(req),
    });
    const [result] = run.results;
    if (result.status === 'skipped')
      throw new W3bsError(
        result.code ?? 'ACTIONS_OFF',
        result.reason,
        result.code === 'NOT_FOUND' ? 404 : 409,
      );
    res.json(run);
  });
  app.patch('/api/fleet/machines/:id/permissions', async (req, res) => {
    const result = await fleet.setPermission(
      (await owner(req)).id,
      req.params.id,
      req.body?.permission,
      req.body?.enabled,
    );
    if (
      req.body?.enabled === false &&
      ['desktop.view', 'desktop.control'].includes(req.body?.permission)
    )
      screen.revokeSessions(req.params.id);
    res.json(result);
  });
  app.patch('/api/fleet/machines/:id', async (req, res) =>
    res.json(await fleet.rename((await owner(req)).id, req.params.id, req.body?.name)),
  );
  app.delete('/api/fleet/machines/:id', async (req, res) => {
    const result = await fleet.removeMachine((await owner(req)).id, req.params.id);
    screen.drop(req.params.id);
    res.json(result);
  });

  app.get('/fleet', onMainHost, async (req, res) => {
    const user = await currentUser(req);
    if (!user) return res.redirect(302, `/login?next=${encodeURIComponent('/fleet')}`);
    const view = await overview(user.id);
    res.set(
      'Content-Security-Policy',
      String(res.get('Content-Security-Policy')).replace(
        "style-src 'self'",
        `style-src ${FLEETBAR_STYLE_SRC}`,
      ),
    );
    page(res, {
      title: 'Fleet',
      active: '/fleet',
      scripts:
        '<script type="module" src="/assets/fleet.js"></script><script src="/vendor/fleetbar/fleetbar.js" defer></script>',
      content: `<section class="page-head compact fleet-page-head"><div class="eyebrow">W3BS FLEET</div><h1>Your <em>devices.</em></h1><p>Machines that ran <code>w3bs fleet join</code> for @${e(user.username)}, plus devices from your <a class="inline-link" href="https://logicsrc.com/docs/opendevice">OpenDevice</a> inventory. Free for up to ${FLEET_LIMITS.machines} machines (<a class="inline-link" href="/pricing">limits</a>).</p><div class="actions"><a class="button primary" href="#add">Add a device</a><a class="button" href="#run">Run a command</a><a class="button" href="/fleet/agents">AI agents <span aria-hidden="true">→</span></a></div></section><nav class="fleet-nav" aria-label="Fleet sections"><a href="#devices">Devices</a><a href="#run">Run</a><a href="#clean">Clean disk</a><a href="#add">Add</a><a href="#inventory">Inventory</a><a href="#ssh-checks">SSH checks</a><a href="#cli">CLI</a></nav><script type="application/json" id="fleet-data">${JSON.stringify({ ...view, actions: ACTIONS, history: HISTORY, permissions: PERMISSIONS }).replaceAll('<', '\\u003c')}</script><section class="fleet-section" id="devices" aria-labelledby="fleet-devices-title"><div class="fleet-section-head"><h2 id="fleet-devices-title">Devices</h2><span class="muted fleet-note">Joined machines report every ${FLEET_LIMITS.intervalSeconds} seconds.</span></div><div id="fleet-summary" class="fleet-summary" aria-live="polite"></div><div id="fleet-devices" class="fleet-devices"></div><div id="fleet-list" class="fleet-list" aria-live="polite"></div><details class="fleet-explain"><summary>How permissions work</summary><p>Every action from this page, the owner API, the CLI and the screen relay checks the same per-device grant. New tasks start denied; turn them on under <em>Permissions</em> on each machine. Desktop access also needs the machine’s local OS permission.</p><p>Run commands needs the Run commands permission here and a local opt-in on the machine itself (<code>w3bs fleet allow-exec on</code>). An interactive terminal shell, file access and Browser DevTools are listed for visibility, but this Fleet agent cannot run them yet.</p></details></section><section class="inspector-panel fleet-run fleet-section" id="run"><h2>Run a command</h2><p class="fleet-warning"><strong>Careful:</strong> runs <code>sh -c</code> on every machine you tick, as its agent user, with no confirmation. It cannot be undone.</p><details class="fleet-explain"><summary>How runs work</summary><p>Output streams here live while it runs; Cancel stops it on every machine. The command runs as that machine’s agent user (root if the agent runs as root). Only machines with the <em>Run commands</em> permission and the local opt-in (<code>w3bs fleet allow-exec on</code>) take part; the rest are listed as skipped. Up to ${FLEET_LIMITS.execTimeoutSeconds / 60} minutes per command; the last ${FLEET_LIMITS.execOutputKB} KB of stdout and stderr are kept. Every run is logged with who, when, the command and the targets.</p></details><form class="auth-form inline" data-form="fleet-run"><label class="input-label" for="fleet-run-command">Command</label><textarea id="fleet-run-command" name="command" rows="2" maxlength="${FLEET_LIMITS.execCommandBytes}" placeholder="uptime && df -h /" required spellcheck="false" autocomplete="off"></textarea><label class="input-label" for="fleet-run-timeout">Timeout <span class="muted">(seconds, 1 to ${FLEET_LIMITS.execTimeoutSeconds})</span></label><input id="fleet-run-timeout" name="timeoutSec" type="number" min="1" max="${FLEET_LIMITS.execTimeoutSeconds}" value="${FLEET_LIMITS.execDefaultTimeoutSeconds}"><fieldset class="fleet-run-targets"><legend>Machines</legend><label class="consent"><input type="checkbox" name="all" value="1"> All machines with the Run commands permission</label><div id="fleet-run-machines" class="fleet-run-machines"></div></fieldset><button class="button primary" type="submit">Run</button><p class="form-status" role="status" aria-live="polite"></p></form><div id="fleet-run-current" class="fleet-run-current" aria-live="polite"></div><details class="fleet-run-history"><summary>Recent runs</summary><div id="fleet-run-history"></div></details></section><section class="inspector-panel fleet-clean fleet-section" id="clean"><h2>Clean a disk</h2><p><strong>Clean disk</strong> runs <code>diskpush clean run --apply</code> on the machine: it finds and frees every eligible item in one step (caches, logs, old images, partial files, long-idle build output; never databases, backups or volumes). Or look first: <strong>Disk report</strong> only reads what fills the disk, and <strong>Free safe items</strong> removes exactly what that report marked safe.</p><details class="fleet-explain"><summary>What counts as safe</summary><p>Runs the <a class="inline-link" href="https://diskpush.com">DiskPush</a> cleaner on the machine (w3bs installs it if it is missing). Safe items are caches, rotated logs, old unused images and stale partial files; databases, backups, volumes, containers and anything that needs a person are only ever listed. Needs the machine’s <em>Clean the disk</em> permission and <code>w3bs fleet allow-exec on</code> on it. Every report and clean is logged under Recent runs.</p></details><form class="auth-form inline" data-form="fleet-clean"><label class="input-label" for="fleet-clean-machine">Machine</label><select id="fleet-clean-machine" name="machine"></select><div class="actions"><button class="button primary" type="submit" name="mode" value="run">Clean disk</button><button class="button" type="submit" name="mode" value="report">Disk report</button><button class="button" type="submit" name="mode" value="apply" disabled>Free safe items</button></div><p class="form-status" role="status" aria-live="polite"></p></form><div id="fleet-clean-state" class="fleet-clean-state" aria-live="polite"></div></section><section class="inspector-panel fleet-add fleet-section" id="add"><h2>Add a device</h2><p>Makes a one-time join command, valid for an hour. Run it on the server or desktop as the user the agent should run as.</p><form class="auth-form inline" data-form="fleet-token"><label class="input-label" for="fleet-name">Name <span class="muted">(optional, defaults to the hostname)</span></label><input id="fleet-name" name="name" maxlength="60" placeholder="dev2"><label class="consent"><input type="checkbox" name="allowActions" value="1"> Grant report, package update and desktop restart tasks at join. All other access stays off.</label><label class="consent"><input type="checkbox" name="allowExec" value="1"> Let this machine accept Run commands (adds <code>--allow-exec</code>, the machine’s own opt-in). You still grant the Run commands permission per machine here.</label><label class="input-label" for="fleet-screen">Screen <span class="muted">(screen sharing permission is also checked in Fleet; see <a class="inline-link" href="/docs/fleet-screen.md">screen sharing</a>)</span></label><select id="fleet-screen" name="screen"><option value="">Not shared</option><option value="view">View only</option><option value="control">View and control</option></select><button class="button primary" type="submit">Make join command</button><p class="form-status" role="status" aria-live="polite"></p></form><div class="fleet-command" hidden><p>Run this on the server:</p><pre class="instructions" id="fleet-command"></pre><button class="small-button" type="button" data-action="copy-command">Copy</button></div></section><section class="inspector-panel fleet-inventory fleet-section" id="inventory"><h2>Inventory</h2><p>An <a class="inline-link" href="https://logicsrc.com/docs/opendevice">OpenDevice</a> file lists every device you run, with or without an agent, and what it costs. Devices match joined machines by name or hostname, or by a <code>{"name": "w3bs", "id": "m_…"}</code> entry in their <code>agents</code>. Up to ${FLEET_LIMITS.inventoryDevices} devices, ${FLEET_LIMITS.inventoryKB} KB. A cost with no amount shows as unstated; nothing is guessed or converted.</p><form class="auth-form inline" data-form="fleet-inventory"><label class="input-label" for="fleet-inventory-file">opendevice.json</label><input id="fleet-inventory-file" name="file" type="file" accept=".json,application/json" required><button class="button primary" type="submit">Import inventory</button><p class="form-status" role="status" aria-live="polite"></p></form><p class="muted fleet-note" id="fleet-inventory-state"></p></section><section class="inspector-panel fleet-checks fleet-section" id="ssh-checks"><h2>SSH access checks</h2><p>Checks that run 24/7 on <a class="inline-link" href="https://crawlproof.com">crawlproof</a> and call or email you when one goes down: is each server still accepting your SSH key, plus HTTP, keyword, SSL and TCP checks. An SSH check never logs in and never needs a private key: crawlproof asks the server whether it would accept a public key from your <a class="inline-link" href="https://app.logicsrc.com/keyring">logicsrc keyring</a> and hangs up. These are the same checks threatcrush.com/fleet and your crawlproof Fleet project show.</p><fleet-bar endpoint="/api/fleetbar" theme="light"></fleet-bar></section><section class="inspector-panel fleet-section" id="cli"><h2>From the terminal</h2><pre class="instructions">w3bs login
w3bs fleet ls
w3bs fleet inventory import opendevice.json
w3bs fleet cost              # every device and the monthly total
w3bs fleet run &lt;name&gt; update
w3bs fleet run "uptime" --on all     # a shell command on every machine allowed to run commands
w3bs fleet run "make test" --on web1 -f   # follow the output live; Ctrl-C cancels
w3bs fleet runs                      # recent runs; w3bs fleet runs &lt;id&gt; for the output
w3bs fleet clean &lt;name&gt;            # what fills its disk; --apply frees the safe items
w3bs fleet clean &lt;name&gt; --run      # diskpush clean run --apply: free every safe item now
w3bs fleet allow-exec on             # on a machine: let Fleet run commands here
w3bs fleet rm &lt;name&gt;
w3bs fleet view &lt;name&gt;      # opens its screen here
w3bs fleet desktop start     # on a server: a Kubuntu desktop for AI agents, shared here
w3bs fleet run claude        # an AI agent, mirrored to /fleet/agents with one-tap answers
w3bs fleet claude on         # Claude Code permission prompts to your phone</pre></section>`,
    });
  });

  // The screen viewer. noVNC (public/novnc.js) talks RFB over /api/fleet/machines/<id>/screen.
  app.get('/fleet/:id/screen', onMainHost, async (req, res) => {
    const user = await currentUser(req);
    if (!user)
      return res.redirect(
        302,
        `/login?next=${encodeURIComponent(`/fleet/${req.params.id}/screen`)}`,
      );
    const machine = await fleet.ownedMachine(user.id, req.params.id).catch(() => null);
    if (!machine)
      return page(
        res,
        {
          title: 'Not found',
          content:
            '<section class="page-head compact"><h1>No such machine.</h1><p><a class="inline-link" href="/fleet">Back to your fleet</a></p></section>',
        },
        404,
      );
    const data = {
      id: machine.id,
      name: machine.name,
      screen: machine.info.screen ?? null,
      online: machine.online,
      listening: screen.listening(machine.id),
    };
    page(res, {
      title: `${machine.name} screen`,
      active: '/fleet',
      scripts: '<script type="module" src="/assets/fleet-screen.js"></script>',
      content: `<section class="screen-bar"><a class="inline-link" href="/fleet">\u2190 Fleet</a><h1>${e(machine.name)}</h1><span class="pill" id="screen-state">Connecting\u2026</span><span class="muted" id="screen-mode"></span><span class="screen-tools"><label class="consent" id="screen-control-label" hidden><input type="checkbox" id="screen-control"> Control</label><button class="small-button" type="button" id="screen-fit">Fit</button><button class="small-button" type="button" id="screen-full">Full screen</button><button class="small-button" type="button" id="screen-reconnect" hidden>Reconnect</button></span></section><script type="application/json" id="screen-data">${JSON.stringify(data).replaceAll('<', '\\u003c')}</script><p class="screen-message" id="screen-message" role="status" aria-live="polite"></p><div class="screen-frame" id="screen"></div>`,
    });
  });
  return {
    upgrade: screen.upgrade,
    close: () => {
      screen.close();
      live.close();
    },
  };
}
