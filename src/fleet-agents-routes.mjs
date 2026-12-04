// w3bs.org/fleet/agents: AI coding agents on your phone (see src/fleet-agents.mjs).
//
// HTTP: the CLI files sessions and prompts and waits for answers; the dashboard lists
// sessions and answers prompts; push subscriptions; share links; Pro checkout on CoinPay.
// WebSockets (src/server.mjs hands upgrades here before the screen relay):
//   /api/fleet/agents/sessions/<id>/attach  the computer (`w3bs fleet run`): terminal
//       output in, keystrokes and answers out. Bearer fs_ (that session's token).
//   /api/fleet/agents/sessions/<id>/view    a browser: the owner by session cookie (same
//       Origin), or a share link (?share=sh_...). Output is replayed from a 256 KB ring
//       kept in memory only; nothing a terminal printed is ever written to the database.
import express from 'express';
import { WebSocketServer } from 'ws';
import { dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  parseSubscription,
  pushSubject,
  sendPushToMany,
  vapidKeysFromEnv,
} from '@profullstack/notifications/server';
import { CoinPay, readWebhook, verifyWebhook } from '@profullstack/coinpay-onboard';
import { W3bsError } from './core.mjs';
import { bearerOf } from './auth-routes.mjs';
import { placeholderEmail } from './accounts.mjs';
import { AGENT_LIMITS, AGENT_OFFERS, AGENT_PLANS } from './fleet-agents.mjs';
import { escapeHtml as e } from './site.mjs';

const RING_BYTES = 256 * 1024;
const PING_EVERY = 25_000;
const TOUCH_EVERY = 30_000;
const MAX_VIEWERS = 8;
const MAX_BUFFERED = 4 * 1024 * 1024;
const MAX_INPUT = 64 * 1024; // keystrokes per viewer frame
const OPEN = 1;
const xtermDist = dirname(fileURLToPath(import.meta.resolve('@xterm/xterm/lib/xterm.js')));
const xtermCss = dirname(fileURLToPath(import.meta.resolve('@xterm/xterm/css/xterm.css')));

const fail = (code, message, status = 400) => new W3bsError(code, message, status);

export function coinpayBillingFromEnv(env = process.env) {
  const key = env.COINPAY_API_KEY;
  if (!key) return null;
  const base = String(env.COINPAY_API_URL || 'https://coinpayportal.com').replace(/\/api\/?$/, '');
  return {
    client: new CoinPay({ token: key, base }),
    webhookSecret: env.COINPAY_WEBHOOK_SECRET || null,
  };
}

export function mountFleetAgents(
  app,
  { store, origin, helpers, push = {}, billing = coinpayBillingFromEnv(), mailFrom } = {},
) {
  const { accountUser, currentUser, page, onMainHost } = helpers;
  const agents = store.agents;
  const fleet = store.fleet;
  const host = new URL(origin).hostname;
  const vapid = push.keys !== undefined ? push.keys : vapidKeysFromEnv();
  const subject = pushSubject(
    mailFrom ?? process.env.W3BS_MAIL_FROM ?? 'W3BS <hello@w3bs.org>',
    origin,
  );
  const pushFetch = push.fetch ?? fetch;
  const sent = push.sent ?? null; // tests read what was pushed

  // ------------------------------------------------------------ who is calling

  const owner = async (req) => {
    const user = await accountUser(req);
    if (!user) throw fail('SIGNED_OUT', 'Sign in first (w3bs login).', 401);
    return user;
  };
  // The browser only: buying and push subscriptions belong to a signed-in page.
  const browserOwner = async (req) => {
    if (bearerOf(req) || req.hostname !== host)
      throw fail('SIGNED_OUT', 'Sign in on w3bs.org first.', 401);
    const user = await currentUser(req);
    if (!user) throw fail('SIGNED_OUT', 'Sign in first.', 401);
    return user;
  };
  // A computer: its session token, its machine's agent key, or the owner's `w3bs login`.
  const writer = async (req, { allowSession = true } = {}) => {
    const key = bearerOf(req);
    if (allowSession && key?.startsWith('fs_')) return { sessionToken: key };
    if (key?.startsWith('fm_')) {
      const machine = await fleet.machineByKey(key);
      if (!machine) throw fail('UNKNOWN_MACHINE', 'This machine is not in a fleet.', 401);
      return { userId: machine.user_id, machine };
    }
    const user = await accountUser(req);
    if (!user) throw fail('SIGNED_OUT', 'Sign in first (w3bs login).', 401);
    return { userId: user.id, machine: null };
  };

  // ------------------------------------------------------------ live relay (memory)

  const wss = new WebSocketServer({ noServer: true, maxPayload: 1024 * 1024 });
  const live = new Map(); // session id -> { cli, viewers: Set, ring: Buffer[], size, userId }
  const liveOf = (id, userId) => {
    let l = live.get(id);
    if (!l) {
      l = { cli: null, viewers: new Set(), ring: [], size: 0, userId };
      live.set(id, l);
    }
    return l;
  };
  const sendWs = (ws, data, binary) => {
    if (ws.readyState !== OPEN) return;
    if (ws.bufferedAmount > MAX_BUFFERED) return ws.close(1013, 'The connection is too slow.');
    ws.send(data, { binary });
  };
  const toViewers = (l, data, binary = false) => {
    for (const v of l.viewers) sendWs(v.ws, data, binary);
  };
  const keepAlive = (ws) => {
    const timer = setInterval(() => ws.readyState === OPEN && ws.ping(), PING_EVERY);
    ws.on('close', () => clearInterval(timer));
  };
  const refuse = (socket, status, text) =>
    socket.end(`HTTP/1.1 ${status} ${text}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`);
  const accept = (req, socket, head) =>
    new Promise((resolve) => wss.handleUpgrade(req, socket, head, resolve));
  const cleanupLive = (id) => {
    const l = live.get(id);
    if (l && !l.cli && !l.viewers.size && !l.ring.length) live.delete(id);
  };

  async function attach(req, socket, head, sessionId) {
    const key = bearerOf(req);
    if (!key?.startsWith('fs_')) return refuse(socket, 401, 'Unauthorized');
    const row = await agents.writable({ sessionToken: key }, sessionId).catch(() => null);
    if (!row) return refuse(socket, 404, 'Not Found');
    const ws = await accept(req, socket, head);
    const l = liveOf(row.id, row.user_id);
    l.cli?.close(1000, 'Replaced by a newer connection.');
    l.cli = ws;
    l.allowInput = Boolean(Number(row.allow_input));
    keepAlive(ws);
    const touch = setInterval(() => agents.touch(row.id).catch(() => {}), TOUCH_EVERY);
    agents.touch(row.id).catch(() => {});
    toViewers(l, JSON.stringify({ type: 'computer', connected: true }));
    if (l.viewers.size) sendWs(ws, JSON.stringify({ type: 'redraw' }), false);
    // Answers given while the computer was away.
    for (const p of await agents.undelivered(row.id).catch(() => [])) {
      sendWs(ws, JSON.stringify({ type: 'answer', prompt: p }), false);
      await agents.markDelivered(p.id).catch(() => {});
    }
    ws.on('message', (data, binary) => {
      if (binary) {
        const chunk = Buffer.from(data);
        l.ring.push(chunk);
        l.size += chunk.length;
        while (l.size > RING_BYTES && l.ring.length > 1) l.size -= l.ring.shift().length;
        return toViewers(l, chunk, true);
      }
      let msg = {};
      try {
        msg = JSON.parse(String(data));
      } catch {}
      if (msg.type === 'size' && Number(msg.cols) && Number(msg.rows)) {
        l.cols = Number(msg.cols);
        l.rows = Number(msg.rows);
        toViewers(l, JSON.stringify({ type: 'size', cols: l.cols, rows: l.rows }));
        agents
          .updateSession({ sessionToken: key }, row.id, { cols: l.cols, rows: l.rows })
          .catch(() => {});
      }
    });
    ws.on('close', () => {
      clearInterval(touch);
      if (l.cli === ws) {
        l.cli = null;
        toViewers(l, JSON.stringify({ type: 'computer', connected: false }));
      }
      cleanupLive(row.id);
    });
    ws.on('error', () => ws.terminate());
  }

  async function view(req, socket, head, sessionId) {
    const url = new URL(req.url, 'http://x');
    const shareToken = url.searchParams.get('share');
    let session;
    let canType = false;
    let canAnswer = false;
    let share = null;
    if (shareToken) {
      share = await agents.shareByToken(shareToken);
      if (!share || share.session_id !== sessionId) return refuse(socket, 404, 'Not Found');
      session = await agents.sharedSession(share);
      canAnswer = share.can_answer;
    } else {
      if (req.headers.origin !== origin) return refuse(socket, 403, 'Forbidden');
      const user = await currentUser(req);
      if (!user) return refuse(socket, 401, 'Unauthorized');
      session = await agents.getSession(user.id, sessionId).catch(() => null);
      canType = Boolean(session?.allow_input);
      canAnswer = true;
    }
    if (!session) return refuse(socket, 404, 'Not Found');
    const ws = await accept(req, socket, head);
    const l = liveOf(session.id, share ? share.user_id : undefined);
    if (l.viewers.size >= MAX_VIEWERS)
      return ws.close(4429, 'Too many people are watching this session.');
    const viewer = { ws, canType, share };
    l.viewers.add(viewer);
    keepAlive(ws);
    sendWs(
      ws,
      JSON.stringify({
        type: 'hello',
        session,
        can_type: canType,
        can_answer: canAnswer,
        computer: Boolean(l.cli),
        cols: l.cols ?? session.cols,
        rows: l.rows ?? session.rows,
      }),
      false,
    );
    if (l.ring.length) sendWs(ws, Buffer.concat(l.ring), true);
    if (l.cli) sendWs(l.cli, JSON.stringify({ type: 'redraw' }), false);
    ws.on('message', (data, binary) => {
      if (!binary || !viewer.canType || !l.cli || data.length > MAX_INPUT) return;
      sendWs(l.cli, Buffer.from(data), true);
    });
    ws.on('close', () => {
      l.viewers.delete(viewer);
      cleanupLive(session.id);
    });
    ws.on('error', () => ws.terminate());
  }

  // Session and prompt changes go to whoever is watching, and to the computer.
  agents.on((event) => {
    const l = live.get(event.sessionId);
    if (event.type === 'answer' && l?.cli) {
      sendWs(l.cli, JSON.stringify({ type: 'answer', prompt: event.prompt }), false);
      agents.markDelivered(event.prompt.id).catch(() => {});
    }
    if (event.type === 'share-revoked')
      for (const l2 of live.values())
        for (const v of l2.viewers)
          if (v.share?.id === event.shareId) v.ws.close(4403, 'This share link was revoked.');
    if (event.type === 'deleted' && l) {
      for (const v of l.viewers) v.ws.close(4404, 'The session was deleted.');
      l.cli?.close(4404, 'The session was deleted.');
    }
    if (l && ['status', 'prompt', 'answer', 'closed'].includes(event.type))
      toViewers(
        l,
        JSON.stringify({
          type: 'state',
          event: event.type,
          status: event.session?.status ?? event.status,
          prompt: event.prompt ? { ...event.prompt, answer_text: null } : null,
          prompt_id: event.promptId ?? null,
        }),
      );
    // Web push: the owner's phones.
    if (event.type === 'prompt') notifyPrompt(event).catch(() => {});
    if (
      event.type === 'status' &&
      ['finished', 'failed'].includes(event.status) &&
      event.previous !== event.status
    )
      notifyFinished(event).catch(() => {});
  });

  // ------------------------------------------------------------ push

  async function pushTo(userId, payload) {
    if (!vapid) return { sent: 0, reason: 'Push is not configured on this server.' };
    if (!agents.pushAllowed(userId))
      return { sent: 0, reason: 'Too many notifications this minute.' };
    const subs = await agents.pushTargets(userId);
    if (sent) sent.push({ userId, payload, to: subs.length });
    if (!subs.length)
      return { sent: 0, reason: 'No phone has notifications on. Turn them on at /fleet/agents.' };
    const results = await sendPushToMany(subs, payload, {
      keys: vapid,
      subject,
      urgency: 'high',
      ttl: 3600,
      fetch: pushFetch,
      onGone: (endpoint) => agents.dropPush(endpoint),
    });
    for (const r of results) if (r.sent) await agents.pushOk(r.endpoint).catch(() => {});
    const errors = results.filter((r) => r.error).map((r) => r.error);
    if (errors.length) process.stderr.write(`fleet agents push: ${errors[0]}\n`);
    return { sent: results.filter((r) => r.sent).length, of: subs.length };
  }
  async function notifyPrompt({ userId, sessionId, prompt, session, actionToken }) {
    const buttons = prompt.choices
      .slice(0, 2)
      .map((c) => ({ action: `c:${c.key}`, title: c.label.slice(0, 30) }));
    await pushTo(userId, {
      title: `${session?.device ?? 'Your computer'} needs you`,
      body: `${session?.title ? `${session.title}: ` : ''}${prompt.question}`.slice(0, 300),
      url: `/fleet/agents/${sessionId}`,
      tag: sessionId,
      data: {
        kind: 'prompt',
        prompt: prompt.id,
        token: actionToken,
        actions: buttons,
        typed: prompt.kind === 'text',
      },
    });
  }
  async function notifyFinished({ userId, sessionId, session }) {
    const files =
      session?.files_changed != null
        ? ` · ${session.files_changed} file${session.files_changed === 1 ? '' : 's'} changed`
        : '';
    const how = session?.status === 'failed' ? 'stopped' : 'finished';
    await pushTo(userId, {
      title: `${session?.title ?? 'Agent'} ${how}`,
      body: `${session?.device ?? ''}${files}${session?.summary ? `\n${session.summary}` : ''}`.slice(
        0,
        300,
      ),
      url: `/fleet/agents/${sessionId}`,
      tag: sessionId,
      data: { kind: 'finished' },
    });
  }

  // ------------------------------------------------------------ the computer's API

  app.post('/api/fleet/agents/sessions', async (req, res) => {
    const who = await writer(req, { allowSession: false });
    const { session, token, reused } = await agents.createSession(who, req.body ?? {});
    res.status(reused ? 200 : 201).json({
      session,
      token,
      url: `${origin}/fleet/agents/${session.id}`,
      attach: `${origin.replace(/^http/, 'ws')}/api/fleet/agents/sessions/${session.id}/attach`,
    });
  });
  app.patch('/api/fleet/agents/sessions/:id', async (req, res) =>
    res.json(await agents.updateSession(await writer(req), req.params.id, req.body ?? {})),
  );
  app.post('/api/fleet/agents/sessions/:id/prompts', async (req, res) =>
    res
      .status(201)
      .json(await agents.createPrompt(await writer(req), req.params.id, req.body ?? {})),
  );
  app.get('/api/fleet/agents/prompts/:id', async (req, res) => {
    const wait = Math.min(Math.max(Number(req.query.wait) || 0, 0), 25) * 1000;
    res.json(await agents.waitPrompt(await writer(req), req.params.id, { waitMs: wait }));
  });
  app.post('/api/fleet/agents/prompts/:id/close', async (req, res) =>
    res.json(await agents.closePrompt(await writer(req), req.params.id, req.body ?? {})),
  );
  // notify(text): a push to the owner's phones, from the computer.
  app.post('/api/fleet/agents/notify', async (req, res) => {
    const who = await writer(req);
    const sessionId = req.body?.session_id ? String(req.body.session_id) : null;
    let userId = who.userId;
    let session = null;
    if (sessionId) {
      const row = await agents.writable(who, sessionId);
      userId = row.user_id;
      session = row;
    } else if (!userId) throw fail('BAD_REQUEST', 'session_id is required with a session token.');
    const text = String(req.body?.text ?? '')
      .slice(0, 500)
      .trim();
    if (!text) throw fail('BAD_REQUEST', 'Say something: text is empty.');
    const result = await pushTo(userId, {
      title: String(req.body?.title ?? session?.title ?? 'Your agent').slice(0, 80),
      body: text,
      url: session ? `/fleet/agents/${session.id}` : '/fleet/agents',
      tag: session?.id,
      data: { kind: 'notify' },
    });
    res.json(result);
  });

  // ------------------------------------------------------------ the owner's API

  // The list: the owner, or one of the owner's machines (the MCP list_sessions tool).
  app.get('/api/fleet/agents/sessions', async (req, res) =>
    res.json({
      sessions: await agents.listSessions((await writer(req, { allowSession: false })).userId, {
        status: req.query.status ? String(req.query.status) : undefined,
        limit: req.query.limit,
      }),
    }),
  );
  app.get('/api/fleet/agents/sessions/:id', async (req, res) =>
    res.json(await agents.getSession((await owner(req)).id, req.params.id)),
  );
  app.delete('/api/fleet/agents/sessions/:id', async (req, res) =>
    res.json(await agents.deleteSession((await owner(req)).id, req.params.id)),
  );
  // Answer: the owner (browser or `w3bs login`), or a push button's one-time token.
  app.post('/api/fleet/agents/prompts/:id/answer', async (req, res) => {
    const token = req.body?.token;
    if (typeof token === 'string' && token.startsWith('pa_'))
      return res.json(await agents.answer({ actionToken: token }, req.params.id, req.body));
    const user = await owner(req);
    res.json(
      await agents.answer(
        { userId: user.id, via: bearerOf(req) ? 'cli' : 'web' },
        req.params.id,
        req.body ?? {},
      ),
    );
  });
  app.get('/api/fleet/agents/plan', async (req, res) => {
    const user = await owner(req);
    res.json({
      ...(await agents.plan(user.id)),
      usage: await agents.usage(user.id),
      plans: AGENT_PLANS,
      offers: AGENT_OFFERS,
      checkout: Boolean(billing),
      checkouts: await agents.checkouts(user.id),
    });
  });

  // Push subscriptions (the signed-in page only).
  app.get('/api/fleet/agents/push/key', (_req, res) =>
    res.json(
      vapid
        ? { publicKey: vapid.publicKey }
        : { publicKey: null, error: 'Push is not configured on this server' },
    ),
  );
  app.post('/api/fleet/agents/push/subscribe', async (req, res) => {
    const user = await browserOwner(req);
    const sub = parseSubscription(req.body?.subscription ?? req.body);
    if (!sub) throw fail('BAD_SUBSCRIPTION', 'That push subscription is not valid.');
    res.json(
      await agents.savePush(
        user.id,
        sub,
        req.body?.label ?? String(req.headers['user-agent'] ?? '').slice(0, 80),
      ),
    );
  });
  app.delete('/api/fleet/agents/push/subscribe', async (req, res) => {
    const user = await browserOwner(req);
    res.json(await agents.removePush(user.id, req.body?.endpoint));
  });
  app.post('/api/fleet/agents/push/test', async (req, res) => {
    const user = await owner(req);
    res.json(
      await pushTo(user.id, {
        title: 'W3BS Agents',
        body: 'Notifications work. You will hear from your agents here.',
        url: '/fleet/agents',
        data: { kind: 'test' },
      }),
    );
  });

  // Share links (Pro).
  app.post('/api/fleet/agents/sessions/:id/shares', async (req, res) => {
    const user = await owner(req);
    const share = await agents.createShare(user.id, req.params.id, {
      hours: req.body?.hours,
      canAnswer: req.body?.canAnswer === true,
    });
    res.status(201).json({ ...share, url: `${origin}/fleet/s/${share.token}` });
  });
  app.get('/api/fleet/agents/sessions/:id/shares', async (req, res) =>
    res.json({ shares: await agents.shares((await owner(req)).id, req.params.id) }),
  );
  app.delete('/api/fleet/agents/shares/:id', async (req, res) =>
    res.json(await agents.revokeShare((await owner(req)).id, req.params.id)),
  );
  const shareOr404 = async (token) => {
    const share = await agents.shareByToken(token);
    if (!share) throw fail('NOT_FOUND', 'This link has expired or was revoked.', 404);
    return share;
  };
  app.get('/api/fleet/agents/share/:token', async (req, res) => {
    const share = await shareOr404(req.params.token);
    res.json({
      session: await agents.sharedSession(share),
      can_answer: share.can_answer,
      expires_at: share.expires_at,
    });
  });
  app.post('/api/fleet/agents/share/:token/answer', async (req, res) => {
    const share = await shareOr404(req.params.token);
    res.json(await agents.answer({ share }, String(req.body?.prompt ?? ''), req.body ?? {}));
  });

  // ------------------------------------------------------------ Pro on CoinPay

  app.post('/api/fleet/agents/checkout', async (req, res) => {
    const user = await browserOwner(req);
    if (!billing) throw fail('NOT_ENABLED', 'Checkout is not set up on this server yet.', 503);
    const offerId = String(req.body?.offer ?? 'pro-30');
    const offer = AGENT_OFFERS[offerId];
    if (!offer) throw fail('BAD_OFFER', 'Unknown offer.');
    const session = await billing.client.createCheckoutSession({
      amount: offer.amountUsd,
      currency: 'USD',
      description: `W3BS Fleet Agents ${offer.label} for @${user.username}`,
      customerEmail: user.email ?? placeholderEmail(user.id),
      accountId: user.id,
      property: host,
      metadata: { kind: 'fleet-agents', offer: offerId, user_id: user.id },
      successUrl: `${origin}/fleet/agents?paid={CHECKOUT_SESSION_ID}#plan`,
      cancelUrl: `${origin}/fleet/agents#plan`,
      expiresInMinutes: 60,
    });
    await agents.recordCheckout(user.id, {
      id: session.id,
      offer: offerId,
      amountUsd: offer.amountUsd,
      days: offer.days,
      url: session.url,
    });
    res.json({ id: session.id, url: session.url, methods: session.methods });
  });
  // The page asks after CoinPay sends the buyer back, in case the webhook is slow.
  app.post('/api/fleet/agents/checkout/:id/check', async (req, res) => {
    const user = await owner(req);
    const row = await agents.checkoutOf(user.id, req.params.id);
    if (!row) throw fail('NOT_FOUND', 'No such checkout.', 404);
    if (row.status !== 'paid' && billing) {
      const state = await billing.client.checkoutSession(row.id).catch(() => null);
      if (
        state &&
        (state.paidAt || ['paid', 'completed', 'confirmed'].includes(String(state.status)))
      )
        await agents.checkoutPaid(row.id);
    }
    res.json({
      ...(await agents.plan(user.id)),
      checkout: (await agents.checkoutOf(user.id, row.id)).status,
    });
  });
  app.post('/api/v1/coinpay/webhook', async (req, res) => {
    if (!billing?.webhookSecret) throw fail('NOT_ENABLED', 'Not set up.', 503);
    const raw = req.rawBody ?? '';
    if (!verifyWebhook(raw, req.headers['x-coinpay-signature'], billing.webhookSecret))
      throw fail('BAD_SIGNATURE', 'Signature check failed.', 401);
    const event = readWebhook(JSON.parse(raw));
    if (event.paid && event.checkoutSessionId && event.metadata?.kind === 'fleet-agents') {
      const result = await agents.checkoutPaid(event.checkoutSessionId);
      return res.json({ received: true, settled: Boolean(result.found) });
    }
    res.json({ received: true, settled: false });
  });

  // ------------------------------------------------------------ pages

  const PAGE_PERMISSIONS = 'camera=(), microphone=(self), geolocation=()';
  const withCsp = (res, { inlineStyles = false } = {}) => {
    res.set('Permissions-Policy', PAGE_PERMISSIONS);
    if (inlineStyles)
      res.set(
        'Content-Security-Policy',
        String(res.get('Content-Security-Policy')).replace(
          "style-src 'self'",
          "style-src 'self' 'unsafe-inline'",
        ),
      );
  };
  app.use(
    '/vendor/xterm',
    express.static(xtermDist, { maxAge: '1d', index: false, fallthrough: false }),
  );
  app.use(
    '/vendor/xterm-css',
    express.static(xtermCss, { maxAge: '1d', index: false, fallthrough: false }),
  );
  app.get('/fleet/agents.webmanifest', (_req, res) =>
    res.type('application/manifest+json').send(
      JSON.stringify({
        id: '/fleet/agents',
        name: 'W3BS Agents',
        short_name: 'Agents',
        description:
          'Your AI coding agents on your phone: answer them, watch them, get told when they finish.',
        start_url: '/fleet/agents',
        scope: '/fleet/',
        display: 'standalone',
        background_color: '#f6f4ed',
        theme_color: '#f6f4ed',
        icons: [
          { src: '/assets/mark.svg', sizes: 'any', type: 'image/svg+xml', purpose: 'any maskable' },
        ],
      }),
    ),
  );

  const dataScript = (id, value) =>
    `<script type="application/json" id="${id}">${JSON.stringify(value).replaceAll('<', '\\u003c')}</script>`;

  app.get('/fleet/agents', onMainHost, async (req, res) => {
    const user = await currentUser(req);
    withCsp(res);
    if (!user)
      return page(res, {
        title: 'Agents on your phone',
        active: '/fleet',
        track: true,
        robots: '',
        canonical: `${origin}/fleet/agents`,
        description:
          'Your AI coding agents on your phone: one tap to answer Claude Code, Codex, Gemini CLI or Aider, watch the live terminal, get told when it finishes.',
        content: agentsLanding(),
      });
    const [plan, usage, sessions] = await Promise.all([
      agents.plan(user.id),
      agents.usage(user.id),
      agents.listSessions(user.id),
    ]);
    page(res, {
      title: 'Agents',
      active: '/fleet',
      manifest: '/fleet/agents.webmanifest',
      scripts: '<script type="module" src="/assets/fleet-agents.js"></script>',
      content: `<section class="page-head compact agents-head"><div class="eyebrow">W3BS FLEET · AGENTS</div><h1>Your <em>agents.</em></h1><p>Every AI agent you started with <code>w3bs fleet run</code>, Claude Code hooks or the MCP tool, on every computer, for @${e(user.username)}. Answer a waiting question with one tap.</p><div class="agents-toolbar"><button class="button primary" type="button" id="agents-push">Turn on notifications</button><button class="button" type="button" id="agents-install" hidden>Install app</button><a class="text-link" href="/fleet">Machines →</a></div><p class="form-status" id="agents-push-status" role="status" aria-live="polite"></p></section>${dataScript('agents-data', { sessions, plan, usage, offers: AGENT_OFFERS, plans: AGENT_PLANS, checkout: Boolean(billing) })}<section class="agents-groups" id="agents-list" aria-live="polite"></section><section class="inspector-panel agents-start"><h3>Start an agent</h3><p>On your computer (install once: <code>curl -fsSL https://w3bs.org/install.sh | sh</code>, then <code>w3bs login</code>):</p><pre class="instructions">w3bs fleet run claude            # any program: codex, gemini, aider, bash…
w3bs fleet claude on             # Claude Code permission prompts come here
claude mcp add w3bs-fleet -- w3bs fleet mcp   # agents can ask you and wait</pre><p class="muted"><a class="inline-link" href="/docs/fleet-agents.md">How it works</a> · <a class="inline-link" href="/docs/fleet-agents-roadmap.md">What is next</a></p></section><section class="inspector-panel agents-plan" id="plan"><h3>Plan</h3><div id="agents-plan"></div></section>`,
    });
  });

  const sessionPage = (res, { title, data }) => {
    withCsp(res, { inlineStyles: true });
    page(res, {
      title,
      active: '/fleet',
      manifest: '/fleet/agents.webmanifest',
      scripts:
        '<link rel="stylesheet" href="/vendor/xterm-css/xterm.css"><script src="/vendor/xterm/xterm.js" defer></script><script type="module" src="/assets/fleet-session.js"></script>',
      content: `<section class="session-bar"><a class="inline-link" href="${data.share ? '/fleet/agents' : '/fleet/agents'}">\u2190 Agents</a><h1 id="session-title">${e(title)}</h1><span class="pill" id="session-state">Connecting\u2026</span><span class="muted" id="session-meta"></span></section>${dataScript('session-data', data)}<section class="session-prompt" id="session-prompt" hidden aria-live="assertive"></section><section class="session-about" id="session-about" hidden></section><div class="session-term-wrap" id="session-term-wrap"><div class="session-term" id="session-term"></div></div><div class="session-keys" id="session-keys" hidden><button type="button" data-key="esc">Esc</button><button type="button" data-key="tab">Tab</button><button type="button" data-key="up">\u2191</button><button type="button" data-key="down">\u2193</button><button type="button" data-key="enter">Enter</button><button type="button" data-key="ctrlc">Ctrl-C</button><form id="session-type" class="session-type"><input name="text" autocomplete="off" spellcheck="false" placeholder="Type, then Send"><button type="submit">Send</button></form></div><p class="screen-message" id="session-message" role="status" aria-live="polite"></p>${data.share ? '' : '<details class="session-share" id="session-share"><summary>Share a view-only link</summary><form class="auth-form inline" data-form="share"><label class="input-label" for="share-hours">Expires after (hours)</label><input id="share-hours" name="hours" type="number" min="1" max="' + AGENT_LIMITS.shareMaxHours + '" value="' + AGENT_LIMITS.shareDefaultHours + '"><label class="consent"><input type="checkbox" name="canAnswer" value="1"> Let the holder answer questions too (never type)</label><button class="button" type="submit">Make link</button><p class="form-status" role="status" aria-live="polite"></p></form><div id="share-list"></div></details>'}`,
    });
  };
  app.get('/fleet/agents/:id', onMainHost, async (req, res) => {
    const user = await currentUser(req);
    if (!user)
      return res.redirect(
        302,
        `/login?next=${encodeURIComponent(`/fleet/agents/${req.params.id}`)}`,
      );
    const session = await agents.getSession(user.id, req.params.id).catch(() => null);
    if (!session)
      return page(
        res,
        {
          title: 'Not found',
          content:
            '<section class="page-head compact"><h1>No such session.</h1><p><a class="inline-link" href="/fleet/agents">Back to your agents</a></p></section>',
        },
        404,
      );
    sessionPage(res, { title: session.title, data: { session, share: null } });
  });
  app.get('/fleet/s/:token', onMainHost, async (req, res) => {
    const share = await agents.shareByToken(req.params.token);
    const session = share && (await agents.sharedSession(share));
    if (!session)
      return page(
        res,
        {
          title: 'Link expired',
          content:
            '<section class="page-head compact"><h1>This link has expired.</h1><p>Share links last up to three days and can be revoked by their owner.</p></section>',
        },
        404,
      );
    res.set('Referrer-Policy', 'no-referrer');
    sessionPage(res, {
      title: session.title,
      data: {
        session,
        share: {
          token: req.params.token,
          can_answer: share.can_answer,
          expires_at: share.expires_at,
        },
      },
    });
  });

  const timer = setInterval(() => agents.prune().catch(() => {}), 3600_000);
  timer.unref?.();

  const ROUTES = [
    [/^\/api\/fleet\/agents\/sessions\/(as_[A-Za-z0-9_-]{16})\/attach$/, attach],
    [/^\/api\/fleet\/agents\/sessions\/(as_[A-Za-z0-9_-]{16})\/view$/, view],
  ];
  return {
    upgrade(req, socket, head) {
      const url = new URL(req.url, 'http://x');
      const hostname = String(req.headers.host || '')
        .replace(/:\d+$/, '')
        .toLowerCase();
      for (const [pattern, handler] of ROUTES) {
        const match = pattern.exec(url.pathname);
        if (!match) continue;
        if (hostname !== host) {
          refuse(socket, 403, 'Forbidden');
          return true;
        }
        socket.on('error', () => socket.destroy());
        handler(req, socket, head, match[1]).catch((error) => {
          process.stderr.write(`fleet agents: ${url.pathname}: ${error?.stack || error}\n`);
          socket.destroy();
        });
        return true;
      }
      return false;
    },
    pushTo,
    close() {
      clearInterval(timer);
      for (const l of live.values()) {
        l.cli?.terminate();
        for (const v of l.viewers) v.ws.terminate();
      }
      live.clear();
    },
  };
}

// The signed-out /fleet/agents: what it is, what it costs.
export function agentsLanding() {
  const F = AGENT_PLANS.free;
  const P = AGENT_PLANS.pro;
  const o30 = AGENT_OFFERS['pro-30'];
  const o365 = AGENT_OFFERS['pro-365'];
  return `<section class="hero fleet-hero agents-hero" aria-labelledby="agents-title"><div class="hero-copy"><div class="eyebrow"><span class="status-dot"></span> W3BS FLEET · AGENTS</div><h1 id="agents-title">Your coding agents, <em>in your pocket.</em></h1><p class="hero-sub">Claude Code asks “Do you want to proceed?” Your phone buzzes. One tap.</p><p class="hero-body">Run any AI coding agent through <code>w3bs fleet run</code>: Claude Code, Codex CLI, Gemini CLI, Aider or a plain shell. It works in your terminal exactly as before, and w3bs.org/fleet/agents shows every session on every computer: who needs you, who is working, who finished and what changed. Answer from the lock screen, type or speak a reply, or open the live terminal.</p><div class="actions"><a class="button primary" href="/signup?next=%2Ffleet%2Fagents">Start free <span aria-hidden="true">↗</span></a><a class="text-link" href="/login?next=%2Ffleet%2Fagents">Sign in <span aria-hidden="true">→</span></a></div><div class="hero-note"><span class="status-dot"></span> Free for one computer. No card.</div></div><div class="terminal fleet-terminal"><div class="terminal-tabs"><span class="terminal-title">on your computer</span></div><pre class="instructions">curl -fsSL https://w3bs.org/install.sh | sh
w3bs login
w3bs fleet run claude</pre><div class="terminal-result"><span class="terminal-label">ON YOUR PHONE</span><code>dev-laptop needs you</code><span>Do you want to proceed?</span><span class="terminal-muted">[ Yes ]  [ No ]</span></div></div></section>
<section class="section" aria-labelledby="agents-what"><div class="section-heading"><div><div class="eyebrow">WHAT YOU GET</div><h2 id="agents-what">Leave the desk.<br>Keep shipping.</h2></div><p>Made for people who run long agent sessions and do not want to babysit a terminal.</p></div><div class="principle-grid"><article><span class="card-index">01 / NEEDS YOU</span><h3>One-tap answers.</h3><p>Permission questions, yes/no and numbered choices become buttons in a push notification (Yes and No right on Android, tap-through on iPhone with the app on your Home Screen). Typed or spoken answers work too.</p></article><article><span class="card-index">02 / DASHBOARD</span><h3>Every agent at a glance.</h3><p>Needs you, working for 12 minutes, finished with 7 files changed. Across all your computers, in an app you install from the browser.</p></article><article><span class="card-index">03 / LIVE</span><h3>The real terminal.</h3><p>Open any session and see exactly what the agent sees, live. Send keys when you need to. Nothing it prints is stored: the view lives in memory and is gone when you close it.</p></article><article><span class="card-index">04 / CLAUDE CODE</span><h3>Hooks, not hacks.</h3><p><code>w3bs fleet claude on</code> routes Claude Code permission requests to your phone with Allow and Deny, and tells you when Claude stops and how many files changed.</p></article><article><span class="card-index">05 / MCP</span><h3>Agents can ask you.</h3><p><code>claude mcp add w3bs-fleet -- w3bs fleet mcp</code> gives any MCP agent <code>ask_human</code>, <code>notify</code> and <code>list_sessions</code>. It asks, your phone buzzes, it waits for your answer.</p></article><article><span class="card-index">06 / YOURS</span><h3>Only you answer.</h3><p>Each computer has its own key. Answers come only from your signed-in account or a link you shared, which expires. Third-party apps that sign in with W3BS cannot act for you.</p></article></div></section>
<section class="section" aria-labelledby="agents-price"><div class="section-heading"><div><div class="eyebrow">PRICING</div><h2 id="agents-price">Free to start.<br>Pro when you scale.</h2></div><p>Pay with crypto or PayPal through CoinPay. No subscription to cancel: each purchase adds days to Pro.</p></div><div class="principle-grid"><article><span class="card-index">FREE</span><h3>$0</h3><p>${F.devices} computer, push notifications, the dashboard and live terminal, ${F.historyDays} days of history, ${F.askHumanPerMonth} ask_human questions a month.</p></article><article><span class="card-index">PRO</span><h3>$${o30.amountUsd} / 30 days</h3><p>Up to ${P.devices} computers, ${P.historyDays} days of history, view-only share links that expire, ${P.askHumanPerMonth.toLocaleString('en-US')} ask_human questions a month. Or $${o365.amountUsd} for a year.</p></article><article><span class="card-index">FLEET</span><h3>Still free</h3><p>Server monitoring, Run commands and screens on <a href="/fleet">w3bs.org/fleet</a> stay free. <a href="/pricing">Every limit</a>.</p></article></div></section>`;
}
