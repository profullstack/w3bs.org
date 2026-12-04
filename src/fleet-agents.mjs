// W3BS Fleet Agents: your AI coding agents (Claude Code, Codex, Gemini CLI, Aider, any
// terminal program) on your phone. A session is one agent run on one of your computers:
//
//   - `w3bs fleet run claude` runs the program in a local pty as usual and mirrors it here;
//     the CLI spots "needs input" prompts (permission questions, y/n, numbered choices)
//     and files them as prompts.
//   - `w3bs fleet claude on` installs Claude Code hooks that file permission requests as
//     prompts and report when Claude finishes and how many files changed.
//   - `w3bs fleet mcp` gives an agent ask_human / notify / list_sessions tools.
//
// A prompt is answered once, by the owner (signed-in browser, a push notification action
// carrying that prompt's one-time token) or by a share link that was made with answer
// permission. Typed answers are kept only until the computer picks them up.
//
// Who may write to a session: whoever created it (its `fs_` session token), the machine's
// own agent key (`fm_`, when the session runs on a joined machine) or the owner's
// `w3bs login` bearer. Third-party OAuth tokens never count (see accountUser).
//
// Plans: Free covers one computer; Pro (paid through CoinPay hosted checkout) covers more
// computers, longer history, share links and more ask_human calls. The numbers live in
// AGENT_PLANS and /pricing reads them from here.
import { createHash, randomBytes, timingSafeEqual } from 'node:crypto';
import { W3bsError } from './core.mjs';

const tables = (dialect) => `
  CREATE TABLE IF NOT EXISTS fleet_agent_sessions (id TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, machine_id TEXT, device TEXT NOT NULL, device_key TEXT NOT NULL, kind TEXT NOT NULL, title TEXT NOT NULL, command TEXT NOT NULL, cwd TEXT NOT NULL, external_id TEXT, token_hash TEXT NOT NULL, status TEXT NOT NULL, exit_code INTEGER, files_changed INTEGER, summary TEXT NOT NULL, allow_input INTEGER NOT NULL, term_cols INTEGER NOT NULL, term_rows INTEGER NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, seen_at TEXT NOT NULL, finished_at TEXT, needs_since TEXT);
  CREATE INDEX IF NOT EXISTS fleet_agent_sessions_user ON fleet_agent_sessions(user_id, updated_at);
  CREATE INDEX IF NOT EXISTS fleet_agent_sessions_external ON fleet_agent_sessions(user_id, external_id);
  CREATE TABLE IF NOT EXISTS fleet_agent_prompts (id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES fleet_agent_sessions(id) ON DELETE CASCADE, user_id TEXT NOT NULL, source TEXT NOT NULL, kind TEXT NOT NULL, question TEXT NOT NULL, detail TEXT NOT NULL, choices TEXT NOT NULL, status TEXT NOT NULL, answer TEXT, answer_text TEXT, answered_via TEXT, delivered INTEGER NOT NULL, action_token_hash TEXT NOT NULL, created_at TEXT NOT NULL, answered_at TEXT, expires_at TEXT NOT NULL);
  CREATE INDEX IF NOT EXISTS fleet_agent_prompts_session ON fleet_agent_prompts(session_id, created_at);
  CREATE INDEX IF NOT EXISTS fleet_agent_prompts_user ON fleet_agent_prompts(user_id, created_at);
  CREATE TABLE IF NOT EXISTS fleet_push_subscriptions (endpoint TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, p256dh TEXT NOT NULL, auth TEXT NOT NULL, label TEXT NOT NULL, created_at TEXT NOT NULL, last_ok_at TEXT);
  CREATE INDEX IF NOT EXISTS fleet_push_subscriptions_user ON fleet_push_subscriptions(user_id);
  CREATE TABLE IF NOT EXISTS fleet_agent_shares (id TEXT PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, session_id TEXT NOT NULL REFERENCES fleet_agent_sessions(id) ON DELETE CASCADE, can_answer INTEGER NOT NULL, created_at TEXT NOT NULL, expires_at TEXT NOT NULL, revoked_at TEXT);
  CREATE INDEX IF NOT EXISTS fleet_agent_shares_session ON fleet_agent_shares(session_id);
  CREATE TABLE IF NOT EXISTS fleet_agent_plans (user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE, plan TEXT NOT NULL, paid_until TEXT NOT NULL, updated_at TEXT NOT NULL);
  CREATE TABLE IF NOT EXISTS fleet_agent_checkouts (id TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, offer TEXT NOT NULL, amount_usd ${dialect === 'postgres' ? 'NUMERIC' : 'REAL'} NOT NULL, days INTEGER NOT NULL, status TEXT NOT NULL, url TEXT NOT NULL, created_at TEXT NOT NULL, paid_at TEXT);
  CREATE INDEX IF NOT EXISTS fleet_agent_checkouts_user ON fleet_agent_checkouts(user_id, created_at);`;
export const AGENTS_SCHEMA = { sqlite: tables('sqlite'), postgres: tables('postgres') };

// The plans /pricing and /fleet/agents state. Change them here and the pages follow.
export const AGENT_PLANS = {
  free: {
    label: 'Free',
    devices: 1, // computers with agent sessions in the last 30 days
    historyDays: 7,
    shareLinks: false,
    askHumanPerMonth: 100,
  },
  pro: {
    label: 'Pro',
    devices: 10,
    historyDays: 90,
    shareLinks: true,
    askHumanPerMonth: 10000,
  },
};
// What Pro costs. CoinPay takes crypto or PayPal; each purchase adds its days to Pro.
export const AGENT_OFFERS = {
  'pro-30': { label: 'Pro, 30 days', amountUsd: 9, days: 30 },
  'pro-365': { label: 'Pro, 1 year', amountUsd: 90, days: 365 },
};
export const AGENT_LIMITS = {
  sessionsPerHour: 120, // new sessions per account
  promptsPerMinute: 30, // new prompts per account
  answersPerMinute: 60, // answers per account (and per share link)
  pushPerMinute: 20, // notifications per account
  sharesPerHour: 20,
  shareMaxHours: 72,
  shareDefaultHours: 24,
  promptMinutes: 60 * 24, // an unanswered prompt expires after a day
  questionChars: 2000,
  detailChars: 4000,
  choices: 9,
  choiceChars: 120,
  answerChars: 4000,
  summaryChars: 1000,
  titleChars: 200,
  lostAfterSeconds: 180, // a running session with no word from its computer reads as lost
  pushSubscriptions: 10, // per account
};
export const SESSION_KINDS = ['run', 'claude', 'mcp'];
export const SESSION_STATES = ['working', 'needs_input', 'finished', 'failed'];
const PROMPT_KINDS = ['choice', 'yesno', 'text', 'permission'];
const SOURCES = ['run', 'hook', 'mcp'];

const random = (bytes = 32) => randomBytes(bytes).toString('base64url');
const sha256 = (value) => createHash('sha256').update(value).digest('hex');
const nowIso = () => new Date().toISOString();
const later = (ms) => new Date(Date.now() + ms).toISOString();
const fail = (code, message, status = 400, details) => {
  const error = new W3bsError(code, message, status);
  if (details) error.details = details;
  return error;
};
// Control characters out (keep tab/newline), length capped, never undefined.
const clean = (value, max) =>
  String(value ?? '')
    .replace(/[\u0000-\u0008\u000b-\u001f\u007f]/g, '')
    .slice(0, max);
const sameHash = (a, b) =>
  typeof a === 'string' &&
  typeof b === 'string' &&
  a.length === b.length &&
  timingSafeEqual(Buffer.from(a), Buffer.from(b));

// Sliding one-window counters, in memory: enough for one server process.
export function createLimiter() {
  const hits = new Map();
  return {
    take(key, max, windowMs) {
      const now = Date.now();
      const list = (hits.get(key) ?? []).filter((t) => now - t < windowMs);
      if (list.length >= max) {
        hits.set(key, list);
        return false;
      }
      list.push(now);
      hits.set(key, list);
      if (hits.size > 50_000) for (const k of [...hits.keys()].slice(0, 10_000)) hits.delete(k);
      return true;
    },
  };
}

function cleanChoices(input) {
  if (input == null) return [];
  if (!Array.isArray(input)) throw fail('BAD_CHOICES', 'choices must be a list.');
  return input.slice(0, AGENT_LIMITS.choices).map((c, i) => {
    const raw = typeof c === 'string' ? { label: c } : (c ?? {});
    const label = clean(raw.label, AGENT_LIMITS.choiceChars).trim();
    if (!label) throw fail('BAD_CHOICES', 'Every choice needs a label.');
    const key = clean(raw.key ?? String(i + 1), 16).trim() || String(i + 1);
    return {
      key,
      label,
      ...(raw.style === 'deny' || raw.style === 'allow' ? { style: raw.style } : {}),
    };
  });
}

export function createFleetAgents(db, { limiter = createLimiter() } = {}) {
  const waiters = new Map(); // prompt id -> Set of resolve functions (long polls)
  const listeners = new Set(); // (event) => void: the relay and the push sender subscribe
  const emit = (event) => {
    for (const fn of listeners) {
      try {
        fn(event);
      } catch {}
    }
  };
  const wake = (promptId) => {
    for (const resolve of waiters.get(promptId) ?? []) resolve();
    waiters.delete(promptId);
  };

  // ----------------------------------------------------------------- plans

  async function plan(userId) {
    const row = await db.get('SELECT * FROM fleet_agent_plans WHERE user_id = ?', [userId]);
    const active = row && Date.parse(row.paid_until) > Date.now();
    const name = active ? 'pro' : 'free';
    return {
      plan: name,
      ...AGENT_PLANS[name],
      paid_until: active ? row.paid_until : null,
      comp: Boolean(active && row.plan === 'comp'),
    };
  }
  async function usage(userId) {
    const since30 = later(-30 * 24 * 3600 * 1000);
    const devices = await db.all(
      'SELECT device_key, MAX(device) AS device FROM fleet_agent_sessions WHERE user_id = ? AND created_at > ? GROUP BY device_key',
      [userId, since30],
    );
    const month = new Date();
    const monthStart = new Date(
      Date.UTC(month.getUTCFullYear(), month.getUTCMonth(), 1),
    ).toISOString();
    const asks = await db.get(
      "SELECT COUNT(*) AS n FROM fleet_agent_prompts WHERE user_id = ? AND source = 'mcp' AND created_at >= ?",
      [userId, monthStart],
    );
    return {
      devices: devices.map((d) => ({ key: d.device_key, name: d.device })),
      ask_human_this_month: Number(asks.n),
    };
  }
  async function extendPlan(userId, days, { comp = false } = {}) {
    const row = await db.get('SELECT * FROM fleet_agent_plans WHERE user_id = ?', [userId]);
    const from =
      row && Date.parse(row.paid_until) > Date.now() ? Date.parse(row.paid_until) : Date.now();
    const until = new Date(from + days * 24 * 3600 * 1000).toISOString();
    const name = comp ? 'comp' : 'pro';
    if (row)
      await db.run(
        'UPDATE fleet_agent_plans SET plan = ?, paid_until = ?, updated_at = ? WHERE user_id = ?',
        [name, until, nowIso(), userId],
      );
    else
      await db.run('INSERT INTO fleet_agent_plans VALUES (?, ?, ?, ?)', [
        userId,
        name,
        until,
        nowIso(),
      ]);
    return plan(userId);
  }

  // ----------------------------------------------------------------- sessions

  const sessionView = (row, prompts = []) => {
    const lost =
      ['working', 'needs_input'].includes(row.status) &&
      Date.now() - Date.parse(row.seen_at) > AGENT_LIMITS.lostAfterSeconds * 1000;
    return {
      id: row.id,
      kind: row.kind,
      title: row.title,
      command: row.command,
      cwd: row.cwd,
      device: row.device,
      machine_id: row.machine_id ?? null,
      status: lost ? 'lost' : row.status,
      exit_code: row.exit_code == null ? null : Number(row.exit_code),
      files_changed: row.files_changed == null ? null : Number(row.files_changed),
      summary: row.summary,
      allow_input: Boolean(Number(row.allow_input)),
      cols: Number(row.term_cols),
      rows: Number(row.term_rows),
      created_at: row.created_at,
      updated_at: row.updated_at,
      seen_at: row.seen_at,
      finished_at: row.finished_at,
      needs_since: row.needs_since,
      prompts,
    };
  };
  const promptView = (row, { withToken } = {}) => ({
    id: row.id,
    session_id: row.session_id,
    source: row.source,
    kind: row.kind,
    question: row.question,
    detail: row.detail,
    choices: JSON.parse(row.choices),
    status:
      row.status === 'open' && Date.parse(row.expires_at) < Date.now() ? 'expired' : row.status,
    answer: row.answer ?? null,
    // The typed text goes to the computer once, then is wiped.
    answer_text: withToken ? (row.answer_text ?? null) : null,
    answered_via: row.answered_via ?? null,
    created_at: row.created_at,
    answered_at: row.answered_at,
    expires_at: row.expires_at,
  });

  // `who` is how the caller proved itself: { userId, machine } from an agent key or a
  // `w3bs login` bearer. A machine's sessions are named after it.
  async function createSession(who, input = {}) {
    const userId = who.userId;
    if (!limiter.take(`sess:${userId}`, AGENT_LIMITS.sessionsPerHour, 3600_000))
      throw fail('RATE_LIMITED', 'Too many new sessions this hour.', 429);
    const kind = SESSION_KINDS.includes(input.kind) ? input.kind : 'run';
    const device = clean(who.machine?.name ?? input.device ?? 'computer', 80).trim() || 'computer';
    const deviceKey = who.machine
      ? who.machine.id
      : `h:${sha256(`${userId}:${device.toLowerCase()}`).slice(0, 16)}`;
    const externalId = input.external_id ? clean(input.external_id, 128) : null;
    if (externalId) {
      const existing = await db.get(
        'SELECT * FROM fleet_agent_sessions WHERE user_id = ? AND external_id = ? AND device_key = ? ORDER BY created_at DESC LIMIT 1',
        [userId, externalId, deviceKey],
      );
      if (existing) {
        const status =
          existing.status === 'finished' || existing.status === 'failed'
            ? 'working'
            : existing.status;
        await db.run(
          'UPDATE fleet_agent_sessions SET status = ?, seen_at = ?, updated_at = ?, finished_at = NULL WHERE id = ?',
          [status, nowIso(), nowIso(), existing.id],
        );
        return {
          session: sessionView({ ...existing, status, seen_at: nowIso() }),
          token: null,
          reused: true,
        };
      }
    }
    const current = await plan(userId);
    const used = await usage(userId);
    if (!used.devices.some((d) => d.key === deviceKey) && used.devices.length >= current.devices)
      throw fail(
        'PLAN_LIMIT',
        current.plan === 'free'
          ? `The Free plan covers ${current.devices} computer (${used.devices.map((d) => d.name).join(', ')}). Upgrade to Pro on https://w3bs.org/fleet/agents to add ${device}.`
          : `Your plan covers ${current.devices} computers.`,
        402,
        {
          plan: current.plan,
          devices: used.devices.map((d) => d.name),
          upgrade: '/fleet/agents#plan',
        },
      );
    const token = `fs_${random(32)}`;
    const at = nowIso();
    const command = clean(input.command, 4096);
    const row = {
      id: `as_${random(12)}`,
      user_id: userId,
      machine_id: who.machine?.id ?? null,
      device,
      device_key: deviceKey,
      kind,
      title: clean(input.title || command || kind, AGENT_LIMITS.titleChars),
      command,
      cwd: clean(input.cwd, 1024),
      external_id: externalId,
      token_hash: sha256(token),
      status: 'working',
      exit_code: null,
      files_changed: null,
      summary: '',
      allow_input: input.allow_input === false ? 0 : 1,
      term_cols: Math.min(Math.max(Number(input.cols) || 80, 20), 500),
      term_rows: Math.min(Math.max(Number(input.rows) || 24, 5), 200),
      created_at: at,
      updated_at: at,
      seen_at: at,
      finished_at: null,
      needs_since: null,
    };
    await db.run(
      'INSERT INTO fleet_agent_sessions VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)',
      Object.values(row),
    );
    emit({ type: 'session', userId, sessionId: row.id });
    return { session: sessionView(row), token, reused: false };
  }

  // The session a writer may touch: its own token, the machine's agent key, or the owner.
  async function writable(who, sessionId) {
    const row = await db.get('SELECT * FROM fleet_agent_sessions WHERE id = ?', [
      String(sessionId),
    ]);
    if (!row) throw fail('NOT_FOUND', 'No such session.', 404);
    if (who.sessionToken) {
      if (!sameHash(sha256(who.sessionToken), row.token_hash))
        throw fail('NOT_FOUND', 'No such session.', 404);
      return row;
    }
    if (row.user_id !== who.userId) throw fail('NOT_FOUND', 'No such session.', 404);
    if (who.machine && row.machine_id !== who.machine.id)
      throw fail('NOT_FOUND', 'No such session.', 404);
    return row;
  }
  async function owned(userId, sessionId) {
    const row = await db.get('SELECT * FROM fleet_agent_sessions WHERE id = ? AND user_id = ?', [
      String(sessionId),
      userId,
    ]);
    if (!row) throw fail('NOT_FOUND', 'No such session.', 404);
    return row;
  }
  async function promptsOf(sessionId, { open = false, limit = 20 } = {}) {
    const rows = await db.all(
      `SELECT * FROM fleet_agent_prompts WHERE session_id = ?${open ? " AND status = 'open'" : ''} ORDER BY created_at DESC LIMIT ${Number(limit)}`,
      [sessionId],
    );
    return rows.map((r) => promptView(r));
  }

  async function updateSession(who, sessionId, input = {}) {
    const row = await writable(who, sessionId);
    const at = nowIso();
    const next = { ...row, seen_at: at };
    if (input.status !== undefined) {
      if (!SESSION_STATES.includes(input.status)) throw fail('BAD_STATUS', 'Unknown status.');
      next.status = input.status;
      next.updated_at = at;
      if (input.status === 'finished' || input.status === 'failed') {
        next.finished_at = at;
        next.needs_since = null;
        await db.run(
          "UPDATE fleet_agent_prompts SET status = 'cancelled', answer_text = NULL WHERE session_id = ? AND status = 'open'",
          [row.id],
        );
      } else if (input.status === 'needs_input') next.needs_since ??= at;
      else next.needs_since = null;
    }
    if (input.exit_code !== undefined)
      next.exit_code = Number.isInteger(input.exit_code) ? input.exit_code : null;
    if (input.files_changed !== undefined)
      next.files_changed = Number.isInteger(input.files_changed)
        ? Math.max(0, input.files_changed)
        : null;
    if (input.summary !== undefined) next.summary = clean(input.summary, AGENT_LIMITS.summaryChars);
    if (input.title !== undefined && input.title)
      next.title = clean(input.title, AGENT_LIMITS.titleChars);
    if (input.cols !== undefined)
      next.term_cols = Math.min(Math.max(Number(input.cols) || 80, 20), 500);
    if (input.rows !== undefined)
      next.term_rows = Math.min(Math.max(Number(input.rows) || 24, 5), 200);
    await db.run(
      'UPDATE fleet_agent_sessions SET status = ?, exit_code = ?, files_changed = ?, summary = ?, title = ?, term_cols = ?, term_rows = ?, updated_at = ?, seen_at = ?, finished_at = ?, needs_since = ? WHERE id = ?',
      [
        next.status,
        next.exit_code,
        next.files_changed,
        next.summary,
        next.title,
        next.term_cols,
        next.term_rows,
        next.updated_at,
        next.seen_at,
        next.finished_at,
        next.needs_since,
        row.id,
      ],
    );
    if (input.status !== undefined && input.status !== row.status)
      emit({
        type: 'status',
        userId: row.user_id,
        sessionId: row.id,
        status: next.status,
        previous: row.status,
        session: sessionView(next),
      });
    return sessionView(next);
  }
  // A heartbeat from the computer (the relay calls this while its socket is open).
  async function touch(sessionId) {
    await db.run('UPDATE fleet_agent_sessions SET seen_at = ? WHERE id = ?', [nowIso(), sessionId]);
  }

  async function listSessions(userId, { limit = 50, status } = {}) {
    const current = await plan(userId);
    const since = later(-current.historyDays * 24 * 3600 * 1000);
    const rows = await db.all(
      `SELECT * FROM fleet_agent_sessions WHERE user_id = ? AND (updated_at > ? OR status IN ('working', 'needs_input')) ORDER BY updated_at DESC LIMIT ${Math.min(Math.max(Number(limit) || 50, 1), 200)}`,
      [userId, since],
    );
    const list = [];
    for (const row of rows) {
      const view = sessionView(row, await promptsOf(row.id, { open: true, limit: 3 }));
      if (!status || view.status === status) list.push(view);
    }
    return list;
  }
  async function getSession(userId, sessionId) {
    const row = await owned(userId, sessionId);
    return sessionView(row, await promptsOf(row.id));
  }
  async function deleteSession(userId, sessionId) {
    const row = await owned(userId, sessionId);
    await db.run('DELETE FROM fleet_agent_sessions WHERE id = ?', [row.id]);
    emit({ type: 'deleted', userId, sessionId: row.id });
    return { deleted: row.id };
  }
  // Drop what the plan no longer keeps (called now and then).
  async function prune() {
    const cutoff = later(-AGENT_PLANS.pro.historyDays * 24 * 3600 * 1000);
    await db.run(
      "DELETE FROM fleet_agent_sessions WHERE updated_at < ? AND status NOT IN ('working', 'needs_input')",
      [cutoff],
    );
    await db.run(
      "UPDATE fleet_agent_prompts SET status = 'expired', answer_text = NULL WHERE status = 'open' AND expires_at < ?",
      [nowIso()],
    );
    await db.run('DELETE FROM fleet_agent_shares WHERE expires_at < ?', [
      later(-7 * 24 * 3600 * 1000),
    ]);
  }

  // ----------------------------------------------------------------- prompts

  async function createPrompt(who, sessionId, input = {}) {
    const row = await writable(who, sessionId);
    const userId = row.user_id;
    if (!limiter.take(`prompt:${userId}`, AGENT_LIMITS.promptsPerMinute, 60_000))
      throw fail('RATE_LIMITED', 'Too many prompts this minute.', 429);
    const source = SOURCES.includes(input.source) ? input.source : 'run';
    if (source === 'mcp') {
      const current = await plan(userId);
      const used = await usage(userId);
      if (used.ask_human_this_month >= current.askHumanPerMonth)
        throw fail(
          'PLAN_LIMIT',
          `ask_human is limited to ${current.askHumanPerMonth} questions a month on the ${current.label} plan. Upgrade on https://w3bs.org/fleet/agents.`,
          402,
        );
    }
    const question = clean(input.question, AGENT_LIMITS.questionChars).trim();
    if (!question) throw fail('BAD_QUESTION', 'A prompt needs a question.');
    let choices = cleanChoices(input.choices);
    let kind = PROMPT_KINDS.includes(input.kind) ? input.kind : choices.length ? 'choice' : 'text';
    if (kind === 'yesno' && !choices.length)
      choices = [
        { key: 'y', label: 'Yes', style: 'allow' },
        { key: 'n', label: 'No', style: 'deny' },
      ];
    if (kind === 'permission' && !choices.length)
      choices = [
        { key: 'allow', label: 'Allow', style: 'allow' },
        { key: 'deny', label: 'Deny', style: 'deny' },
      ];
    if (kind === 'choice' && !choices.length) kind = 'text';
    const at = nowIso();
    // One open prompt per session: a newer one replaces it.
    await db.run(
      "UPDATE fleet_agent_prompts SET status = 'cancelled', answer_text = NULL WHERE session_id = ? AND status = 'open'",
      [row.id],
    );
    const actionToken = `pa_${random(24)}`;
    const prompt = {
      id: `ap_${random(12)}`,
      session_id: row.id,
      user_id: userId,
      source,
      kind,
      question,
      detail: clean(input.detail, AGENT_LIMITS.detailChars),
      choices: JSON.stringify(choices),
      status: 'open',
      answer: null,
      answer_text: null,
      answered_via: null,
      delivered: 0,
      action_token_hash: sha256(actionToken),
      created_at: at,
      answered_at: null,
      expires_at: later(
        Math.min(
          Math.max(Number(input.expires_in_seconds) || AGENT_LIMITS.promptMinutes * 60, 30),
          AGENT_LIMITS.promptMinutes * 60,
        ) * 1000,
      ),
    };
    await db.run(
      'INSERT INTO fleet_agent_prompts VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)',
      Object.values(prompt),
    );
    const session = await updateSession({ userId, machine: null }, row.id, {
      status: 'needs_input',
    });
    const view = promptView(prompt);
    emit({ type: 'prompt', userId, sessionId: row.id, prompt: view, session, actionToken });
    return view;
  }

  // The prompt as its asker sees it; waits up to `waitMs` for an answer.
  async function waitPrompt(who, promptId, { waitMs = 0 } = {}) {
    const read = async () => {
      const row = await db.get('SELECT * FROM fleet_agent_prompts WHERE id = ?', [
        String(promptId),
      ]);
      if (!row) throw fail('NOT_FOUND', 'No such prompt.', 404);
      await writable(who, row.session_id);
      return row;
    };
    let row = await read();
    if (row.status === 'open' && waitMs > 0 && Date.parse(row.expires_at) > Date.now()) {
      await new Promise((resolve) => {
        const set = waiters.get(row.id) ?? new Set();
        const done = () => {
          clearTimeout(timer);
          set.delete(done);
          resolve();
        };
        const timer = setTimeout(done, Math.min(waitMs, 25_000));
        set.add(done);
        waiters.set(row.id, set);
      });
      row = await read();
    }
    const view = promptView(row, { withToken: true });
    if (row.status === 'answered' && !Number(row.delivered)) await markDelivered(row.id);
    return view;
  }
  async function markDelivered(promptId) {
    await db.run('UPDATE fleet_agent_prompts SET delivered = 1, answer_text = NULL WHERE id = ?', [
      promptId,
    ]);
  }
  // Answered prompts the computer has not picked up yet (sent again when it reconnects).
  async function undelivered(sessionId) {
    const rows = await db.all(
      "SELECT * FROM fleet_agent_prompts WHERE session_id = ? AND status = 'answered' AND delivered = 0 ORDER BY answered_at",
      [sessionId],
    );
    return rows.map((r) => promptView(r, { withToken: true }));
  }

  // The asker withdrew it (answered at the keyboard, or gave up waiting).
  async function closePrompt(who, promptId, { status = 'cancelled', answer } = {}) {
    const row = await db.get('SELECT * FROM fleet_agent_prompts WHERE id = ?', [String(promptId)]);
    if (!row) throw fail('NOT_FOUND', 'No such prompt.', 404);
    await writable(who, row.session_id);
    if (row.status !== 'open') return promptView(row);
    const final =
      status === 'answered' ? 'answered' : status === 'expired' ? 'expired' : 'cancelled';
    await db.run(
      'UPDATE fleet_agent_prompts SET status = ?, answer = ?, answered_via = ?, answered_at = ?, delivered = 1, answer_text = NULL WHERE id = ?',
      [
        final,
        final === 'answered' ? clean(answer ?? '', 64) : null,
        final === 'answered' ? 'local' : null,
        nowIso(),
        row.id,
      ],
    );
    wake(row.id);
    const open = await db.get(
      "SELECT COUNT(*) AS n FROM fleet_agent_prompts WHERE session_id = ? AND status = 'open'",
      [row.session_id],
    );
    const session = await db.get('SELECT * FROM fleet_agent_sessions WHERE id = ?', [
      row.session_id,
    ]);
    if (!Number(open.n) && session?.status === 'needs_input')
      await updateSession({ userId: session.user_id }, session.id, { status: 'working' });
    emit({ type: 'closed', userId: row.user_id, sessionId: row.session_id, promptId: row.id });
    return promptView({ ...row, status: final });
  }

  // `by` is { userId } (the owner's browser), { actionToken } (a push notification button)
  // or { share } (a share link with answer permission).
  async function answer(by, promptId, input = {}) {
    const row = await db.get('SELECT * FROM fleet_agent_prompts WHERE id = ?', [String(promptId)]);
    if (!row) throw fail('NOT_FOUND', 'No such prompt.', 404);
    let via;
    if (by.userId) {
      if (row.user_id !== by.userId) throw fail('NOT_FOUND', 'No such prompt.', 404);
      via = by.via ?? 'web';
    } else if (by.actionToken) {
      if (!sameHash(sha256(String(by.actionToken)), row.action_token_hash))
        throw fail('NOT_FOUND', 'No such prompt.', 404);
      via = 'push';
    } else if (by.share) {
      if (by.share.session_id !== row.session_id || !by.share.can_answer)
        throw fail('FORBIDDEN', 'This link can only watch.', 403);
      via = 'share';
    } else throw fail('SIGNED_OUT', 'Sign in first.', 401);
    const limitKey = by.share ? `answer:share:${by.share.id}` : `answer:${row.user_id}`;
    if (!limiter.take(limitKey, AGENT_LIMITS.answersPerMinute, 60_000))
      throw fail('RATE_LIMITED', 'Too many answers this minute.', 429);
    if (row.status !== 'open' || Date.parse(row.expires_at) < Date.now())
      throw fail('PROMPT_CLOSED', 'This question was already answered or has closed.', 409, {
        status: promptView(row).status,
      });
    const choices = JSON.parse(row.choices);
    let choice = null;
    let text = null;
    if (input.choice != null && input.choice !== '') {
      choice = choices.find((c) => c.key === String(input.choice));
      if (!choice) throw fail('BAD_CHOICE', 'That is not one of the choices.');
    } else if (typeof input.text === 'string' && input.text.length) {
      if (row.kind === 'permission') throw fail('BAD_CHOICE', 'Pick Allow or Deny.');
      text = clean(input.text, AGENT_LIMITS.answerChars);
    } else throw fail('BAD_ANSWER', 'Pick a choice or type an answer.');
    // Only one answer wins, even when two phones tap at once.
    const at = nowIso();
    await db.run(
      "UPDATE fleet_agent_prompts SET status = 'answered', answer = ?, answer_text = ?, answered_via = ?, answered_at = ? WHERE id = ? AND status = 'open'",
      [choice ? choice.key : '', text, via, at, row.id],
    );
    const after = await db.get('SELECT * FROM fleet_agent_prompts WHERE id = ?', [row.id]);
    if (after.answered_at !== at || after.answered_via !== via)
      throw fail('PROMPT_CLOSED', 'Someone answered first.', 409);
    const session = await db.get('SELECT * FROM fleet_agent_sessions WHERE id = ?', [
      row.session_id,
    ]);
    if (session?.status === 'needs_input')
      await updateSession({ userId: session.user_id }, session.id, { status: 'working' });
    wake(row.id);
    const full = promptView(after, { withToken: true });
    emit({ type: 'answer', userId: row.user_id, sessionId: row.session_id, prompt: full });
    return { ...promptView(after), answer_label: choice?.label ?? null };
  }

  // ----------------------------------------------------------------- push subscriptions

  async function savePush(userId, sub, label) {
    const count = await db.get(
      'SELECT COUNT(*) AS n FROM fleet_push_subscriptions WHERE user_id = ?',
      [userId],
    );
    const mine = await db.get('SELECT user_id FROM fleet_push_subscriptions WHERE endpoint = ?', [
      sub.endpoint,
    ]);
    if (!mine && Number(count.n) >= AGENT_LIMITS.pushSubscriptions)
      await db.run(
        'DELETE FROM fleet_push_subscriptions WHERE endpoint = (SELECT endpoint FROM fleet_push_subscriptions WHERE user_id = ? ORDER BY created_at LIMIT 1)',
        [userId],
      );
    await db.run('DELETE FROM fleet_push_subscriptions WHERE endpoint = ?', [sub.endpoint]);
    await db.run('INSERT INTO fleet_push_subscriptions VALUES (?, ?, ?, ?, ?, ?, NULL)', [
      sub.endpoint,
      userId,
      sub.keys.p256dh,
      sub.keys.auth,
      clean(label, 80),
      nowIso(),
    ]);
    return { saved: true };
  }
  async function removePush(userId, endpoint) {
    await db.run('DELETE FROM fleet_push_subscriptions WHERE user_id = ? AND endpoint = ?', [
      userId,
      String(endpoint),
    ]);
    return { removed: true };
  }
  async function pushTargets(userId) {
    const rows = await db.all('SELECT * FROM fleet_push_subscriptions WHERE user_id = ?', [userId]);
    return rows.map((r) => ({
      endpoint: r.endpoint,
      keys: { p256dh: r.p256dh, auth: r.auth },
      label: r.label,
    }));
  }
  async function dropPush(endpoint) {
    await db.run('DELETE FROM fleet_push_subscriptions WHERE endpoint = ?', [endpoint]);
  }
  async function pushOk(endpoint) {
    await db.run('UPDATE fleet_push_subscriptions SET last_ok_at = ? WHERE endpoint = ?', [
      nowIso(),
      endpoint,
    ]);
  }
  const pushAllowed = (userId) =>
    limiter.take(`push:${userId}`, AGENT_LIMITS.pushPerMinute, 60_000);

  // ----------------------------------------------------------------- share links

  async function createShare(userId, sessionId, { hours, canAnswer = false } = {}) {
    const current = await plan(userId);
    if (!current.shareLinks)
      throw fail(
        'PLAN_LIMIT',
        'Share links are a Pro feature. Upgrade on https://w3bs.org/fleet/agents.',
        402,
      );
    if (!limiter.take(`share:${userId}`, AGENT_LIMITS.sharesPerHour, 3600_000))
      throw fail('RATE_LIMITED', 'Too many share links this hour.', 429);
    const row = await owned(userId, sessionId);
    const h = Math.min(
      Math.max(Number(hours) || AGENT_LIMITS.shareDefaultHours, 1),
      AGENT_LIMITS.shareMaxHours,
    );
    const token = `sh_${random(24)}`;
    const share = {
      id: `ash_${random(9)}`,
      token_hash: sha256(token),
      user_id: userId,
      session_id: row.id,
      can_answer: canAnswer === true ? 1 : 0,
      created_at: nowIso(),
      expires_at: later(h * 3600_000),
      revoked_at: null,
    };
    await db.run(
      'INSERT INTO fleet_agent_shares VALUES (?, ?, ?, ?, ?, ?, ?, ?)',
      Object.values(share),
    );
    return {
      id: share.id,
      token,
      can_answer: Boolean(share.can_answer),
      expires_at: share.expires_at,
    };
  }
  async function shares(userId, sessionId) {
    await owned(userId, sessionId);
    const rows = await db.all(
      'SELECT * FROM fleet_agent_shares WHERE session_id = ? AND revoked_at IS NULL AND expires_at > ? ORDER BY created_at DESC',
      [sessionId, nowIso()],
    );
    return rows.map((r) => ({
      id: r.id,
      can_answer: Boolean(Number(r.can_answer)),
      created_at: r.created_at,
      expires_at: r.expires_at,
    }));
  }
  async function revokeShare(userId, shareId) {
    await db.run('UPDATE fleet_agent_shares SET revoked_at = ? WHERE id = ? AND user_id = ?', [
      nowIso(),
      String(shareId),
      userId,
    ]);
    emit({ type: 'share-revoked', userId, shareId: String(shareId) });
    return { revoked: true };
  }
  async function shareByToken(token) {
    if (typeof token !== 'string' || !token.startsWith('sh_') || token.length > 80) return null;
    const row = await db.get(
      'SELECT * FROM fleet_agent_shares WHERE token_hash = ? AND revoked_at IS NULL AND expires_at > ?',
      [sha256(token), nowIso()],
    );
    if (!row) return null;
    return { ...row, can_answer: Boolean(Number(row.can_answer)) };
  }
  async function sharedSession(share) {
    const row = await db.get('SELECT * FROM fleet_agent_sessions WHERE id = ?', [share.session_id]);
    if (!row) return null;
    const view = sessionView(row, await promptsOf(row.id, { open: true, limit: 1 }));
    // A watcher sees the session, not where it runs.
    return { ...view, cwd: '', machine_id: null };
  }

  // ----------------------------------------------------------------- checkout records

  async function recordCheckout(userId, { id, offer, amountUsd, days, url }) {
    await db.run('INSERT INTO fleet_agent_checkouts VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL)', [
      id,
      userId,
      offer,
      amountUsd,
      days,
      'open',
      url,
      nowIso(),
    ]);
  }
  // Paid: extend Pro once per checkout session (a replayed webhook changes nothing).
  async function checkoutPaid(id) {
    const row = await db.get('SELECT * FROM fleet_agent_checkouts WHERE id = ?', [String(id)]);
    if (!row) return { found: false };
    if (row.status === 'paid') return { found: true, already: true, plan: await plan(row.user_id) };
    await db.run(
      "UPDATE fleet_agent_checkouts SET status = 'paid', paid_at = ? WHERE id = ? AND status <> 'paid'",
      [nowIso(), row.id],
    );
    const check = await db.get('SELECT status, paid_at FROM fleet_agent_checkouts WHERE id = ?', [
      row.id,
    ]);
    if (check.status !== 'paid') return { found: true };
    return {
      found: true,
      plan: await extendPlan(row.user_id, Number(row.days)),
      userId: row.user_id,
    };
  }
  async function checkouts(userId) {
    const rows = await db.all(
      'SELECT id, offer, amount_usd, days, status, created_at, paid_at FROM fleet_agent_checkouts WHERE user_id = ? ORDER BY created_at DESC LIMIT 20',
      [userId],
    );
    return rows.map((r) => ({ ...r, amount_usd: Number(r.amount_usd), days: Number(r.days) }));
  }
  async function checkoutOf(userId, id) {
    return db.get('SELECT * FROM fleet_agent_checkouts WHERE id = ? AND user_id = ?', [
      String(id),
      userId,
    ]);
  }

  return {
    plan,
    usage,
    extendPlan,
    createSession,
    updateSession,
    touch,
    writable,
    listSessions,
    getSession,
    deleteSession,
    prune,
    createPrompt,
    waitPrompt,
    markDelivered,
    undelivered,
    closePrompt,
    answer,
    savePush,
    removePush,
    pushTargets,
    dropPush,
    pushOk,
    pushAllowed,
    createShare,
    shares,
    revokeShare,
    shareByToken,
    sharedSession,
    recordCheckout,
    checkoutPaid,
    checkouts,
    checkoutOf,
    on: (fn) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
  };
}
