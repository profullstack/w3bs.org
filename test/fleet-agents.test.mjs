// Fleet Agents: sessions, prompts, answers, push, share links, the live relay and Pro checkout.
import test from 'node:test';
import assert from 'node:assert/strict';
import { createECDH, createHash, randomBytes } from 'node:crypto';
import WebSocket from 'ws';
import { generateVapidKeys } from '@profullstack/notifications/server';
import { signWebhook } from '@profullstack/coinpay-onboard';
import { startServer } from '../src/server.mjs';
import { openStore } from '../src/store.mjs';

const ORIGIN = 'http://localhost:3000';
const SECRET = 'whsec_test';

async function boot() {
  const store = await openStore({ path: ':memory:' });
  const pushed = [];
  const pushRequests = [];
  const checkouts = [];
  const billing = {
    webhookSecret: SECRET,
    client: {
      createCheckoutSession: async (input) => {
        checkouts.push(input);
        return {
          id: `cs_${randomBytes(12).toString('hex')}`,
          url: 'https://coinpay.test/checkout/cs',
          methods: ['USDC_POL', 'PAYPAL'],
        };
      },
      checkoutSession: async (id) => ({ id, status: 'open' }),
    },
  };
  const instance = await startServer({
    store,
    port: 0,
    publicOrigin: ORIGIN,
    mailer: { send: async () => ({ sent: true }) },
    fleetAgents: {
      billing,
      push: {
        keys: generateVapidKeys(),
        sent: pushed,
        fetch: async (url, init) => {
          pushRequests.push({ url, init });
          return new Response('', { status: 201 });
        },
      },
    },
  });
  const port = instance.server.address().port;
  const base = `http://localhost:${port}`;
  const accounts = store.accounts(ORIGIN);
  const ids = new Map();
  const user = async (username) => {
    const signup = await accounts.startSignup({ username, email: `${username}@example.com` });
    const { user: created } = await accounts.consumeLink(signup.link);
    const cookie = `w3bs_session=${await accounts.createSession(created.id)}`;
    ids.set(cookie, created.id);
    return cookie;
  };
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
  const http = (path, { body, cookie, bearer, method, headers = {} } = {}) =>
    fetch(`${base}${path}`, {
      redirect: 'manual',
      method: method ?? (body !== undefined ? 'POST' : 'GET'),
      headers: {
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...(cookie ? { Cookie: cookie } : {}),
        ...(bearer ? { Authorization: `Bearer ${bearer}` } : {}),
        ...headers,
      },
      body:
        body !== undefined ? (typeof body === 'string' ? body : JSON.stringify(body)) : undefined,
    });
  const json = async (...args) => {
    const r = await http(...args);
    return { status: r.status, body: await r.json().catch(() => null) };
  };
  const joinMachine = async (cookie, name) => {
    const made = (await json('/api/fleet/tokens', { cookie, body: { name } })).body;
    return (
      await json('/api/fleet/join', {
        body: { token: made.token, info: { hostname: `${name}.local` } },
      })
    ).body;
  };
  return {
    store,
    http,
    json,
    user,
    oauthToken,
    joinMachine,
    port,
    ids,
    pushed,
    pushRequests,
    checkouts,
    close: () => instance.close(),
  };
}

test('agents: a computer files a session and a prompt; the owner answers; the computer gets it once', async () => {
  const t = await boot();
  try {
    const alice = await t.user('alice');
    const cli = await t.oauthToken(alice);
    // A third-party "Sign in with W3BS" app cannot act as the account.
    const app = await t.oauthToken(alice, 'Some App');
    assert.equal(
      (await t.json('/api/fleet/agents/sessions', { bearer: app, body: { command: 'claude' } }))
        .status,
      401,
    );
    assert.equal(
      (await t.json('/api/fleet/agents/sessions', { body: { command: 'claude' } })).status,
      401,
    );

    const made = await t.json('/api/fleet/agents/sessions', {
      bearer: cli,
      body: { command: 'claude', device: 'laptop', cwd: '/home/a/app', cols: 120, rows: 40 },
    });
    assert.equal(made.status, 201);
    assert.match(made.body.token, /^fs_/);
    assert.match(made.body.session.id, /^as_[A-Za-z0-9_-]{16}$/);
    assert.equal(made.body.session.status, 'working');
    assert.equal(made.body.session.cols, 120);
    const sid = made.body.session.id;
    const token = made.body.token;

    // Before notifications are on, nothing is delivered but nothing breaks.
    const sub = {
      endpoint: 'https://push.example/send/abc',
      keys: {
        p256dh: createECDH('prime256v1').generateKeys().toString('base64url'),
        auth: randomBytes(16).toString('base64url'),
      },
    };
    // Subscribing is for the signed-in page, never a bearer.
    assert.equal(
      (
        await t.json('/api/fleet/agents/push/subscribe', {
          bearer: cli,
          body: { subscription: sub },
        })
      ).status,
      401,
    );
    assert.equal(
      (
        await t.json('/api/fleet/agents/push/subscribe', {
          cookie: alice,
          body: { subscription: sub },
        })
      ).status,
      200,
    );

    const prompt = await t.json(`/api/fleet/agents/sessions/${sid}/prompts`, {
      bearer: token,
      body: {
        question: 'Do you want to proceed?',
        detail: 'Bash: rm -rf node_modules',
        choices: [
          { key: '1', label: 'Yes' },
          { key: '2', label: 'Yes, and don’t ask again' },
          { key: '3', label: 'No' },
        ],
      },
    });
    assert.equal(prompt.status, 201);
    assert.equal(prompt.body.kind, 'choice');
    const pid = prompt.body.id;
    await new Promise((r) => setTimeout(r, 50));
    const note = t.pushed.find((p) => p.payload.data?.prompt === pid);
    assert.ok(note, 'a push went out');
    assert.equal(note.payload.title, 'laptop needs you');
    assert.deepEqual(
      note.payload.data.actions.map((a) => a.action),
      ['c:1', 'c:2'],
    );
    assert.match(note.payload.data.token, /^pa_/);
    assert.equal(t.pushRequests.length, 1, 'one encrypted request to the push service');

    const listed = (await t.json('/api/fleet/agents/sessions', { cookie: alice })).body.sessions;
    assert.equal(listed[0].status, 'needs_input');
    assert.equal(listed[0].prompts[0].question, 'Do you want to proceed?');

    // The computer waits; the owner answers with a typed reply... no: a choice.
    const waiting = t.json(`/api/fleet/agents/prompts/${pid}?wait=10`, { bearer: token });
    await new Promise((r) => setTimeout(r, 100));
    assert.equal(
      (
        await t.json(`/api/fleet/agents/prompts/${pid}/answer`, {
          cookie: alice,
          body: { choice: '9' },
        })
      ).status,
      400,
    );
    const answered = await t.json(`/api/fleet/agents/prompts/${pid}/answer`, {
      cookie: alice,
      body: { choice: '1' },
    });
    assert.equal(answered.status, 200);
    assert.equal(answered.body.answer_label, 'Yes');
    const got = await waiting;
    assert.equal(got.body.status, 'answered');
    assert.equal(got.body.answer, '1');
    assert.equal(got.body.answered_via, 'web');
    // A second answer (two phones) loses; the push token cannot answer again either.
    assert.equal(
      (
        await t.json(`/api/fleet/agents/prompts/${pid}/answer`, {
          cookie: alice,
          body: { choice: '3' },
        })
      ).status,
      409,
    );
    assert.equal(
      (
        await t.json(`/api/fleet/agents/prompts/${pid}/answer`, {
          body: { choice: '3', token: note.payload.data.token },
        })
      ).status,
      409,
    );
    const session = (await t.json(`/api/fleet/agents/sessions/${sid}`, { cookie: alice })).body;
    assert.equal(session.status, 'working');

    // A typed answer reaches the computer once and is then wiped.
    const p2 = (
      await t.json(`/api/fleet/agents/sessions/${sid}/prompts`, {
        bearer: token,
        body: { question: 'Branch name?' },
      })
    ).body;
    assert.equal(p2.kind, 'text');
    await t.json(`/api/fleet/agents/prompts/${p2.id}/answer`, {
      cookie: alice,
      body: { text: 'feature/phone' },
    });
    assert.equal(
      (await t.json(`/api/fleet/agents/prompts/${p2.id}`, { bearer: token })).body.answer_text,
      'feature/phone',
    );
    assert.equal(
      (await t.json(`/api/fleet/agents/prompts/${p2.id}`, { bearer: token })).body.answer_text,
      null,
    );

    // A push button answers with its one-time token, no cookie.
    const p3 = (
      await t.json(`/api/fleet/agents/sessions/${sid}/prompts`, {
        bearer: token,
        body: { question: 'Proceed? [y/N]', kind: 'yesno' },
      })
    ).body;
    await new Promise((r) => setTimeout(r, 30));
    const p3note = t.pushed.find((p) => p.payload.data?.prompt === p3.id);
    assert.equal(
      (
        await t.json(`/api/fleet/agents/prompts/${p3.id}/answer`, {
          body: { choice: 'y', token: 'pa_wrong' },
        })
      ).status,
      404,
    );
    const viaPush = await t.json(`/api/fleet/agents/prompts/${p3.id}/answer`, {
      body: { choice: 'y', token: p3note.payload.data.token },
    });
    assert.equal(viaPush.status, 200);
    assert.equal(viaPush.body.answered_via, 'push');

    // Finished: status, files changed, and a "finished" push.
    const done = await t.json(`/api/fleet/agents/sessions/${sid}`, {
      bearer: token,
      method: 'PATCH',
      body: {
        status: 'finished',
        exit_code: 0,
        files_changed: 7,
        summary: 'Refactored the parser.',
      },
    });
    assert.equal(done.status, 200);
    assert.equal(done.body.files_changed, 7);
    await new Promise((r) => setTimeout(r, 30));
    assert.ok(
      t.pushed.some(
        (p) => p.payload.title === 'claude finished' && /7 files changed/.test(p.payload.body),
      ),
    );

    // Another account sees and answers nothing; a session token works only for its session.
    const bob = await t.user('bob');
    assert.equal((await t.json(`/api/fleet/agents/sessions/${sid}`, { cookie: bob })).status, 404);
    assert.deepEqual(
      (await t.json('/api/fleet/agents/sessions', { cookie: bob })).body.sessions,
      [],
    );
    const p4 = (
      await t.json(`/api/fleet/agents/sessions/${sid}/prompts`, {
        bearer: token,
        body: { question: 'again?' },
      })
    ).body;
    assert.equal(
      (
        await t.json(`/api/fleet/agents/prompts/${p4.id}/answer`, {
          cookie: bob,
          body: { text: 'x' },
        })
      ).status,
      404,
    );
    const bobCli = await t.oauthToken(bob);
    assert.equal(
      (await t.json(`/api/fleet/agents/prompts/${p4.id}`, { bearer: bobCli })).status,
      404,
    );
    assert.equal(
      (
        await t.json(`/api/fleet/agents/sessions/${sid}`, {
          bearer: bobCli,
          method: 'PATCH',
          body: { status: 'failed' },
        })
      ).status,
      404,
    );
  } finally {
    await t.close();
  }
});

test('agents: per-device keys, the Free plan covers one computer, Pro covers more', async () => {
  const t = await boot();
  try {
    const alice = await t.user('alice');
    const m1 = await t.joinMachine(alice, 'laptop');
    const m2 = await t.joinMachine(alice, 'desktop');
    const s1 = await t.json('/api/fleet/agents/sessions', {
      bearer: m1.agent_key,
      body: { command: 'codex', device: 'ignored' },
    });
    assert.equal(s1.status, 201);
    assert.equal(
      s1.body.session.device,
      'laptop',
      'a machine key names the session after its machine',
    );
    // The machine key may write to its own session only.
    assert.equal(
      (
        await t.json(`/api/fleet/agents/sessions/${s1.body.session.id}`, {
          bearer: m2.agent_key,
          method: 'PATCH',
          body: { status: 'failed' },
        })
      ).status,
      404,
    );
    // A machine key may list its owner's sessions (MCP list_sessions).
    assert.equal(
      (await t.json('/api/fleet/agents/sessions', { bearer: m1.agent_key })).body.sessions.length,
      1,
    );
    const over = await t.json('/api/fleet/agents/sessions', {
      bearer: m2.agent_key,
      body: { command: 'claude' },
    });
    assert.equal(over.status, 402);
    assert.equal(over.body.error.code, 'PLAN_LIMIT');
    const plan = (await t.json('/api/fleet/agents/plan', { cookie: alice })).body;
    assert.equal(plan.plan, 'free');
    assert.equal(plan.usage.devices.length, 1);
    // Buy Pro: a CoinPay checkout session, then its paid webhook (signed), once.
    assert.equal(
      (
        await t.json('/api/fleet/agents/checkout', {
          bearer: await t.oauthToken(alice),
          body: { offer: 'pro-30' },
        })
      ).status,
      401,
    );
    const checkout = await t.json('/api/fleet/agents/checkout', {
      cookie: alice,
      body: { offer: 'pro-30' },
    });
    assert.equal(checkout.status, 200);
    assert.equal(t.checkouts[0].amount, 9);
    assert.equal(t.checkouts[0].property, 'localhost');
    assert.equal(t.checkouts[0].metadata.kind, 'fleet-agents');
    const event = JSON.stringify({
      id: 'evt_1',
      type: 'payment.confirmed',
      data: {
        payment_id: 'p1',
        status: 'confirmed',
        amount_usd: 9,
        checkout_session_id: checkout.body.id,
        metadata: { kind: 'fleet-agents' },
      },
    });
    const bad = await t.http('/api/v1/coinpay/webhook', {
      body: event,
      headers: { 'X-CoinPay-Signature': 't=1,v1=00' },
    });
    assert.equal(bad.status, 401);
    for (let i = 0; i < 2; i++) {
      const ok = await t.http('/api/v1/coinpay/webhook', {
        body: event,
        headers: { 'X-CoinPay-Signature': signWebhook(event, SECRET) },
      });
      assert.equal(ok.status, 200);
    }
    const pro = (await t.json('/api/fleet/agents/plan', { cookie: alice })).body;
    assert.equal(pro.plan, 'pro');
    const days = (Date.parse(pro.paid_until) - Date.now()) / 86400000;
    assert.ok(days > 29 && days < 31, 'a replayed webhook adds nothing');
    assert.equal(
      (
        await t.json('/api/fleet/agents/sessions', {
          bearer: m2.agent_key,
          body: { command: 'claude' },
        })
      ).status,
      201,
    );
  } finally {
    await t.close();
  }
});

test('agents: share links are Pro, expire, watch only unless allowed to answer', async () => {
  const t = await boot();
  try {
    const alice = await t.user('alice');
    const cli = await t.oauthToken(alice);
    const { session, token } = (
      await t.json('/api/fleet/agents/sessions', {
        bearer: cli,
        body: { command: 'aider', device: 'box' },
      })
    ).body;
    assert.equal(
      (await t.json(`/api/fleet/agents/sessions/${session.id}/shares`, { cookie: alice, body: {} }))
        .status,
      402,
    );
    await t.store.agents.extendPlan(t.ids.get(alice), 30);
    const watch = (
      await t.json(`/api/fleet/agents/sessions/${session.id}/shares`, {
        cookie: alice,
        body: { hours: 500 },
      })
    ).body;
    assert.match(watch.url, /\/fleet\/s\/sh_/);
    assert.ok(
      Date.parse(watch.expires_at) - Date.now() <= 72 * 3600_000 + 1000,
      'capped at 72 hours',
    );
    const view = await t.json(`/api/fleet/agents/share/${watch.token}`);
    assert.equal(view.status, 200);
    assert.equal(view.body.session.cwd, '', 'a watcher does not see where it runs');
    const page = await t.http(`/fleet/s/${watch.token}`);
    assert.equal(page.status, 200);
    const p = (
      await t.json(`/api/fleet/agents/sessions/${session.id}/prompts`, {
        bearer: token,
        body: { question: 'Run tests?', kind: 'yesno' },
      })
    ).body;
    assert.equal(
      (
        await t.json(`/api/fleet/agents/share/${watch.token}/answer`, {
          body: { prompt: p.id, choice: 'y' },
        })
      ).status,
      403,
    );
    const helper = (
      await t.json(`/api/fleet/agents/sessions/${session.id}/shares`, {
        cookie: alice,
        body: { canAnswer: true },
      })
    ).body;
    const ans = await t.json(`/api/fleet/agents/share/${helper.token}/answer`, {
      body: { prompt: p.id, choice: 'y' },
    });
    assert.equal(ans.status, 200);
    assert.equal(ans.body.answered_via, 'share');
    await t.json(`/api/fleet/agents/shares/${watch.id}`, { cookie: alice, method: 'DELETE' });
    assert.equal((await t.json(`/api/fleet/agents/share/${watch.token}`)).status, 404);
    assert.equal((await t.http(`/fleet/s/${watch.token}`)).status, 404);
  } finally {
    await t.close();
  }
});

test('agents: the live relay carries output to viewers, keys and answers to the computer', async () => {
  const t = await boot();
  try {
    const alice = await t.user('alice');
    const cli = await t.oauthToken(alice);
    const { session, token } = (
      await t.json('/api/fleet/agents/sessions', {
        bearer: cli,
        body: { command: 'bash', device: 'box' },
      })
    ).body;
    const url = (p) => `ws://localhost:${t.port}/api/fleet/agents/sessions/${session.id}/${p}`;
    const open = (ws) =>
      new Promise((resolve, reject) => {
        ws.once('open', resolve);
        ws.once('error', reject);
        ws.once('unexpected-response', (_req, res) => reject(new Error(`HTTP ${res.statusCode}`)));
      });
    // Wrong credentials are refused before any upgrade.
    await assert.rejects(
      open(new WebSocket(url('attach'), { headers: { Authorization: 'Bearer fs_nope' } })),
      /404/,
    );
    await assert.rejects(open(new WebSocket(url('view'), { headers: { Origin: ORIGIN } })), /401/);
    const computer = new WebSocket(url('attach'), {
      headers: { Authorization: `Bearer ${token}` },
    });
    const fromServer = [];
    computer.on('message', (data, binary) =>
      fromServer.push(binary ? { keys: String(data) } : JSON.parse(String(data))),
    );
    await open(computer);
    computer.send(Buffer.from('$ hello\r\n'), { binary: true });
    await new Promise((r) => setTimeout(r, 50));
    const viewer = new WebSocket(url('view'), { headers: { Origin: ORIGIN, Cookie: alice } });
    const seen = [];
    viewer.on('message', (data, binary) =>
      seen.push(binary ? { out: String(data) } : JSON.parse(String(data))),
    );
    await open(viewer);
    await new Promise((r) => setTimeout(r, 50));
    assert.equal(seen[0].type, 'hello');
    assert.equal(seen[0].can_type, true);
    assert.equal(seen[1].out, '$ hello\r\n', 'the ring is replayed');
    assert.ok(
      fromServer.some((m) => m.type === 'redraw'),
      'the computer is asked to repaint',
    );
    computer.send(Buffer.from('more\r\n'), { binary: true });
    viewer.send(Buffer.from('ls\r'), { binary: true });
    await new Promise((r) => setTimeout(r, 50));
    assert.ok(seen.some((m) => m.out === 'more\r\n'));
    assert.ok(
      fromServer.some((m) => m.keys === 'ls\r'),
      'keystrokes reach the computer',
    );
    const p = (
      await t.json(`/api/fleet/agents/sessions/${session.id}/prompts`, {
        bearer: token,
        body: { question: 'Proceed? [y/N]', kind: 'yesno' },
      })
    ).body;
    await t.json(`/api/fleet/agents/prompts/${p.id}/answer`, {
      cookie: alice,
      body: { choice: 'n' },
    });
    await new Promise((r) => setTimeout(r, 50));
    const answer = fromServer.find((m) => m.type === 'answer');
    assert.equal(answer.prompt.answer, 'n');
    assert.ok(seen.some((m) => m.type === 'state' && m.event === 'prompt'));
    // Delivered over the socket: polling no longer returns it as new.
    assert.equal(
      (await t.json(`/api/fleet/agents/prompts/${p.id}`, { bearer: token })).body.answer_text,
      null,
    );
    // Another account cannot watch.
    const bob = await t.user('bob');
    await assert.rejects(
      open(new WebSocket(url('view'), { headers: { Origin: ORIGIN, Cookie: bob } })),
      /404/,
    );
    computer.close();
    viewer.close();
  } finally {
    await t.close();
  }
});

test('agents: pages, manifest, MCP-limit and hooks upsert', async () => {
  const t = await boot();
  try {
    const landing = await t.http('/fleet/agents');
    assert.equal(landing.status, 200);
    assert.match(await landing.text(), /in your pocket/);
    const alice = await t.user('alice');
    const page = await t.http('/fleet/agents', { cookie: alice });
    const html = await page.text();
    assert.match(html, /id="agents-data"/);
    assert.match(html, /fleet\/agents\.webmanifest/);
    assert.match(page.headers.get('permissions-policy'), /microphone=\(self\)/);
    const manifest = await (await t.http('/fleet/agents.webmanifest')).json();
    assert.equal(manifest.start_url, '/fleet/agents');
    assert.equal((await t.http('/vendor/xterm/xterm.js')).status, 200);
    // Hooks call with the same external id each time and get the same session back.
    const cli = await t.oauthToken(alice);
    const a = await t.json('/api/fleet/agents/sessions', {
      bearer: cli,
      body: { kind: 'claude', external_id: 'abc', device: 'box' },
    });
    const b = await t.json('/api/fleet/agents/sessions', {
      bearer: cli,
      body: { kind: 'claude', external_id: 'abc', device: 'box' },
    });
    assert.equal(a.status, 201);
    assert.equal(b.status, 200);
    assert.equal(a.body.session.id, b.body.session.id);
    assert.equal(b.body.token, null);
    // The account bearer may write to its own session (hooks have no session token).
    const p = await t.json(`/api/fleet/agents/sessions/${a.body.session.id}/prompts`, {
      bearer: cli,
      body: { question: 'Allow Bash?', kind: 'permission', source: 'hook' },
    });
    assert.equal(p.status, 201);
    assert.deepEqual(
      p.body.choices.map((c) => c.key),
      ['allow', 'deny'],
    );
    assert.equal(
      (
        await t.json(`/api/fleet/agents/prompts/${p.body.id}/answer`, {
          cookie: alice,
          body: { text: 'sure' },
        })
      ).status,
      400,
    );
    const closed = await t.json(`/api/fleet/agents/prompts/${p.body.id}/close`, {
      bearer: cli,
      body: { status: 'expired' },
    });
    assert.equal(closed.body.status, 'expired');
    const notify = await t.json('/api/fleet/agents/notify', {
      bearer: cli,
      body: { text: 'Build is green' },
    });
    assert.equal(notify.status, 200);
    assert.ok(t.pushed.some((x) => x.payload.body === 'Build is green'));
  } finally {
    await t.close();
  }
});
