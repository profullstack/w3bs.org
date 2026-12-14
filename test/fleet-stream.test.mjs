// Fleet runs, live: agents wake for queued work, stream output over SSE, obey cancel; and the
// DiskPush cleaner as a run (report, then clean only the safe items).
import test from 'node:test';
import assert from 'node:assert/strict';
import { startServer } from '../src/server.mjs';
import { openStore } from '../src/store.mjs';

const ORIGIN = 'http://localhost:3000';
const INFO = {
  hostname: 'box',
  disk: { mount: '/', total: 100e9, available: 3e9 },
  exec: true,
  stream: true,
  clean: true,
};

async function boot() {
  const store = await openStore({ path: ':memory:' });
  const instance = await startServer({
    store,
    port: 0,
    publicOrigin: ORIGIN,
    mailer: { send: async () => ({}) },
  });
  const base = `http://localhost:${instance.server.address().port}`;
  const accounts = store.accounts(ORIGIN);
  const user = async (username) => {
    const { user: u } = await accounts.consumeLink(
      (await accounts.startSignup({ username, email: `${username}@example.com` })).link,
    );
    return `w3bs_session=${await accounts.createSession(u.id)}`;
  };
  const http = (path, { body, cookie, bearer, method } = {}) =>
    fetch(`${base}${path}`, {
      method: method ?? (body !== undefined ? 'POST' : 'GET'),
      headers: {
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...(cookie ? { Cookie: cookie } : {}),
        ...(bearer ? { Authorization: `Bearer ${bearer}` } : {}),
      },
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
  const json = async (...a) => {
    const r = await http(...a);
    return { status: r.status, body: await r.json().catch(() => null) };
  };
  const machine = async (cookie, name, grants = []) => {
    const { token } = (await json('/api/fleet/tokens', { cookie, body: { name } })).body;
    const m = (await json('/api/fleet/join', { body: { token, info: INFO } })).body;
    for (const permission of grants)
      assert.equal(
        (
          await json(`/api/fleet/machines/${m.machine_id}/permissions`, {
            cookie,
            method: 'PATCH',
            body: { permission, enabled: true },
          })
        ).status,
        200,
      );
    return m;
  };
  // Read an SSE response into events as they arrive.
  const sse = async (path, cookie) => {
    const res = await http(path, { cookie });
    const events = [];
    const reader = res.body.getReader();
    let buf = '';
    const pump = (async () => {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        buf += Buffer.from(value).toString();
        let i;
        while ((i = buf.indexOf('\n\n')) >= 0) {
          const block = buf.slice(0, i);
          buf = buf.slice(i + 2);
          const event = /^event: (.+)$/m.exec(block)?.[1];
          const data = /^data: (.+)$/m.exec(block)?.[1];
          if (event) events.push({ event, data: JSON.parse(data) });
        }
      }
    })();
    return { res, events, ended: pump };
  };
  return { store, http, json, user, machine, sse, close: () => instance.close() };
}
const until = async (fn, ms = 3000) => {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    if (await fn()) return true;
    await new Promise((r) => setTimeout(r, 20));
  }
  return false;
};

test('fleet live runs: wake, stream over SSE, exit and done; cancel reaches the agent', async () => {
  const t = await boot();
  try {
    const owner = await t.user('ann');
    const m = await t.machine(owner, 'web1', ['terminal.exec']);
    // The agent waits; queuing a run wakes it at once.
    const waiting = t.json('/api/fleet/wait?seconds=10', { bearer: m.agent_key });
    await new Promise((r) => setTimeout(r, 50));
    const run = (
      await t.json('/api/fleet/runs', {
        cookie: owner,
        body: { command: 'make test', machineIds: 'all' },
      })
    ).body;
    const woke = await waiting;
    assert.equal(woke.body.queued, true);
    const beat = (
      await t.json('/api/fleet/heartbeat', { bearer: m.agent_key, body: { info: INFO } })
    ).body;
    const action = beat.actions[0];
    assert.equal(action.action, 'exec');
    // Strangers cannot follow it; the owner can.
    const bob = await t.user('bob');
    assert.equal((await t.http(`/api/fleet/runs/${run.id}/stream`, { cookie: bob })).status, 404);
    const live = await t.sse(`/api/fleet/runs/${run.id}/stream`, owner);
    assert.equal(live.res.headers.get('content-type'), 'text/event-stream; charset=utf-8');
    const post = (chunks) =>
      t.json(`/api/fleet/actions/${action.id}/output`, { bearer: m.agent_key, body: { chunks } });
    assert.equal(
      (
        await post([
          { stream: 'stdout', data: 'building\n' },
          { stream: 'stderr', data: 'warn: x\n' },
        ])
      ).body.cancel,
      false,
    );
    assert.ok(await until(() => live.events.filter((e) => e.event === 'output').length === 2));
    assert.equal(live.events[0].event, 'run');
    const out = live.events.filter((e) => e.event === 'output').map((e) => e.data);
    assert.deepEqual(
      out.map((o) => [o.stream, o.data, o.machine, o.seq]),
      [
        ['stdout', 'building\n', 'web1', 1],
        ['stderr', 'warn: x\n', 'web1', 2],
      ],
    );
    // Another machine's key cannot write into this action.
    const other = await t.machine(owner, 'web2', ['terminal.exec']);
    assert.equal(
      (
        await t.json(`/api/fleet/actions/${action.id}/output`, {
          bearer: other.agent_key,
          body: { chunks: [{ data: 'x' }] },
        })
      ).body.cancel,
      true,
    );
    // A late viewer gets the buffered output replayed.
    const late = await t.sse(`/api/fleet/runs/${run.id}/stream`, owner);
    assert.ok(await until(() => late.events.filter((e) => e.event === 'output').length === 2));
    // Cancel: the agent hears it on its next post, kills, reports.
    assert.equal(
      (await t.json(`/api/fleet/runs/${run.id}/cancel`, { cookie: bob, body: {} })).status,
      404,
    );
    const c = (await t.json(`/api/fleet/runs/${run.id}/cancel`, { cookie: owner, body: {} })).body;
    assert.equal(c.cancelling_running, 1);
    assert.equal((await post([{ stream: 'stdout', data: 'more\n' }])).body.cancel, true);
    await t.json(`/api/fleet/actions/${action.id}/result`, {
      bearer: m.agent_key,
      body: {
        status: 'failed',
        exit_code: 143,
        stdout: 'building\nmore\n',
        stderr: 'warn: x\n',
        reason: 'cancelled by the owner',
      },
    });
    await live.ended;
    const exit = live.events.find((e) => e.event === 'exit').data;
    assert.equal(exit.exit_code, 143);
    assert.equal(exit.reason, 'cancelled by the owner');
    assert.ok(Number.isInteger(exit.duration_ms));
    assert.equal(live.events.at(-1).event, 'done');
    // The audit record keeps who, what and how it ended.
    const stored = (await t.json(`/api/fleet/runs/${run.id}`, { cookie: owner })).body;
    assert.equal(stored.results.find((r) => r.machine_name === 'web1').exit_code, 143);
    // A finished run streams its outcome and closes at once.
    const after = await t.sse(`/api/fleet/runs/${run.id}/stream`, owner);
    await after.ended;
    assert.deepEqual(
      after.events.map((e) => e.event).filter((e) => e !== 'output'),
      ['run', 'exit', 'done'],
    );
    // Cancel before pickup drops queued work.
    const run2 = (
      await t.json('/api/fleet/runs', {
        cookie: owner,
        body: { command: 'sleep 1', machineIds: [m.machine_id] },
      })
    ).body;
    assert.equal(
      (await t.json(`/api/fleet/runs/${run2.id}/cancel`, { cookie: owner, body: {} })).body
        .cancelled_queued,
      1,
    );
    assert.deepEqual(
      (await t.json('/api/fleet/heartbeat', { bearer: m.agent_key, body: { info: INFO } })).body
        .actions,
      [],
    );
    // Waiting with nothing queued returns false after the wait.
    assert.equal(
      (await t.json('/api/fleet/wait?seconds=1', { bearer: m.agent_key })).body.queued,
      false,
    );
    assert.equal((await t.json('/api/fleet/wait?seconds=1', { cookie: owner })).status, 401);
  } finally {
    await t.close();
  }
});

test('fleet disk clean: permission, report as a run, clean only the safe items', async () => {
  const t = await boot();
  try {
    const owner = await t.user('cyd');
    const m = await t.machine(owner, 'db1');
    const id = m.machine_id;
    // Off by default.
    const off = await t.json(`/api/fleet/machines/${id}/clean`, {
      cookie: owner,
      body: { mode: 'report' },
    });
    assert.equal(off.status, 409);
    assert.equal(off.body.error.code, 'ACTIONS_OFF');
    // An agent that cannot clean cannot be granted it.
    const { token } = (await t.json('/api/fleet/tokens', { cookie: owner, body: { name: 'old' } }))
      .body;
    const old = (await t.json('/api/fleet/join', { body: { token, info: { hostname: 'old' } } }))
      .body;
    const refused = await t.json(`/api/fleet/machines/${old.machine_id}/permissions`, {
      cookie: owner,
      method: 'PATCH',
      body: { permission: 'disk.clean', enabled: true },
    });
    assert.equal(refused.body.error.code, 'CLEAN_NOT_SUPPORTED');
    await t.json(`/api/fleet/machines/${id}/permissions`, {
      cookie: owner,
      method: 'PATCH',
      body: { permission: 'disk.clean', enabled: true },
    });
    // Clean needs a report first.
    assert.equal(
      (await t.json(`/api/fleet/machines/${id}/clean`, { cookie: owner, body: { mode: 'apply' } }))
        .body.error.code,
      'REPORT_NEEDED',
    );
    const run = (
      await t.json(`/api/fleet/machines/${id}/clean`, { cookie: owner, body: { mode: 'report' } })
    ).body;
    assert.equal(run.kind, 'clean-report');
    assert.equal(run.command, 'diskpush clean report --json');
    const a = (await t.json('/api/fleet/heartbeat', { bearer: m.agent_key, body: { info: INFO } }))
      .body.actions[0];
    assert.equal(a.action, 'clean-report');
    const report = {
      filesystems: [{ mount: '/', sizeBytes: 100e9, availBytes: 3e9, usedPercent: 97 }],
      items: [
        {
          id: 'cache:npm',
          title: 'npm download cache',
          path: '/home/a/.npm',
          bytes: 8e8,
          safety: 'safe',
          eligible: true,
          why: 'A cache.',
        },
        {
          id: 'build:/home/a/app/target',
          title: 'build output',
          bytes: 5e9,
          safety: 'safe-if-idle',
          eligible: true,
          why: 'Idle build output.',
        },
        {
          id: 'docker:volume:pg',
          title: 'docker volume pg',
          bytes: 2e10,
          safety: 'human',
          eligible: false,
          why: 'Looks like a database.',
        },
        {
          id: 'cache:pip',
          title: 'pip cache',
          bytes: 1e8,
          safety: 'safe',
          eligible: false,
          why: 'In use.',
        },
      ],
      plan: { ids: ['cache:npm'], bytes: 8e8 },
    };
    await t.json(`/api/fleet/actions/${a.id}/result`, {
      bearer: m.agent_key,
      body: { status: 'done', exit_code: 0, stdout: 'report ready', report },
    });
    const state = (await t.json(`/api/fleet/machines/${id}/clean`, { cookie: owner })).body;
    assert.equal(state.allowed, true);
    assert.equal(state.report.items.length, 4);
    assert.equal(state.disk.available, 3e9);
    const bob = await t.user('bob');
    assert.equal((await t.json(`/api/fleet/machines/${id}/clean`, { cookie: bob })).status, 404);
    // Apply: exactly the safe, eligible items; never safe-if-idle, human or ineligible ones.
    const apply = (
      await t.json(`/api/fleet/machines/${id}/clean`, { cookie: owner, body: { mode: 'apply' } })
    ).body;
    assert.equal(apply.command, 'diskpush clean run --apply --ids cache:npm --json');
    const b = (await t.json('/api/fleet/heartbeat', { bearer: m.agent_key, body: { info: INFO } }))
      .body.actions[0];
    assert.equal(b.action, 'clean-apply');
    assert.deepEqual(b.ids, ['cache:npm']);
    await t.json(`/api/fleet/actions/${b.id}/result`, {
      bearer: m.agent_key,
      body: {
        status: 'done',
        exit_code: 0,
        report: { freedBytes: 8e8, results: [{ id: 'cache:npm', ok: true }] },
      },
    });
    const done = (await t.json(`/api/fleet/machines/${id}/clean`, { cookie: owner })).body;
    assert.equal(done.applied.freedBytes, 8e8);
    // Both runs are in the audit log.
    const runs = (await t.json('/api/fleet/runs', { cookie: owner })).body;
    assert.deepEqual(runs.map((r) => r.command).slice(0, 2), [
      'diskpush clean run --apply --ids cache:npm --json',
      'diskpush clean report --json',
    ]);
  } finally {
    await t.close();
  }
});

test('fleet disk clean: one step, diskpush clean run --apply, on agents that can', async () => {
  const t = await boot();
  try {
    const owner = await t.user('dee');
    const m = await t.machine(owner, 'web1');
    const id = m.machine_id;
    await t.json(`/api/fleet/machines/${id}/permissions`, {
      cookie: owner,
      method: 'PATCH',
      body: { permission: 'disk.clean', enabled: true },
    });
    // An agent older than 0.1.29 can clean, but not in one step: say how to get there.
    const old = await t.json(`/api/fleet/machines/${id}/clean`, {
      cookie: owner,
      body: { mode: 'run' },
    });
    assert.equal(old.status, 409);
    assert.equal(old.body.error.code, 'CLEAN_NOT_SUPPORTED');
    assert.match(old.body.error.message, /0\.1\.29/);
    // The agent reports it can.
    const info = { ...INFO, clean_run: true };
    await t.json('/api/fleet/heartbeat', { bearer: m.agent_key, body: { info } });
    const run = (
      await t.json(`/api/fleet/machines/${id}/clean`, { cookie: owner, body: { mode: 'run' } })
    ).body;
    assert.equal(run.command, 'diskpush clean run --apply --json');
    const a = (await t.json('/api/fleet/heartbeat', { bearer: m.agent_key, body: { info } })).body
      .actions[0];
    assert.equal(a.action, 'clean-run');
    assert.equal(a.ids, undefined);
    await t.json(`/api/fleet/actions/${a.id}/result`, {
      bearer: m.agent_key,
      body: {
        status: 'done',
        exit_code: 0,
        report: { freedBytes: 3e9, results: [{ id: 'cache:npm', ok: true }] },
      },
    });
    const done = (await t.json(`/api/fleet/machines/${id}/clean`, { cookie: owner })).body;
    assert.equal(done.applied.freedBytes, 3e9);
    const [logged] = (await t.json('/api/fleet/runs', { cookie: owner })).body;
    assert.equal(logged.command, 'diskpush clean run --apply --json');
    // Without the permission it is refused like every other task.
    await t.json(`/api/fleet/machines/${id}/permissions`, {
      cookie: owner,
      method: 'PATCH',
      body: { permission: 'disk.clean', enabled: false },
    });
    const off = await t.json(`/api/fleet/machines/${id}/clean`, {
      cookie: owner,
      body: { mode: 'run' },
    });
    assert.equal(off.body.error.code, 'ACTIONS_OFF');
  } finally {
    await t.close();
  }
});
