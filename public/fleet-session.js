// One agent session, live: the terminal (xterm.js) over /api/fleet/agents/sessions/<id>/view,
// the waiting question with its buttons, keys for a phone keyboard, and share links.
//
// Only a session started with `w3bs fleet run` has a terminal. A Claude Code session that
// reports through hooks, or an agent asking through the MCP tool, has none: for those the
// page says so and shows what it can do (its questions, its state) instead of an empty
// black terminal nobody can type into.
const data = JSON.parse(document.getElementById('session-data').textContent);
const share = data.share;
let session = data.session;
const stateEl = document.getElementById('session-state');
const metaEl = document.getElementById('session-meta');
const promptBox = document.getElementById('session-prompt');
const keysBox = document.getElementById('session-keys');
const message = document.getElementById('session-message');
const termEl = document.getElementById('session-term');
const termWrap = document.getElementById('session-term-wrap');
const aboutEl = document.getElementById('session-about');
const enc = new TextEncoder();
const hasTerminal = session.kind === 'run';

async function call(path, { method, body } = {}) {
  method ??= body === undefined ? 'GET' : 'POST';
  const response = await fetch(path, {
    method,
    headers: body === undefined ? {} : { 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
    credentials: 'same-origin',
  });
  const result = await response.json().catch(() => ({}));
  if (!response.ok)
    throw new Error(result.error?.message || `Request failed (${response.status}).`);
  return result;
}
const el = (tag, props = {}, children = []) => {
  const node = Object.assign(document.createElement(tag), props);
  for (const child of [].concat(children)) if (child != null) node.append(child);
  return node;
};
const LABEL = {
  working: 'Working',
  needs_input: 'Needs you',
  finished: 'Finished',
  failed: 'Stopped',
  lost: 'Lost contact',
};
function showState() {
  stateEl.textContent = LABEL[session.status] ?? session.status;
  stateEl.className = `pill agents-pill-${session.status}`;
  const files = session.files_changed != null ? ` · ${session.files_changed} files changed` : '';
  metaEl.textContent = `${session.device}${session.command && session.command !== session.title ? ` · ${session.command}` : ''}${files}`;
}
showState();

// ------------------------------------------------------------------ no terminal

const ago = (iso) => {
  const s = Math.max(0, Math.round((Date.now() - Date.parse(iso)) / 1000));
  if (!Number.isFinite(s)) return '';
  if (s < 90) return 'just now';
  if (s < 5400) return `${Math.round(s / 60)} minutes ago`;
  if (s < 129600) return `${Math.round(s / 3600)} hours ago`;
  return `${Math.round(s / 86400)} days ago`;
};
function showAbout() {
  if (hasTerminal) return;
  termWrap.hidden = true;
  keysBox.hidden = true;
  const waiting = (session.prompts ?? []).some((p) => p.status === 'open');
  const claude = session.kind === 'claude';
  const what = claude
    ? `This is a Claude Code session on ${session.device}, reporting here through its hooks. It runs in its own window on that computer, so there is no terminal to show or type into from this page.`
    : `This is an agent on ${session.device} that asks you questions through the W3BS MCP tool. It has no terminal to show.`;
  const now =
    {
      working: waiting
        ? 'It is waiting for your answer above.'
        : 'It is working. Nothing needs you right now.',
      needs_input: 'It is waiting for your answer above.',
      finished: 'It has finished.',
      failed: 'It stopped.',
      lost: `It has not checked in since ${ago(session.seen_at ?? session.updated_at)}. It may have been closed.`,
    }[session.status] ?? '';
  const facts = [
    session.cwd ? ['Folder', session.cwd] : null,
    session.created_at ? ['Started', ago(session.created_at)] : null,
    session.files_changed != null ? ['Files changed', String(session.files_changed)] : null,
    session.summary ? ['Last note', session.summary] : null,
  ].filter(Boolean);
  aboutEl.replaceChildren(
    el('p', { className: 'session-about-now', textContent: now }),
    el('p', { textContent: what }),
    claude
      ? el('p', {}, [
          'When it needs a permission or asks something, the question shows at the top of this page with buttons, and on your phone if notifications are on. To watch an agent and type into it from here, start it with ',
          el('code', { textContent: 'w3bs fleet run claude' }),
          ' instead.',
        ])
      : el('p', {
          textContent:
            'Its questions show at the top of this page with buttons, and on your phone if notifications are on.',
        }),
    facts.length
      ? el(
          'dl',
          { className: 'session-facts' },
          facts.flatMap(([k, v]) => [el('dt', { textContent: k }), el('dd', { textContent: v })]),
        )
      : null,
  );
  aboutEl.hidden = false;
}

// ------------------------------------------------------------------ terminal

// Sessions with no terminal get a stand-in, so the socket code below stays one path.
const term = !hasTerminal
  ? { open() {}, write() {}, reset() {}, resize() {}, onData() {}, options: {} }
  : new window.Terminal({
      convertEol: false,
      cursorBlink: false,
      scrollback: 5000,
      fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Consolas, monospace',
      fontSize: 13,
      theme: { background: '#111111', foreground: '#e8e6df' },
      disableStdin: true,
    });
term.open(termEl);
showAbout();
let cols = session.cols || 80;
let rows = session.rows || 24;
// The computer's terminal size wins; the font shrinks to fit the phone's width.
function fit() {
  const width = termEl.parentElement.clientWidth - 8;
  const size = Math.max(6, Math.min(14, Math.floor(width / cols / 0.6)));
  term.options.fontSize = size;
  term.resize(cols, rows);
}
fit();
window.addEventListener('resize', fit);

let ws = null;
let canType = false;
let canAnswer = Boolean(share ? share.can_answer : true);
let retry = 1000;
function connect() {
  const q = share ? `?share=${encodeURIComponent(share.token)}` : '';
  ws = new WebSocket(
    `${location.origin.replace(/^http/, 'ws')}/api/fleet/agents/sessions/${session.id}/view${q}`,
  );
  ws.binaryType = 'arraybuffer';
  ws.onopen = () => {
    retry = 1000;
    message.textContent = '';
  };
  ws.onmessage = (ev) => {
    if (typeof ev.data !== 'string') return term.write(new Uint8Array(ev.data));
    const msg = JSON.parse(ev.data);
    if (msg.type === 'hello') {
      term.reset();
      session = { ...session, ...msg.session };
      canType = msg.can_type;
      canAnswer = msg.can_answer;
      cols = msg.cols || cols;
      rows = msg.rows || rows;
      fit();
      keysBox.hidden = !canType || !hasTerminal;
      term.options.disableStdin = !canType;
      // "Not connected" is about the terminal mirror; a hook session never has one.
      message.textContent =
        msg.computer || !hasTerminal
          ? ''
          : 'The computer is not connected right now; showing what it last printed.';
      showState();
      showPrompt();
      showAbout();
    } else if (msg.type === 'size') {
      cols = msg.cols;
      rows = msg.rows;
      fit();
    } else if (msg.type === 'computer') {
      if (hasTerminal) message.textContent = msg.connected ? '' : 'The computer disconnected.';
    } else if (msg.type === 'state') {
      if (msg.status) session.status = msg.status;
      if (msg.event === 'prompt' && msg.prompt) session.prompts = [msg.prompt];
      if (msg.event === 'answer' || msg.event === 'closed') session.prompts = [];
      showState();
      showPrompt();
      showAbout();
    }
  };
  ws.onclose = (ev) => {
    if ([4403, 4404, 4429].includes(ev.code)) {
      message.textContent = ev.reason || 'Closed.';
      return;
    }
    message.textContent = 'Reconnecting…';
    setTimeout(connect, retry);
    retry = Math.min(retry * 2, 15000);
  };
}
connect();
const sendKeys = (text) => {
  if (canType && ws?.readyState === WebSocket.OPEN) ws.send(enc.encode(text));
};
term.onData((d) => sendKeys(d));
const KEYS = { esc: '\x1b', tab: '\t', up: '\x1b[A', down: '\x1b[B', enter: '\r', ctrlc: '\x03' };
keysBox.addEventListener('click', (ev) => {
  const key = ev.target.closest('button[data-key]')?.dataset.key;
  if (key) sendKeys(KEYS[key]);
});
document.getElementById('session-type').addEventListener('submit', (ev) => {
  ev.preventDefault();
  const input = ev.target.elements.text;
  if (input.value) sendKeys(`${input.value}\r`);
  input.value = '';
});

// ------------------------------------------------------------------ the waiting question

function showPrompt() {
  const prompt = (session.prompts ?? []).find((p) => p.status === 'open');
  promptBox.hidden = !prompt || !canAnswer;
  promptBox.replaceChildren();
  if (!prompt || !canAnswer) return;
  const status = el('p', { className: 'form-status', role: 'status' });
  const send = async (body, label) => {
    status.textContent = 'Sending…';
    try {
      if (share)
        await call(`/api/fleet/agents/share/${encodeURIComponent(share.token)}/answer`, {
          body: { ...body, prompt: prompt.id },
        });
      else await call(`/api/fleet/agents/prompts/${prompt.id}/answer`, { body });
      status.textContent = `Sent: ${label}`;
    } catch (error) {
      status.textContent = error.message;
    }
  };
  promptBox.append(
    el('p', { className: 'agents-question', textContent: prompt.question }),
    prompt.detail ? el('pre', { className: 'agents-detail', textContent: prompt.detail }) : null,
    el(
      'div',
      { className: 'agents-choices' },
      prompt.choices.map((c) =>
        el('button', {
          type: 'button',
          className: `button ${c.style === 'deny' || /^no\b/i.test(c.label) ? '' : 'primary'}`,
          textContent: c.label,
          onclick: () => send({ choice: c.key }, c.label),
        }),
      ),
    ),
  );
  if (prompt.kind !== 'permission') {
    const input = el('input', { placeholder: 'Type an answer', autocomplete: 'off' });
    promptBox.append(
      el(
        'form',
        {
          className: 'agents-typed',
          onsubmit: (ev) => {
            ev.preventDefault();
            if (input.value.trim()) send({ text: input.value }, input.value);
          },
        },
        [input, el('button', { type: 'submit', className: 'button', textContent: 'Send' })],
      ),
    );
  }
  promptBox.append(status);
}
showPrompt();

// ------------------------------------------------------------------ share links (owner)

const shareBox = document.getElementById('session-share');
if (shareBox) {
  const form = shareBox.querySelector('form[data-form="share"]');
  const listEl = document.getElementById('share-list');
  const status = form.querySelector('.form-status');
  async function loadShares() {
    const { shares } = await call(`/api/fleet/agents/sessions/${session.id}/shares`).catch(() => ({
      shares: [],
    }));
    listEl.replaceChildren(
      ...shares.map((s) =>
        el('p', { className: 'muted' }, [
          `${s.can_answer ? 'Watch + answer' : 'Watch only'}, expires ${new Date(s.expires_at).toLocaleString()} `,
          el('button', {
            type: 'button',
            className: 'small-button',
            textContent: 'Revoke',
            onclick: async () => {
              await call(`/api/fleet/agents/shares/${s.id}`, { method: 'DELETE' });
              loadShares();
            },
          }),
        ]),
      ),
    );
  }
  shareBox.addEventListener('toggle', () => shareBox.open && loadShares());
  form.addEventListener('submit', async (ev) => {
    ev.preventDefault();
    status.textContent = 'Making…';
    try {
      const made = await call(`/api/fleet/agents/sessions/${session.id}/shares`, {
        body: {
          hours: Number(form.elements.hours.value),
          canAnswer: form.elements.canAnswer.checked,
        },
      });
      await navigator.clipboard?.writeText(made.url).catch(() => {});
      status.replaceChildren('Copied: ', el('code', { className: 'break', textContent: made.url }));
      loadShares();
    } catch (error) {
      status.textContent = error.message;
    }
  });
}
