// w3bs.org/fleet/agents: every agent session on every computer, grouped by what it needs.
// Answers a waiting question with one tap (or typed / spoken text), turns on push
// notifications, installs as an app, and buys Pro through CoinPay.
const data = JSON.parse(document.getElementById('agents-data').textContent);
const list = document.getElementById('agents-list');
const planBox = document.getElementById('agents-plan');
const pushButton = document.getElementById('agents-push');
const pushStatus = document.getElementById('agents-push-status');
const installButton = document.getElementById('agents-install');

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
  const { dataset, ...rest } = props;
  const node = Object.assign(document.createElement(tag), rest);
  Object.assign(node.dataset, dataset ?? {});
  for (const child of [].concat(children)) if (child != null) node.append(child);
  return node;
};
const ago = (iso) => {
  const s = Math.max(0, Math.round((Date.now() - Date.parse(iso)) / 1000));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
  return `${Math.floor(s / 86400)} d`;
};
const span = (a, b) => {
  const s = Math.max(0, Math.round((Date.parse(b) - Date.parse(a)) / 1000));
  return s < 60
    ? `${s}s`
    : s < 3600
      ? `${Math.floor(s / 60)} min`
      : `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
};

// ------------------------------------------------------------------ answering

const SpeechRecognition = window.SpeechRecognition || window.webkitSpeechRecognition;
function promptCard(session, prompt, onDone) {
  const status = el('p', { className: 'form-status', role: 'status' });
  const send = async (body, label) => {
    status.textContent = 'Sending…';
    try {
      await call(`/api/fleet/agents/prompts/${prompt.id}/answer`, { body });
      status.textContent = `Sent: ${label}`;
      onDone?.();
    } catch (error) {
      status.textContent = error.message;
    }
  };
  const buttons = prompt.choices.map((c) =>
    el('button', {
      type: 'button',
      className: `button ${c.style === 'deny' || /^no\b/i.test(c.label) ? '' : 'primary'} agents-choice`,
      textContent: c.label,
      onclick: () => send({ choice: c.key }, c.label),
    }),
  );
  let typed = null;
  if (prompt.kind !== 'permission') {
    const input = el('input', {
      name: 'text',
      placeholder: prompt.kind === 'text' ? 'Your answer' : 'Or type an answer',
      autocomplete: 'off',
    });
    const mic = SpeechRecognition
      ? el('button', {
          type: 'button',
          className: 'small-button',
          textContent: 'Speak',
          title: 'Speak',
          'aria-label': 'Speak an answer',
          onclick: () => {
            const rec = new SpeechRecognition();
            rec.lang = navigator.language || 'en-US';
            rec.interimResults = false;
            rec.onresult = (ev) => {
              input.value = ev.results[0][0].transcript;
              input.focus();
            };
            rec.onerror = (ev) => (status.textContent = `Voice: ${ev.error}`);
            rec.start();
            status.textContent = 'Listening…';
          },
        })
      : null;
    typed = el(
      'form',
      {
        className: 'agents-typed',
        onsubmit: (ev) => {
          ev.preventDefault();
          if (input.value.trim()) send({ text: input.value }, input.value);
        },
      },
      [input, mic, el('button', { type: 'submit', className: 'button', textContent: 'Send' })],
    );
  }
  return el('div', { className: 'agents-prompt' }, [
    el('p', { className: 'agents-question', textContent: prompt.question }),
    prompt.detail ? el('pre', { className: 'agents-detail', textContent: prompt.detail }) : null,
    el('div', { className: 'agents-choices' }, buttons),
    typed,
    status,
  ]);
}

// ------------------------------------------------------------------ the list

const GROUPS = [
  ['needs_input', 'Needs you'],
  ['working', 'Working'],
  ['lost', 'Lost contact'],
  ['finished', 'Finished'],
  ['failed', 'Stopped'],
];
const KIND = { run: 'terminal', claude: 'Claude Code hooks', mcp: 'MCP' };
function render(sessions) {
  list.replaceChildren();
  if (!sessions.length) {
    list.append(
      el('section', { className: 'inspector-panel agents-empty' }, [
        el('h3', { textContent: 'No agents yet.' }),
        el('p', {
          textContent:
            'Start one on your computer with w3bs fleet run claude (or any command). It shows up here within a second.',
        }),
      ]),
    );
    return;
  }
  for (const [status, label] of GROUPS) {
    const items = sessions.filter((s) => s.status === status);
    if (!items.length) continue;
    const group = el('section', { className: `agents-group agents-${status}` }, [
      el('h2', { className: 'agents-group-title', textContent: `${label} · ${items.length}` }),
    ]);
    for (const s of items) {
      const meta =
        s.status === 'working'
          ? `working ${ago(s.created_at)}`
          : s.status === 'needs_input'
            ? `waiting ${ago(s.needs_since || s.updated_at)}`
            : s.status === 'lost'
              ? `no word for ${ago(s.seen_at)}`
              : `${s.status === 'failed' ? 'stopped' : 'finished'} ${ago(s.finished_at || s.updated_at)} ago, ran ${span(s.created_at, s.finished_at || s.updated_at)}`;
      const files =
        s.files_changed != null
          ? ` · ${s.files_changed} file${s.files_changed === 1 ? '' : 's'} changed`
          : '';
      const exit = s.exit_code != null && s.exit_code !== 0 ? ` · exit ${s.exit_code}` : '';
      const card = el('article', { className: 'agents-card', dataset: { id: s.id } }, [
        el('div', { className: 'agents-card-head' }, [
          el('a', {
            className: 'agents-title',
            href: `/fleet/agents/${s.id}`,
            textContent: s.title,
          }),
          el('span', { className: `pill agents-pill-${s.status}`, textContent: label }),
        ]),
        el('p', {
          className: 'muted agents-meta',
          textContent: `${s.device} · ${KIND[s.kind] ?? s.kind} · ${meta}${files}${exit}`,
        }),
        s.summary ? el('p', { className: 'agents-summary', textContent: s.summary }) : null,
        ...(s.prompts ?? [])
          .filter((p) => p.status === 'open')
          .slice(0, 1)
          .map((p) => promptCard(s, p, refresh)),
        el('div', { className: 'agents-card-actions' }, [
          s.kind === 'run'
            ? el('a', {
                className: 'small-button',
                href: `/fleet/agents/${s.id}`,
                textContent: 'Open terminal',
              })
            : el('a', {
                className: 'small-button',
                href: `/fleet/agents/${s.id}`,
                textContent: 'Details',
              }),
          ['finished', 'failed', 'lost'].includes(s.status)
            ? el('button', {
                type: 'button',
                className: 'small-button',
                textContent: 'Remove',
                onclick: async () => {
                  await call(`/api/fleet/agents/sessions/${s.id}`, { method: 'DELETE' }).catch(
                    () => {},
                  );
                  refresh();
                },
              })
            : null,
        ]),
      ]);
      group.append(card);
    }
    list.append(group);
  }
  const waiting = sessions.filter((s) => s.status === 'needs_input').length;
  document.title = `${waiting ? `(${waiting}) ` : ''}Agents — W3BS`;
  if ('setAppBadge' in navigator)
    (waiting ? navigator.setAppBadge(waiting) : navigator.clearAppBadge?.())?.catch?.(() => {});
}

let busy = false;
async function refresh() {
  if (busy) return;
  // Do not redraw under a half-typed answer.
  if (
    list.contains(document.activeElement) &&
    document.activeElement.tagName === 'INPUT' &&
    document.activeElement.value
  )
    return;
  busy = true;
  try {
    const { sessions } = await call('/api/fleet/agents/sessions');
    render(sessions);
  } catch {
  } finally {
    busy = false;
  }
}
render(data.sessions);
setInterval(() => document.visibilityState === 'visible' && refresh(), 4000);
document.addEventListener(
  'visibilitychange',
  () => document.visibilityState === 'visible' && refresh(),
);

// ------------------------------------------------------------------ push

const b64ToBytes = (b64) => {
  const s = atob(
    b64.replace(/-/g, '+').replace(/_/g, '/') + '='.repeat((4 - (b64.length % 4)) % 4),
  );
  return Uint8Array.from(s, (c) => c.charCodeAt(0));
};
function pushProblem() {
  if (!window.isSecureContext) return 'Notifications need HTTPS.';
  if (!('serviceWorker' in navigator)) return 'This browser has no service workers.';
  const ios = /iPad|iPhone|iPod/.test(navigator.userAgent);
  const standalone =
    window.matchMedia('(display-mode: standalone)').matches || navigator.standalone;
  if (ios && !standalone)
    return 'On iPhone or iPad: tap Share, then Add to Home Screen, open W3BS Agents from there and turn notifications on.';
  if (!('PushManager' in window)) return 'This browser cannot receive push notifications.';
  if (Notification.permission === 'denied')
    return 'Notifications are blocked for w3bs.org in your browser settings.';
  return null;
}
async function currentSub() {
  const reg = await navigator.serviceWorker.getRegistration('/');
  return reg ? reg.pushManager.getSubscription() : null;
}
async function showPushState() {
  const problem = pushProblem();
  if (problem) {
    pushStatus.textContent = problem;
    pushButton.disabled =
      Boolean(problem) && !/Home Screen/.test(problem) ? true : pushButton.disabled;
    return;
  }
  const sub = await currentSub().catch(() => null);
  pushButton.textContent = sub ? 'Send a test notification' : 'Turn on notifications';
  pushButton.dataset.on = sub ? '1' : '';
}
pushButton.addEventListener('click', async () => {
  const problem = pushProblem();
  if (problem) return (pushStatus.textContent = problem);
  try {
    if (pushButton.dataset.on) {
      const r = await call('/api/fleet/agents/push/test', { body: {} });
      pushStatus.textContent = r.sent
        ? `Sent to ${r.sent} device${r.sent === 1 ? '' : 's'}.`
        : r.reason || 'Nothing sent.';
      return;
    }
    pushStatus.textContent = 'Asking…';
    const permission = await Notification.requestPermission();
    if (permission !== 'granted')
      return (pushStatus.textContent = 'Notifications were not allowed.');
    const reg = await navigator.serviceWorker.register('/sw.js', { scope: '/' });
    await navigator.serviceWorker.ready;
    const { publicKey, error } = await call('/api/fleet/agents/push/key');
    if (!publicKey) return (pushStatus.textContent = error || 'Push is not set up on the server.');
    let sub = await reg.pushManager.getSubscription();
    const key = b64ToBytes(publicKey);
    if (sub && sub.options?.applicationServerKey) {
      const old = new Uint8Array(sub.options.applicationServerKey);
      if (old.length !== key.length || old.some((b, i) => b !== key[i])) {
        await sub.unsubscribe();
        sub = null;
      }
    }
    sub ??= await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: key });
    await call('/api/fleet/agents/push/subscribe', {
      body: { subscription: sub.toJSON(), label: navigator.userAgent.slice(0, 80) },
    });
    pushStatus.textContent = 'Notifications are on for this device.';
    showPushState();
  } catch (error) {
    pushStatus.textContent = /push service/i.test(error.message)
      ? 'The browser could not reach its push service (on Brave: enable "Use Google services for push messaging").'
      : error.message;
  }
});
showPushState();

// ------------------------------------------------------------------ install

let deferred = null;
window.addEventListener('beforeinstallprompt', (ev) => {
  ev.preventDefault();
  deferred = ev;
  installButton.hidden = false;
});
installButton.addEventListener('click', async () => {
  if (!deferred) return;
  deferred.prompt();
  await deferred.userChoice.catch(() => null);
  deferred = null;
  installButton.hidden = true;
});
if ('serviceWorker' in navigator)
  navigator.serviceWorker.register('/sw.js', { scope: '/' }).catch(() => {});

// ------------------------------------------------------------------ plan

function renderPlan(p) {
  const until = p.paid_until ? new Date(p.paid_until).toLocaleDateString() : null;
  const rows = [
    ['Plan', `${p.label}${until ? ` until ${until}` : ''}`],
    [
      'Computers',
      `${p.usage.devices.length} of ${p.devices}${p.usage.devices.length ? ` (${p.usage.devices.map((d) => d.name).join(', ')})` : ''}`,
    ],
    ['History', `${p.historyDays} days`],
    [
      'ask_human this month',
      `${p.usage.ask_human_this_month} of ${p.askHumanPerMonth.toLocaleString()}`,
    ],
    ['Share links', p.shareLinks ? 'Yes' : 'Pro'],
  ];
  const table = el('table', { className: 'platform-table fact-table' }, [
    el(
      'tbody',
      {},
      rows.map(([k, v]) =>
        el('tr', {}, [el('th', { scope: 'row', textContent: k }), el('td', { textContent: v })]),
      ),
    ),
  ]);
  const status = el('p', { className: 'form-status', role: 'status' });
  const buy = (offer, label) =>
    el('button', {
      type: 'button',
      className: 'button primary',
      textContent: label,
      disabled: !p.checkout,
      onclick: async () => {
        status.textContent = 'Opening CoinPay…';
        try {
          const r = await call('/api/fleet/agents/checkout', { body: { offer } });
          location.href = r.url;
        } catch (error) {
          status.textContent = error.message;
        }
      },
    });
  const offers = Object.entries(p.offers).map(([id, o]) =>
    buy(id, `${p.plan === 'pro' ? 'Add' : 'Get'} ${o.label} · $${o.amountUsd}`),
  );
  planBox.replaceChildren(
    table,
    el('div', { className: 'actions' }, offers),
    el('p', {
      className: 'muted',
      textContent:
        'Pay with crypto or PayPal on CoinPay. Each purchase adds its days to Pro; nothing renews by itself.',
    }),
    status,
  );
}
async function loadPlan() {
  const paid = new URLSearchParams(location.search).get('paid');
  if (paid) {
    for (let i = 0; i < 10; i++) {
      const r = await call(`/api/fleet/agents/checkout/${encodeURIComponent(paid)}/check`, {
        body: {},
      }).catch(() => null);
      if (r?.checkout === 'paid') break;
      await new Promise((res) => setTimeout(res, 3000));
    }
  }
  renderPlan(await call('/api/fleet/agents/plan'));
}
renderPlan({ ...data.plan, usage: data.usage, offers: data.offers, checkout: data.checkout });
loadPlan().catch(() => {});
