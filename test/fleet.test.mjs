import test from 'node:test';
import assert from 'node:assert/strict';
import { createHash, randomBytes } from 'node:crypto';
import { startServer } from '../src/server.mjs';
import { openStore } from '../src/store.mjs';

const ORIGIN = 'http://localhost:3000';

async function boot() {
  const store = await openStore({ path: ':memory:' });
  const instance = await startServer({
    store,
    port: 0,
    publicOrigin: ORIGIN,
    mailer: { send: async () => ({ sent: true }) },
  });
  const base = `http://localhost:${instance.server.address().port}`;
  const accounts = store.accounts(ORIGIN);
  const ids = new Map(); // session cookie -> user id
  const user = async (username) => {
    const signup = await accounts.startSignup({ username, email: `${username}@example.com` });
    const { user: created } = await accounts.consumeLink(signup.link);
    const cookie = `w3bs_session=${await accounts.createSession(created.id)}`;
    ids.set(cookie, created.id);
    return cookie;
  };
  // An OAuth access token for the account behind `cookie`, minted the way /oauth/token does:
  // client 'w3bs-cli' is `w3bs login`; any other client is a third-party "Sign in with W3BS" app.
  const oauthToken = async (cookie, clientId = 'w3bs-cli') => {
    let redirect = 'http://127.0.0.1:49152/callback';
    if (clientId !== 'w3bs-cli') {
      redirect = 'https://app.example/callback';
      clientId = (
        await accounts.createClient(ids.get(cookie), { name: clientId, redirectUris: [redirect] })
      ).id;
    }
    const verifier = randomBytes(32).toString('base64url');
    const request = await accounts.authorizationRequest({
      client_id: clientId,
      redirect_uri: redirect,
      response_type: 'code',
      code_challenge: createHash('sha256').update(verifier).digest('base64url'),
      code_challenge_method: 'S256',
      scope: 'profile',
    });
    const code = await accounts.issueCode(ids.get(cookie), request);
    const tokens = await accounts.exchange({
      grant_type: 'authorization_code',
      code,
      redirect_uri: redirect,
      client_id: clientId,
      code_verifier: verifier,
    });
    return tokens.access_token;
  };
  const http = (path, { body, cookie, bearer, method } = {}) =>
    fetch(`${base}${path}`, {
      redirect: 'manual',
      method: method ?? (body !== undefined ? 'POST' : 'GET'),
      headers: {
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...(cookie ? { Cookie: cookie } : {}),
        ...(bearer ? { Authorization: `Bearer ${bearer}` } : {}),
      },
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
  return { http, user, oauthToken, close: () => instance.close() };
}

const INFO = {
  hostname: 'dev2.profullstack.com',
  os: 'Ubuntu 24.04.3 LTS',
  kernel: '6.8.0-85-generic',
  arch: 'x86_64',
  cpus: 8,
  uptime_s: 123456,
  load: [0.5, 0.75, 1],
  mem: { total: 32e9, available: 12e9 },
  disk: { mount: '/', total: 400e9, available: 190e9 },
  w3bs_version: '0.1.5',
  desktop: { installed: false, active: false },
  user: 'anthony',
  secret: 'should not be stored',
};

test('fleet: join with a one-time token, report, list; strangers see nothing', async () => {
  const t = await boot();
  try {
    assert.equal((await t.http('/fleet')).status, 302);
    const alice = await t.user('alice');
    const page = await t.http('/fleet', { cookie: alice });
    assert.equal(page.status, 200);
    assert.match(await page.text(), /id="fleet-data"/);
    const made = await (
      await t.http('/api/fleet/tokens', { cookie: alice, body: { name: 'dev2' } })
    ).json();
    assert.match(made.token, /^fj_/);
    assert.match(made.command, /w3bs fleet join fj_/);
    const joined = await t.http('/api/fleet/join', { body: { token: made.token, info: INFO } });
    assert.equal(joined.status, 200);
    const machine = await joined.json();
    assert.match(machine.agent_key, /^fm_/);
    assert.equal(machine.name, 'dev2');
    assert.equal(machine.allow_actions, false);
    assert.equal(machine.interval, 30);
    assert.equal(
      (await t.http('/api/fleet/join', { body: { token: made.token, info: INFO } })).status,
      401,
      'tokens work once',
    );
    const beat = await (
      await t.http('/api/fleet/heartbeat', { bearer: machine.agent_key, body: { info: INFO } })
    ).json();
    assert.deepEqual(beat.actions, []);
    const [listed] = await (await t.http('/api/fleet/machines', { cookie: alice })).json();
    assert.equal(listed.name, 'dev2');
    assert.equal(listed.online, true);
    assert.equal(listed.info.hostname, 'dev2.profullstack.com');
    assert.equal(listed.info.secret, undefined, 'only known fields are stored');
    // Another account sees nothing and cannot act on it; an agent key is not an account.
    const bob = await t.user('bob');
    assert.deepEqual(await (await t.http('/api/fleet/machines', { cookie: bob })).json(), []);
    assert.equal(
      (await t.http(`/api/fleet/machines/${listed.id}`, { cookie: bob, method: 'DELETE' })).status,
      404,
    );
    assert.equal((await t.http('/api/fleet/machines', { bearer: machine.agent_key })).status, 401);
    assert.equal((await t.http('/api/fleet/machines')).status, 401);
    // Actions are refused on a machine that joined without them.
    const refused = await t.http(`/api/fleet/machines/${listed.id}/actions`, {
      cookie: alice,
      body: { action: 'update' },
    });
    assert.equal(refused.status, 409);
    // Leaving removes it, and its key stops working.
    assert.equal(
      (await t.http('/api/fleet/leave', { bearer: machine.agent_key, body: {} })).status,
      200,
    );
    assert.equal(
      (await t.http('/api/fleet/heartbeat', { bearer: machine.agent_key, body: { info: INFO } }))
        .status,
      401,
    );
    assert.deepEqual(await (await t.http('/api/fleet/machines', { cookie: alice })).json(), []);
  } finally {
    await t.close();
  }
});

test('fleet: allowlisted actions queue, run on the next report, and record their result', async () => {
  const t = await boot();
  try {
    const owner = await t.user('carol');
    const { token } = await (
      await t.http('/api/fleet/tokens', { cookie: owner, body: { allowActions: true } })
    ).json();
    const machine = await (await t.http('/api/fleet/join', { body: { token, info: INFO } })).json();
    assert.equal(machine.allow_actions, true);
    assert.equal(machine.name, 'dev2.profullstack.com', 'defaults to the hostname');
    const [listed] = await (await t.http('/api/fleet/machines', { cookie: owner })).json();
    assert.equal(
      (
        await t.http(`/api/fleet/machines/${listed.id}/actions`, {
          cookie: owner,
          body: { action: 'rm -rf /' },
        })
      ).status,
      400,
    );
    const queued = await (
      await t.http(`/api/fleet/machines/${listed.id}/actions`, {
        cookie: owner,
        body: { action: 'update' },
      })
    ).json();
    assert.equal(queued.status, 'queued');
    const beat = await (
      await t.http('/api/fleet/heartbeat', { bearer: machine.agent_key, body: { info: INFO } })
    ).json();
    assert.deepEqual(beat.actions, [{ id: queued.id, action: 'update' }]);
    // Handed out once: the next report does not repeat it.
    assert.deepEqual(
      (
        await (
          await t.http('/api/fleet/heartbeat', { bearer: machine.agent_key, body: { info: INFO } })
        ).json()
      ).actions,
      [],
    );
    let [state] = await (await t.http('/api/fleet/machines', { cookie: owner })).json();
    assert.equal(state.actions[0].status, 'running');
    await t.http(`/api/fleet/actions/${queued.id}/result`, {
      bearer: machine.agent_key,
      body: { status: 'done', output: 'w3bs 0.1.5 is current' },
    });
    [state] = await (await t.http('/api/fleet/machines', { cookie: owner })).json();
    assert.equal(state.actions[0].status, 'done');
    assert.equal(state.actions[0].output, 'w3bs 0.1.5 is current');
    // Renaming and removing from the owner side.
    await t.http(`/api/fleet/machines/${listed.id}`, {
      cookie: owner,
      method: 'PATCH',
      body: { name: 'web <b>1</b>' },
    });
    [state] = await (await t.http('/api/fleet/machines', { cookie: owner })).json();
    assert.equal(state.name, 'web b1b', 'names are plain text');
    assert.equal(
      (await t.http(`/api/fleet/machines/${listed.id}`, { cookie: owner, method: 'DELETE' }))
        .status,
      200,
    );
    assert.equal(
      (await t.http('/api/fleet/heartbeat', { bearer: machine.agent_key, body: { info: INFO } }))
        .status,
      401,
    );
  } finally {
    await t.close();
  }
});

test('fleet: one account cannot see, command, rename, remove or screen another account’s machines', async () => {
  const t = await boot();
  try {
    const alice = await t.user('alice');
    const bob = await t.user('bob');
    const { token } = await (
      await t.http('/api/fleet/tokens', { cookie: alice, body: { allowActions: true } })
    ).json();
    const machine = await (
      await t.http('/api/fleet/join', {
        body: { token, info: { ...INFO, screen: { mode: 'control', vnc: '127.0.0.1:5900' } } },
      })
    ).json();
    const id = machine.machine_id;
    assert.equal(
      (await t.http('/api/fleet/inventory', { cookie: alice, method: 'PUT', body: INVENTORY }))
        .status,
      200,
    );
    // Bob, by session and by his own `w3bs login` token.
    for (const as of [{ cookie: bob }, { bearer: await t.oauthToken(bob) }]) {
      const view = await (await t.http('/api/fleet', as)).json();
      assert.deepEqual(view.machines, []);
      assert.deepEqual(view.devices, []);
      assert.deepEqual(await (await t.http('/api/fleet/machines', as)).json(), []);
      assert.equal(
        (await t.http('/api/fleet/inventory', as)).status,
        404,
        'no inventory of his own',
      );
      for (const [path, opts] of [
        [`/api/fleet/machines/${id}/actions`, { body: { action: 'update' } }],
        [`/api/fleet/machines/${id}`, { method: 'PATCH', body: { name: 'mine now' } }],
        [`/api/fleet/machines/${id}`, { method: 'DELETE' }],
      ]) {
        const res = await t.http(path, { ...as, ...opts });
        assert.equal(res.status, 404, `${opts.method ?? 'POST'} ${path}`);
        assert.equal((await res.json()).error.code, 'NOT_FOUND');
      }
    }
    assert.equal((await t.http(`/fleet/${id}/screen`, { cookie: bob })).status, 404);
    // Bob's inventory naming Alice's machine id does not pull it into his fleet.
    const pinned = {
      ...INVENTORY,
      devices: [{ id: 'x', name: 'x', profile: 'server', agents: [{ name: 'w3bs', id }] }],
    };
    await t.http('/api/fleet/inventory', { cookie: bob, method: 'PUT', body: pinned });
    assert.deepEqual((await (await t.http('/api/fleet', { cookie: bob })).json()).machines, []);
    // Bob's own agent key cannot hand in a result for Alice's action.
    const { token: bobToken } = await (
      await t.http('/api/fleet/tokens', { cookie: bob, body: { allowActions: true } })
    ).json();
    const bobs = await (
      await t.http('/api/fleet/join', { body: { token: bobToken, info: INFO } })
    ).json();
    const queued = await (
      await t.http(`/api/fleet/machines/${id}/actions`, {
        cookie: alice,
        body: { action: 'refresh' },
      })
    ).json();
    await t.http('/api/fleet/heartbeat', { bearer: machine.agent_key, body: { info: INFO } });
    await t.http(`/api/fleet/actions/${queued.id}/result`, {
      bearer: bobs.agent_key,
      body: { status: 'done', output: 'forged' },
    });
    // Alice still has everything, untouched.
    const [mine] = await (await t.http('/api/fleet/machines', { cookie: alice })).json();
    assert.equal(mine.id, id);
    assert.equal(mine.name, 'dev2.profullstack.com');
    assert.equal(mine.actions[0].status, 'running');
    assert.equal(mine.actions[0].output, '');
    assert.equal((await t.http('/api/fleet/inventory', { cookie: alice })).status, 200);
  } finally {
    await t.close();
  }
});

test('fleet: only a `w3bs login` token acts as the account; a third-party app token cannot', async () => {
  const t = await boot();
  try {
    const alice = await t.user('alice');
    const cli = await t.oauthToken(alice);
    const app = await t.oauthToken(alice, 'Some app');
    // The app's token is good for what the person consented to: their profile.
    const me = await t.http('/api/me', { bearer: app });
    assert.equal(me.status, 200);
    assert.equal((await me.json()).username, 'alice');
    const { token } = await (
      await t.http('/api/fleet/tokens', { bearer: cli, body: { allowActions: true } })
    ).json();
    const { machine_id: id } = await (
      await t.http('/api/fleet/join', { body: { token, info: INFO } })
    ).json();
    assert.equal((await (await t.http('/api/fleet', { bearer: cli })).json()).machines.length, 1);
    for (const [path, opts] of [
      ['/api/fleet', {}],
      ['/api/fleet/machines', {}],
      ['/api/fleet/inventory', {}],
      ['/api/fleet/tokens', { body: { allowActions: true } }],
      ['/api/fleet/inventory', { method: 'PUT', body: INVENTORY }],
      [`/api/fleet/machines/${id}/actions`, { body: { action: 'update' } }],
      [`/api/fleet/machines/${id}`, { method: 'PATCH', body: { name: 'x' } }],
      [`/api/fleet/machines/${id}`, { method: 'DELETE' }],
      ['/api/social/invite', { body: {} }],
    ]) {
      const res = await t.http(path, { bearer: app, ...opts });
      assert.equal(res.status, 401, `${opts.method ?? (opts.body ? 'POST' : 'GET')} ${path}`);
    }
    const [still] = await (await t.http('/api/fleet/machines', { bearer: cli })).json();
    assert.equal(still.id, id);
    assert.deepEqual(still.actions, []);
  } finally {
    await t.close();
  }
});

// An OpenDevice inventory (logicsrc.com/docs/opendevice) in the shape @profullstack/fleet reads.
const INVENTORY = {
  $schema: 'https://logicsrc.com/docs/opendevice',
  currency: 'USD',
  devices: [
    {
      id: 'dev2',
      name: 'dev2',
      profile: 'server',
      hostnames: ['dev2.profullstack.com'],
      provider: { name: 'DediRock' },
      cost: { amount: 149, interval: 'month' },
    },
    {
      id: 'eu1',
      name: 'eu1',
      profile: 'server',
      cost: { amount: 120, interval: 'year', currency: 'EUR' },
    },
    { id: 'laptop', name: 'laptop', profile: 'desktop', cost: { amount: 40, interval: 'month' } },
    { id: 'ops-phone', name: 'ops phone', profile: 'phone', cost: { interval: 'month' } },
    { id: 'tab', name: 'tab', profile: 'tablet' },
  ],
};

test('fleet: an OpenDevice inventory merges with joined machines and adds up the month', async () => {
  const t = await boot();
  try {
    const dana = await t.user('dana');
    assert.equal(
      (await t.http('/api/fleet/inventory', { cookie: dana })).status,
      404,
      'no inventory yet',
    );
    const empty = await (await t.http('/api/fleet', { cookie: dana })).json();
    assert.deepEqual(empty.devices, []);
    assert.equal(empty.summary.devices, 0);

    // Validated on write: credentials never belong in one, and it must have devices.
    const bad = await t.http('/api/fleet/inventory', {
      cookie: dana,
      method: 'PUT',
      body: { devices: [{ name: 'x', password: 'hunter2' }] },
    });
    assert.equal(bad.status, 400);
    const badBody = await bad.json();
    assert.equal(badBody.error.code, 'INVALID_INVENTORY');
    assert.match(badBody.error.details.errors[0], /credentials/);
    assert.equal(
      (await t.http('/api/fleet/inventory', { cookie: dana, method: 'PUT', body: { nope: 1 } }))
        .status,
      400,
    );
    // Owner only.
    assert.equal(
      (await t.http('/api/fleet/inventory', { method: 'PUT', body: INVENTORY })).status,
      401,
    );

    const saved = await (
      await t.http('/api/fleet/inventory', { cookie: dana, method: 'PUT', body: INVENTORY })
    ).json();
    assert.equal(saved.devices, 5);
    assert.ok(saved.warnings.length >= 2, 'unstated costs are warnings, not errors');
    assert.deepEqual(saved.summary.monthly, { EUR: 10, USD: 189 });
    // Read back whole, so `fleet list <url>` can use it.
    assert.deepEqual(
      await (await t.http('/api/fleet/inventory', { cookie: dana })).json(),
      INVENTORY,
    );

    // dev2 joins: it matches the inventory device by hostname/name and gets its cost.
    const { token } = await (
      await t.http('/api/fleet/tokens', { cookie: dana, body: { name: 'dev2' } })
    ).json();
    await t.http('/api/fleet/join', { body: { token, info: INFO } });
    const view = await (await t.http('/api/fleet', { cookie: dana })).json();
    assert.equal(view.machines.length, 1);
    assert.equal(view.machines[0].device.id, 'dev2');
    assert.equal(view.machines[0].device.profile, 'server');
    assert.equal(view.machines[0].device.provider, 'DediRock');
    assert.deepEqual(view.machines[0].device.monthly, {
      amount: 149,
      currency: 'USD',
      state: 'stated',
    });
    // Devices without an agent are rows of their own.
    assert.deepEqual(
      view.devices.map((d) => [d.id, d.profile]),
      [
        ['eu1', 'server'],
        ['laptop', 'desktop'],
        ['ops-phone', 'phone'],
        ['tab', 'tablet'],
      ],
    );
    assert.equal(view.devices.find((d) => d.id === 'ops-phone').monthly.state, 'unstated');
    assert.equal(view.devices.find((d) => d.id === 'eu1').monthly.amount, 10, 'year / 12');
    assert.deepEqual(view.summary.unstated, ['ops-phone', 'tab'], 'never guessed');
    assert.equal(view.summary.monthly_text, '€10.00 + $189.00');
    // Sales price is 2x cost, per currency; an unstated cost has no sale price.
    assert.equal(view.summary.markup, 2);
    assert.equal(view.summary.sale_text, '€20.00 + $378.00');
    for (const d of [...view.machines.map((m) => m.device).filter(Boolean), ...view.devices]) {
      if (d.monthly?.state === 'stated')
        assert.equal(d.sale.amount, Math.round(d.monthly.amount * 200) / 100);
      else assert.equal(d.sale.amount, null);
    }
    assert.equal(view.summary.devices, 5);
    assert.equal(view.summary.matched, 1);
    assert.equal(view.summary.agentless, 4);
    assert.deepEqual(view.summary.by_profile, { server: 2, desktop: 1, phone: 1, tablet: 1 });
    // A device can name its machine by id when name and hostname do not line up.
    const { token: t2 } = await (
      await t.http('/api/fleet/tokens', { cookie: dana, body: { name: 'box' } })
    ).json();
    const other = await (
      await t.http('/api/fleet/join', { body: { token: t2, info: { hostname: 'odd-host' } } })
    ).json();
    const pinned = structuredClone(INVENTORY);
    pinned.devices[1].agents = [{ name: 'w3bs', id: other.machine_id }];
    await t.http('/api/fleet/inventory', { cookie: dana, method: 'PUT', body: pinned });
    const pinnedView = await (await t.http('/api/fleet', { cookie: dana })).json();
    assert.equal(pinnedView.machines.find((m) => m.name === 'box').device.id, 'eu1');
    assert.equal(pinnedView.summary.agentless, 3);
    await t.http(`/api/fleet/machines/${other.machine_id}`, { cookie: dana, method: 'DELETE' });
    await t.http('/api/fleet/inventory', { cookie: dana, method: 'PUT', body: INVENTORY });
    // `w3bs fleet ls` keeps its array, now with the device on each machine.
    const [listed] = await (await t.http('/api/fleet/machines', { cookie: dana })).json();
    assert.equal(listed.device.id, 'dev2');
    // The page renders it.
    assert.match(await (await t.http('/fleet', { cookie: dana })).text(), /"agentless":4/);

    // Another account sees none of it.
    const erin = await t.user('erin');
    assert.equal((await t.http('/api/fleet/inventory', { cookie: erin })).status, 404);
    assert.deepEqual((await (await t.http('/api/fleet', { cookie: erin })).json()).devices, []);

    // Deleting it leaves the machines.
    await t.http('/api/fleet/inventory', { cookie: dana, method: 'DELETE' });
    const after = await (await t.http('/api/fleet', { cookie: dana })).json();
    assert.equal(after.machines.length, 1);
    assert.equal(after.machines[0].device, null);
    assert.deepEqual(after.devices, []);
  } finally {
    await t.close();
  }
});

// Run commands (terminal.exec): one shell command on many machines.
const OPTED_IN = { ...INFO, exec: true };
async function joinMachine(t, cookie, { name, info = OPTED_IN } = {}) {
  const { token } = await (await t.http('/api/fleet/tokens', { cookie, body: { name } })).json();
  return (await t.http('/api/fleet/join', { body: { token, info } })).json();
}
const grantExec = (t, cookie, id, enabled = true) =>
  t.http(`/api/fleet/machines/${id}/permissions`, {
    cookie,
    method: 'PATCH',
    body: { permission: 'terminal.exec', enabled },
  });
const report = async (t, machine, info = OPTED_IN) =>
  (await t.http('/api/fleet/heartbeat', { bearer: machine.agent_key, body: { info } })).json();

test('fleet runs: Run commands is denied by default and needs the agent’s local opt-in', async () => {
  const t = await boot();
  try {
    const owner = await t.user('dora');
    // Even a join with actions allowed does not grant Run commands.
    const { token } = await (
      await t.http('/api/fleet/tokens', { cookie: owner, body: { allowActions: true } })
    ).json();
    const machine = await (
      await t.http('/api/fleet/join', { body: { token, info: OPTED_IN } })
    ).json();
    assert.equal(machine.permissions['terminal.exec'], false);
    const id = machine.machine_id;
    // The join command can carry the machine's own opt-in; it grants nothing by itself.
    const withExec = await (
      await t.http('/api/fleet/tokens', { cookie: owner, body: { allowExec: true } })
    ).json();
    assert.match(withExec.command, /w3bs fleet join fj_\S+ --allow-exec/);
    const single = await t.http(`/api/fleet/machines/${id}/actions`, {
      cookie: owner,
      body: { action: 'exec', command: 'id' },
    });
    assert.equal(single.status, 409);
    assert.equal((await single.json()).error.code, 'ACTIONS_OFF');
    const bulk = await (
      await t.http('/api/fleet/runs', {
        cookie: owner,
        body: { command: 'id', machineIds: 'all' },
      })
    ).json();
    assert.equal(bulk.queued, 0);
    assert.equal(bulk.results[0].status, 'skipped');
    assert.match(bulk.results[0].reason, /Run commands.*off/);
    // Nothing reaches the agent.
    assert.deepEqual((await report(t, machine)).actions, []);
    // A machine that never opted in locally cannot be granted Run commands.
    const other = await joinMachine(t, owner, { name: 'no-opt-in', info: INFO });
    const refused = await grantExec(t, owner, other.machine_id);
    assert.equal(refused.status, 409);
    assert.equal((await refused.json()).error.code, 'EXEC_NOT_ALLOWED_LOCALLY');
    // Validation.
    for (const body of [
      { command: '', machineIds: 'all' },
      { command: 'x'.repeat(5000), machineIds: 'all' },
      { command: 'id', machineIds: 'all', timeoutSec: 601 },
      { command: 'id', machineIds: 'all', timeoutSec: 0 },
      { command: 'id', machineIds: [] },
      { command: 'id' },
    ])
      assert.equal(
        (await t.http('/api/fleet/runs', { cookie: owner, body })).status,
        400,
        JSON.stringify(body).slice(0, 80),
      );
    assert.equal((await t.http('/api/fleet/runs', { body: { command: 'id' } })).status, 401);
    assert.equal((await t.http('/api/fleet/runs')).status, 401);
  } finally {
    await t.close();
  }
});

test('fleet runs: bulk run queues where allowed, reports skips, returns exit code and capped output', async () => {
  const t = await boot();
  try {
    const owner = await t.user('erin');
    const stranger = await t.user('frank');
    const web = await joinMachine(t, owner, { name: 'web' });
    const db = await joinMachine(t, owner, { name: 'db' });
    const old = await joinMachine(t, owner, { name: 'old', info: INFO });
    const theirs = await joinMachine(t, stranger, { name: 'theirs' });
    assert.equal((await grantExec(t, owner, web.machine_id)).status, 200);
    // A granted machine whose agent stops reporting its opt-in (turned off, or downgraded)
    // is skipped rather than sent a command it will refuse.
    assert.equal((await grantExec(t, owner, db.machine_id)).status, 200);
    await report(t, db, INFO);
    const run = await (
      await t.http('/api/fleet/runs', {
        cookie: owner,
        body: {
          command: 'uptime',
          timeoutSec: 30,
          machineIds: [web.machine_id, db.machine_id, old.machine_id, theirs.machine_id],
        },
      })
    ).json();
    assert.match(run.id, /^r_/);
    assert.equal(run.queued, 1);
    assert.equal(run.skipped, 3);
    const by = Object.fromEntries(run.results.map((r) => [r.machine_id, r]));
    assert.equal(by[web.machine_id].status, 'queued');
    assert.equal(by[db.machine_id].code, 'EXEC_NOT_ALLOWED_LOCALLY');
    assert.equal(by[old.machine_id].code, 'ACTIONS_OFF');
    assert.equal(
      by[theirs.machine_id].code,
      'NOT_FOUND',
      'another account’s machine is never touched',
    );
    assert.equal(by[theirs.machine_id].machine_name, '', 'and its name is not revealed');
    // "all" covers the account's machines only.
    const all = await (
      await t.http('/api/fleet/runs', {
        cookie: owner,
        body: { command: 'true', machineIds: 'all' },
      })
    ).json();
    assert.deepEqual(
      all.results.map((r) => r.machine_id).sort(),
      [web.machine_id, db.machine_id, old.machine_id].sort(),
    );
    // The stranger's agent gets nothing; ours gets the command with its timeout.
    assert.deepEqual((await report(t, theirs)).actions, []);
    const beat = await report(t, web);
    const first = beat.actions.find((a) => a.id === by[web.machine_id].action_id);
    assert.deepEqual(first, { id: first.id, action: 'exec', command: 'uptime', timeout: 30 });
    let state = await (await t.http(`/api/fleet/runs/${run.id}`, { cookie: owner })).json();
    assert.equal(state.finished, false);
    assert.equal(state.results.find((r) => r.machine_id === web.machine_id).status, 'running');
    // Results: exit code, stdout and stderr each capped to the last 64 KiB.
    const big = 'a'.repeat(100 * 1024) + 'END';
    const posted = await t.http(`/api/fleet/actions/${first.id}/result`, {
      bearer: web.agent_key,
      body: { status: 'failed', exit_code: 2, stdout: big, stderr: 'boom\n' },
    });
    assert.equal(posted.status, 200);
    state = await (await t.http(`/api/fleet/runs/${run.id}`, { cookie: owner })).json();
    assert.equal(state.finished, true);
    const done = state.results.find((r) => r.machine_id === web.machine_id);
    assert.equal(done.status, 'failed');
    assert.equal(done.exit_code, 2);
    assert.ok(Buffer.byteLength(done.stdout) <= 64 * 1024 + 4, `${Buffer.byteLength(done.stdout)}`);
    assert.ok(done.stdout.startsWith('…') && done.stdout.endsWith('END'), 'keeps the tail');
    assert.equal(done.stderr, 'boom\n');
    // The machine's action history keeps a 16 KiB copy.
    const listed = (await (await t.http('/api/fleet/machines', { cookie: owner })).json()).find(
      (m) => m.id === web.machine_id,
    );
    const hist = listed.actions.find((a) => a.id === first.id);
    assert.equal(hist.action, 'exec');
    assert.ok(Buffer.byteLength(hist.output) <= 16 * 1024 + 4);
    // History lists both runs, newest first, without output; strangers cannot read it.
    const history = await (await t.http('/api/fleet/runs', { cookie: owner })).json();
    assert.deepEqual(
      history.map((r) => r.id),
      [all.id, run.id],
    );
    assert.equal(history[1].command, 'uptime');
    assert.equal(history[1].results[0].stdout, undefined);
    assert.equal((await t.http(`/api/fleet/runs/${run.id}`, { cookie: stranger })).status, 404);
    assert.deepEqual(await (await t.http('/api/fleet/runs', { cookie: stranger })).json(), []);
    // The CLI (a `w3bs login` bearer) can run too, and the audit line says so.
    const cli = await (
      await t.http('/api/fleet/runs', {
        bearer: await t.oauthToken(owner),
        body: { command: 'hostname', machineIds: [web.machine_id] },
      })
    ).json();
    assert.equal(cli.via, 'cli');
    assert.equal(cli.queued, 1);
  } finally {
    await t.close();
  }
});

test('fleet runs: turning Run commands off stops a queued command at the next report', async () => {
  const t = await boot();
  try {
    const owner = await t.user('gina');
    const m = await joinMachine(t, owner, { name: 'box' });
    await grantExec(t, owner, m.machine_id);
    const queued = await (
      await t.http(`/api/fleet/machines/${m.machine_id}/actions`, {
        cookie: owner,
        body: { action: 'exec', command: 'reboot' },
      })
    ).json();
    assert.equal(queued.status, 'queued');
    assert.match(queued.run_id, /^r_/);
    assert.equal((await grantExec(t, owner, m.machine_id, false)).status, 200);
    assert.deepEqual((await report(t, m)).actions, []);
    const run = await (await t.http(`/api/fleet/runs/${queued.run_id}`, { cookie: owner })).json();
    assert.equal(run.results[0].status, 'failed');
    assert.match(run.results[0].reason, /terminal\.exec was off/);
    // An agent that refuses (no local opt-in, or too old to know exec) reports why.
    await grantExec(t, owner, m.machine_id);
    const again = await (
      await t.http(`/api/fleet/machines/${m.machine_id}/actions`, {
        cookie: owner,
        body: { action: 'exec', command: 'id' },
      })
    ).json();
    await report(t, m);
    await t.http(`/api/fleet/actions/${again.id}/result`, {
      bearer: m.agent_key,
      body: {
        status: 'failed',
        output: 'unknown action "exec"; allowed: refresh, update, restart-desktop',
      },
    });
    const refused = await (
      await t.http(`/api/fleet/runs/${again.run_id}`, { cookie: owner })
    ).json();
    assert.equal(refused.results[0].status, 'failed');
    assert.equal(refused.results[0].exit_code, null);
    assert.match(refused.results[0].reason, /unknown action/);
  } finally {
    await t.close();
  }
});
