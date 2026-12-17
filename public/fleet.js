// w3bs.org/fleet: renders the signed-in person's fleet (joined machines merged with the
// OpenDevice inventory, through @profullstack/fleet on the server) and refreshes every 10 s.
import {
  bytes,
  cleanVolumeRows,
  itemVolume,
  reportVolumeLines,
  volumeRows,
} from './fleet-volumes.js';

const data = JSON.parse(document.getElementById('fleet-data').textContent);
const list = document.getElementById('fleet-list');
const summaryBox = document.getElementById('fleet-summary');
const devicesBox = document.getElementById('fleet-devices');
const ACTIONS = data.actions;
const HISTORY = data.history;
const PERMISSIONS = data.permissions;
const ACTION_PERMISSION = {
  refresh: 'system.refresh',
  update: 'system.update',
  'restart-desktop': 'desktop.restart',
};
// Run a command (declared up here: the first render() fills its machine list).
const runForm = document.querySelector('form[data-form="fleet-run"]');
const runMachines = document.getElementById('fleet-run-machines');
const runCurrent = document.getElementById('fleet-run-current');
const runHistory = document.getElementById('fleet-run-history');
// Clean a disk (declared up here too: render() fills its machine list).
const cleanForm = document.querySelector('form[data-form="fleet-clean"]');
const cleanSelect = document.getElementById('fleet-clean-machine');
const cleanState = document.getElementById('fleet-clean-state');

let latestMachines = data.machines;

async function call(path, { method = 'GET', body } = {}) {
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

const el = (tag, { dataset, ...props } = {}, children = []) => {
  const node = Object.assign(document.createElement(tag), props);
  Object.assign(node.dataset, dataset);
  for (const child of [].concat(children)) if (child != null) node.append(child);
  return node;
};

// Device classes are the OpenDevice profiles.
const PROFILES = {
  server: 'Server',
  desktop: 'Desktop',
  phone: 'Phone',
  tablet: 'Tablet',
  other: 'Other',
};
const ICONS = {
  server: ['M4 4h16v6H4z', 'M4 14h16v6H4z', 'M7 7h.01', 'M7 17h.01'],
  desktop: ['M3 4h18v12H3z', 'M8 20h8', 'M12 16v4'],
  phone: ['M7 2h10v20H7z', 'M11 18h2'],
  tablet: ['M4 3h16v18H4z', 'M11 17h2'],
  other: ['M12 3l9 5v8l-9 5-9-5V8z'],
  none: [
    'M12 3a9 9 0 1 0 0 18a9 9 0 1 0 0-18',
    'M9.5 9.5a2.5 2.5 0 1 1 3 2.4c-.6.2-1 .7-1 1.3v.8',
    'M12 17h.01',
  ],
};
const SVG = 'http://www.w3.org/2000/svg';
function icon(profile) {
  const svg = document.createElementNS(SVG, 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('aria-hidden', 'true');
  svg.setAttribute('class', 'fleet-icon');
  for (const d of ICONS[profile] || ICONS.none) {
    const path = document.createElementNS(SVG, 'path');
    path.setAttribute('d', d);
    svg.append(path);
  }
  return svg;
}
const classLabel = (profile) =>
  el('span', { className: 'fleet-class' }, [
    icon(profile),
    el('span', { textContent: PROFILES[profile] || 'Not in inventory' }),
  ]);
const money = (amount, currency) =>
  new Intl.NumberFormat('en-US', { style: 'currency', currency: currency || 'USD' }).format(amount);
const STATES = {
  unstated: 'unstated',
  grouped: 'shared bill',
  retired: 'retired',
  ended: 'ended',
  once: 'one-off',
};
const monthlyText = (monthly) => {
  if (!monthly) return '—';
  if (monthly.state === 'stated') return money(monthly.amount, monthly.currency);
  return STATES[monthly.state] || monthly.state;
};
// Per-interval shorthand for a bill that is not already monthly.
const PER = { year: 'yr', week: 'wk', day: 'day', hour: 'hr', once: 'one-off' };
// `monthly` is always a monthly run rate. When the invoice is on some other
// cadence, say so and mark the monthly number as the estimate it is, so nobody
// reads an annual $194 bill as $16.17 leaving the account every month.
const billedText = (billed) => {
  if (!billed || !billed.interval || billed.interval === 'month') return '';
  const per = PER[billed.interval];
  const amount = money(billed.amount, billed.currency);
  return per === 'one-off' ? `${amount} one-off` : `${amount} / ${per}`;
};
const costText = (monthly, billed) => {
  const base = monthlyText(monthly);
  if (monthly?.state !== 'stated') return base;
  const billedLabel = billedText(billed);
  return billedLabel ? `~${base} / mo · ${billedLabel}` : `${base} / mo`;
};
const pct = (part) =>
  part && part.total ? Math.round(((part.total - part.available) / part.total) * 100) : null;
const ago = (iso) => {
  if (!iso) return 'never';
  const s = Math.max(0, Math.round((Date.now() - Date.parse(iso)) / 1000));
  if (s < 60) return `${s}s ago`;
  if (s < 3600) return `${Math.round(s / 60)}m ago`;
  if (s < 86400) return `${Math.round(s / 3600)}h ago`;
  return `${Math.round(s / 86400)}d ago`;
};
const uptime = (s) => {
  if (!Number.isFinite(s)) return '?';
  const d = Math.floor(s / 86400);
  const h = Math.floor((s % 86400) / 3600);
  return d ? `${d}d ${h}h` : `${h}h ${Math.floor((s % 3600) / 60)}m`;
};
const meter = (label, value, detail) =>
  el('div', { className: 'fleet-meter' }, [
    el('span', { className: 'fleet-meter-label', textContent: label }),
    el('span', { className: 'fleet-bar' }, [
      el('span', {
        className: `fleet-fill${value >= 90 ? ' hot' : ''}`,
      }),
    ]),
    el('span', { className: 'fleet-meter-value', textContent: value == null ? '?' : `${value}%` }),
    el('span', { className: 'muted fleet-meter-detail', textContent: detail }),
  ]);

function card(machine) {
  const info = machine.info || {};
  const memPct = pct(info.mem);
  const diskPct = pct(info.disk);
  const meters = [
    meter(
      'Memory',
      memPct,
      info.mem ? `${bytes(info.mem.total - info.mem.available)} of ${bytes(info.mem.total)}` : '',
    ),
    meter(
      'Disk',
      diskPct,
      info.disk
        ? `${bytes(info.disk.total - info.disk.available)} of ${bytes(info.disk.total)} on ${info.disk.mount || '/'}`
        : '',
    ),
  ];
  const values = [memPct, diskPct];
  // Attached volumes (extra disks next to the root filesystem), one meter each: the mount
  // point, how full it is, free of size, and a mark on the large ones. Machines without
  // any show nothing extra.
  for (const volume of volumeRows(machine)) {
    const node = meter('Volume', volume.used_pct, volume.detail);
    node.classList.add('fleet-volume');
    node.title = volume.title;
    node
      .querySelector('.fleet-meter-detail')
      .prepend(
        el('code', { className: 'fleet-volume-mount', textContent: volume.mount }),
        ' ',
        volume.large
          ? el('span', { className: 'pill green fleet-volume-large', textContent: 'Large' })
          : null,
        volume.large ? ' ' : '',
      );
    meters.push(node);
    values.push(volume.used_pct);
  }
  // Width via the CSSOM, which a style-src 'self' CSP allows (inline style attributes it does not).
  meters.forEach((node, index) => {
    node.querySelector('.fleet-fill').style.width = `${Math.min(100, values[index] ?? 0)}%`;
  });
  const device = machine.device;
  const facts = [
    ['Device', device && `${PROFILES[device.profile] || device.profile} · ${device.name}`],
    ['Role', device?.role],
    ['Provider', device?.provider],
    ['Location', device?.location],
    ['Cost', device && costText(device.monthly, device.billed)],
    ['Host', info.hostname],
    ['OS', info.os],
    ['Kernel', info.kernel && `${info.kernel} ${info.arch || ''}`],
    ['CPUs', info.cpus],
    ['Load', info.load?.map((v) => v.toFixed(2)).join(' · ')],
    ['Uptime', uptime(info.uptime_s)],
    ['w3bs', info.w3bs_version],
    [
      'Desktop layer',
      info.desktop
        ? info.desktop.installed
          ? info.desktop.active
            ? 'running'
            : 'installed, stopped'
          : 'not installed'
        : '?',
    ],
    ['Agent user', info.user],
    [
      'Run commands',
      info.exec ? 'opted in on the machine' : 'not opted in (w3bs fleet allow-exec on)',
    ],
    [
      'Screen',
      info.screen &&
        `${info.screen.mode === 'control' ? 'view and control' : 'view only'} · ${
          info.screen.reachable ? 'VNC' : 'no VNC server answering on'
        } ${info.screen.vnc || ''}`,
    ],
  ].filter(([, v]) => v != null && v !== '');
  // The facts you scan for; the rest sits behind "More details".
  const PRIMARY = new Set(['Cost', 'Host', 'OS', 'Load', 'Uptime', 'w3bs', 'Run commands']);
  const factList = (rows) =>
    el(
      'dl',
      { className: 'fleet-facts' },
      rows.flatMap(([k, v]) => [
        el('dt', { textContent: k }),
        el('dd', { textContent: String(v) }),
      ]),
    );
  const primaryFacts = facts.filter(([k]) => PRIMARY.has(k));
  const moreFacts = facts.filter(([k]) => !PRIMARY.has(k));
  // Only tasks this machine allows get a button; the rest are one click away in Permissions.
  const actionButtons = Object.entries(ACTIONS)
    .filter(([action]) => machine.permissions?.[ACTION_PERMISSION[action]] === true)
    .map(([action, label]) =>
      el('button', {
        className: 'small-button',
        type: 'button',
        textContent: label,
        dataset: { action: 'queue', id: machine.id, name: action },
      }),
    );
  const capabilities = Object.entries(PERMISSIONS).map(([key, permission]) => {
    const screenReady =
      (key !== 'desktop.view' || Boolean(info.screen?.mode)) &&
      (key !== 'desktop.control' || info.screen?.mode === 'control') &&
      // Run commands can be turned off any time, but on only once the machine opted in.
      (key !== 'terminal.exec' || info.exec === true || machine.permissions?.[key] === true);
    const enabled = permission.available && screenReady;
    const unavailableReason = !permission.available
      ? `${permission.description} Not available in this Fleet agent yet.`
      : !screenReady
        ? key === 'desktop.view'
          ? 'Turn on screen sharing on the machine first.'
          : key === 'terminal.exec'
            ? 'On the machine, run w3bs fleet allow-exec on first (w3bs 0.1.24 or later).'
            : 'Set the machine screen mode to control first.'
        : permission.description;
    const input = el('input', {
      type: 'checkbox',
      checked: machine.permissions?.[key] === true,
      disabled: !enabled,
      dataset: enabled ? { permission: key, id: machine.id } : {},
    });
    return el('label', { className: `fleet-permission${enabled ? '' : ' unavailable'}` }, [
      input,
      el('span', {}, [
        el('strong', { textContent: permission.label }),
        el('small', { textContent: unavailableReason }),
      ]),
    ]);
  });
  const granted = Object.keys(PERMISSIONS).filter((k) => machine.permissions?.[k] === true).length;
  const permissionsPanel = el('details', { className: 'fleet-permissions' }, [
    el('summary', {
      textContent: `Permissions · ${granted ? `${granted} allowed` : 'all denied'}`,
    }),
    el('p', {
      className: 'muted',
      textContent:
        'Each task path uses the same server check. The local OS can still refuse desktop access.',
    }),
    el('div', { className: 'fleet-permission-list' }, capabilities),
  ]);
  const history = machine.actions.length
    ? el('details', { className: 'fleet-history' }, [
        el('summary', { textContent: `Recent actions (${machine.actions.length})` }),
        el(
          'ul',
          {},
          machine.actions.map((a) =>
            el('li', {}, [
              el('span', {
                className: `pill ${a.status === 'done' ? 'green' : a.status === 'failed' ? 'red' : ''}`,
                textContent: a.status,
              }),
              ` ${HISTORY[a.action] || a.action} · ${ago(a.created_at)}`,
              a.output
                ? el('pre', { className: 'instructions', textContent: a.output.slice(-2000) })
                : null,
            ]),
          ),
        ),
      ])
    : null;
  return el(
    'article',
    {
      className: 'inspector-panel fleet-card',
      id: `machine-${machine.id}`,
      dataset: { machine: machine.id },
    },
    [
      el('div', { className: 'fleet-head' }, [
        el('h3', {}, [
          el('span', {
            className: `fleet-dot ${machine.online ? 'on' : ''}`,
            title: machine.online ? 'online' : 'offline',
          }),
          icon(device?.profile),
          ` ${machine.name}`,
        ]),
        el('span', {
          className: 'muted',
          textContent: machine.online
            ? `online · ${ago(machine.last_seen_at)}`
            : `offline · last seen ${ago(machine.last_seen_at)}`,
        }),
      ]),
      el('div', { className: 'fleet-meters' }, meters),
      factList(primaryFacts),
      moreFacts.length
        ? el('details', { className: 'fleet-more' }, [
            el('summary', { textContent: 'More details' }),
            factList(moreFacts),
          ])
        : null,
      el('div', { className: 'fleet-actions' }, [
        info.screen &&
        machine.permissions?.['desktop.view'] &&
        (info.screen.mode !== 'control' || machine.permissions?.['desktop.control'])
          ? el('a', {
              className: `small-button fleet-screen-link${machine.screen_listening ? ' live' : ''}`,
              href: `/fleet/${encodeURIComponent(machine.id)}/screen`,
              textContent: 'View screen',
              title: machine.screen_listening
                ? 'Watch this machine\u2019s desktop'
                : 'The agent is not connected for screen sharing right now',
            })
          : info.screen
            ? el('span', {
                className: 'muted fleet-note',
                textContent: 'Screen access disabled by Fleet permissions.',
              })
            : null,
        ...actionButtons,
        machine.permissions?.['disk.clean'] === true && info.clean
          ? el('button', {
              className: 'small-button',
              type: 'button',
              textContent: 'Clean disk',
              title: info.clean_run
                ? 'diskpush clean run --apply: free every safe item now'
                : 'Needs w3bs 0.1.29 or later on the machine (Update w3bs packages)',
              disabled: !info.clean_run,
              dataset: { action: 'clean', id: machine.id },
            })
          : null,
        actionButtons.length === Object.keys(ACTIONS).length
          ? null
          : el('span', {
              className: 'muted fleet-note',
              textContent: actionButtons.length
                ? 'More tasks: allow them under Permissions.'
                : 'Tasks are off: allow them under Permissions.',
            }),
        el('button', {
          className: 'small-button fleet-remove',
          type: 'button',
          textContent: 'Remove',
          dataset: { action: 'remove', id: machine.id, name: machine.name },
        }),
      ]),
      permissionsPanel,
      history,
    ],
  );
}

// One row per device: joined machines first (with or without an inventory device),
// then inventory devices that have no agent.
function deviceTable(view) {
  const rows = [
    ...view.machines.map((m) => ({
      href: `#machine-${m.id}`,
      profile: m.device?.profile,
      name: m.device && m.device.name !== m.name ? `${m.name} (${m.device.name})` : m.name,
      provider: m.device?.provider,
      agent: el('span', {
        className: `pill ${m.online ? 'green' : ''}`,
        textContent: m.online ? 'online' : 'offline',
      }),
      monthly: m.device?.monthly,
      sale: m.device?.sale,
      inInventory: Boolean(m.device),
    })),
    ...view.devices.map((d) => ({
      profile: d.profile,
      name: d.name,
      provider: d.provider,
      role: d.role,
      agent: el('a', {
        className: 'inline-link fleet-join-hint',
        href: '#fleet-name',
        textContent:
          d.profile === 'server' || d.profile === 'desktop' ? 'no agent: join' : 'no agent',
        title:
          d.profile === 'server' || d.profile === 'desktop'
            ? `Make a join command below and run it on ${d.name}; it matches by name or hostname.`
            : 'Phones and tablets are listed from the inventory; the W3BS app agent is not out yet.',
      }),
      monthly: d.monthly,
      sale: d.sale,
      inInventory: true,
    })),
  ];
  if (!rows.length) return null;
  const s = view.summary;
  return el('table', { className: 'fleet-table' }, [
    el('thead', {}, [
      el('tr', {}, [
        el('th', { scope: 'col', textContent: 'Class' }),
        el('th', { scope: 'col', textContent: 'Device' }),
        el('th', { scope: 'col', className: 'fleet-col-provider', textContent: 'Provider' }),
        el('th', { scope: 'col', textContent: 'Agent' }),
        el('th', { scope: 'col', className: 'fleet-num', textContent: 'Cost $/mo' }),
        el('th', {
          scope: 'col',
          className: 'fleet-num fleet-col-sell',
          textContent: 'Sell $/mo',
          title: `Sales price: ${s.markup ?? 2}x cost`,
        }),
      ]),
    ]),
    el(
      'tbody',
      {},
      rows.map((r) =>
        el('tr', { className: r.inInventory ? '' : 'fleet-row-extra' }, [
          el('td', {}, [classLabel(r.profile)]),
          el('td', {}, [
            r.href
              ? el('a', {
                  className: 'fleet-device-name inline-link',
                  href: r.href,
                  textContent: r.name,
                })
              : el('span', { className: 'fleet-device-name', textContent: r.name }),
            r.role
              ? el('span', { className: 'muted fleet-device-role', textContent: r.role })
              : null,
          ]),
          el('td', { className: 'fleet-col-provider', textContent: r.provider || '—' }),
          el('td', {}, [r.agent]),
          el('td', {
            className: `fleet-num${r.monthly?.state === 'stated' ? '' : ' muted'}`,
            textContent:
              r.monthly?.state === 'stated' && billedText(r.billed)
                ? `~${monthlyText(r.monthly)}`
                : monthlyText(r.monthly),
            title: billedText(r.billed) ? `billed ${billedText(r.billed)}` : '',
          }),
          el('td', {
            className: `fleet-num fleet-col-sell${r.sale?.state === 'stated' ? '' : ' muted'}`,
            textContent: r.sale ? monthlyText(r.sale) : '—',
          }),
        ]),
      ),
    ),
    s.devices
      ? el('tfoot', {}, [
          el('tr', {}, [
            el('th', {
              scope: 'row',
              colSpan: 2,
              className: 'fleet-total-label',
              textContent: 'Monthly total',
            }),
            el('td', { className: 'fleet-col-provider' }),
            el('td', {
              className: 'muted',
              textContent: s.unstated.length ? `${s.unstated.length} unstated` : '',
            }),
            el('td', { className: 'fleet-num fleet-total', textContent: s.monthly_text }),
            el('td', {
              className: 'fleet-num fleet-total fleet-col-sell',
              textContent: s.sale_text ?? '',
            }),
          ]),
        ])
      : null,
  ]);
}

function summary(view) {
  const s = view.summary;
  const stats = s.devices
    ? [
        [String(s.devices), s.devices === 1 ? 'device' : 'devices'],
        [String(s.machines), 'joined'],
        [String(s.agentless), 'without an agent'],
        [s.monthly_text, 'cost a month'],
        [s.sale_text ?? '—', `sales price a month (${s.markup ?? 2}x)`],
        [String(s.unstated.length), 'cost unstated'],
      ]
    : [[String(s.machines), s.machines === 1 ? 'machine' : 'machines']];
  summaryBox.replaceChildren(
    ...stats.map(([value, label]) =>
      el('div', { className: 'fleet-stat' }, [
        el('strong', { textContent: value }),
        el('span', { className: 'muted', textContent: label }),
      ]),
    ),
  );
  const state = document.getElementById('fleet-inventory-state');
  if (state)
    state.textContent = s.inventory_updated_at
      ? `Inventory: ${s.devices} devices, imported ${ago(s.inventory_updated_at)}. Importing again replaces it.`
      : 'No inventory yet.';
}

function render(view) {
  summary(view);
  latestMachines = view.machines;
  runTargets(view.machines);
  cleanTargets(view.machines);
  const table = deviceTable(view);
  devicesBox.replaceChildren(...(table ? [table] : []));
  list.replaceChildren(
    ...(view.machines.length
      ? view.machines.map(card)
      : view.devices.length
        ? []
        : [
            el('div', { className: 'empty' }, [
              el('h2', { textContent: 'No devices yet.' }),
              el('p', {
                textContent:
                  'Make a join command and run it on a server or desktop, or import an OpenDevice inventory.',
              }),
              el('div', { className: 'actions' }, [
                el('a', { className: 'button primary', href: '#add', textContent: 'Add a device' }),
                el('a', {
                  className: 'button',
                  href: '#inventory',
                  textContent: 'Import inventory',
                }),
              ]),
            ]),
          ]),
  );
}
render(data);

let timer;
async function refresh() {
  try {
    const open = new Set(
      [...list.querySelectorAll('details[open]')].map(
        (d) => `${d.closest('.fleet-card')?.dataset.machine}:${d.className}`,
      ),
    );
    render(await call('/api/fleet'));
    for (const d of list.querySelectorAll('details'))
      if (open.has(`${d.closest('.fleet-card')?.dataset.machine}:${d.className}`)) d.open = true;
  } catch {
    // Keep showing the last state; the next tick tries again.
  }
  clearTimeout(timer);
  timer = setTimeout(refresh, 10_000);
}
timer = setTimeout(refresh, 10_000);

document.addEventListener('click', async (event) => {
  const button = event.target.closest('button[data-action]');
  if (!button) return;
  const { action, id, name } = button.dataset;
  if (action === 'clean') {
    cleanSelect.value = id;
    document.getElementById('clean').scrollIntoView({ behavior: 'smooth', block: 'start' });
    cleanForm.requestSubmit(cleanForm.querySelector('button[value="run"]'));
    return;
  }
  if (action === 'copy-command') {
    await navigator.clipboard
      ?.writeText(document.getElementById('fleet-command').textContent)
      .catch(() => {});
    button.textContent = 'Copied';
    return;
  }
  if (action === 'remove' && !confirm(`Remove ${name} from your fleet? Its agent stops reporting.`))
    return;
  button.disabled = true;
  try {
    if (action === 'queue')
      await call(`/api/fleet/machines/${encodeURIComponent(id)}/actions`, {
        method: 'POST',
        body: { action: name },
      });
    if (action === 'remove')
      await call(`/api/fleet/machines/${encodeURIComponent(id)}`, { method: 'DELETE' });
    await refresh();
  } catch (error) {
    alert(error.message);
  } finally {
    button.disabled = false;
  }
});

document.addEventListener('change', async (event) => {
  const input = event.target.closest('input[data-permission]');
  if (!input) return;
  const { permission, id } = input.dataset;
  const enabled = input.checked;
  input.disabled = true;
  try {
    await call(`/api/fleet/machines/${encodeURIComponent(id)}/permissions`, {
      method: 'PATCH',
      body: { permission, enabled },
    });
    await refresh();
  } catch (error) {
    input.checked = !enabled;
    alert(error.message);
  } finally {
    input.disabled = false;
  }
});

const form = document.querySelector('form[data-form="fleet-token"]');
form.addEventListener('submit', async (event) => {
  event.preventDefault();
  const status = form.querySelector('.form-status');
  status.textContent = '';
  try {
    const values = new FormData(form);
    const { command } = await call('/api/fleet/tokens', {
      method: 'POST',
      body: {
        name: values.get('name') || undefined,
        allowActions: values.get('allowActions') === '1',
        allowExec: values.get('allowExec') === '1',
        screen: values.get('screen') || undefined,
      },
    });
    document.getElementById('fleet-command').textContent = command;
    document.querySelector('.fleet-command').hidden = false;
  } catch (error) {
    status.textContent = error.message;
  }
});

const inventoryForm = document.querySelector('form[data-form="fleet-inventory"]');
inventoryForm?.addEventListener('submit', async (event) => {
  event.preventDefault();
  const status = inventoryForm.querySelector('.form-status');
  status.textContent = '';
  const file = inventoryForm.querySelector('input[type="file"]').files[0];
  if (!file) return;
  try {
    let doc;
    try {
      doc = JSON.parse(await file.text());
    } catch {
      throw new Error(`${file.name} is not JSON.`);
    }
    const saved = await call('/api/fleet/inventory', { method: 'PUT', body: doc });
    status.textContent = `Imported ${saved.devices} devices${saved.warnings.length ? ` (${saved.warnings.length} warnings)` : ''}.`;
    inventoryForm.reset();
    await refresh();
  } catch (error) {
    status.textContent = error.message;
  }
});

// ------------------------------------------------------------------ Run a command
function canRun(m) {
  return m.permissions?.['terminal.exec'] === true && m.info?.exec === true;
}

// One checkbox per joined machine; ticks survive the 10 s refresh.
function runTargets(machines) {
  if (!runMachines) return;
  const ticked = new Set(
    [...runMachines.querySelectorAll('input:checked')].map((input) => input.value),
  );
  const all = runForm?.elements.all?.checked;
  runMachines.replaceChildren(
    ...(machines.length
      ? machines.map((m) => {
          const ok = canRun(m);
          const why = ok
            ? m.online
              ? ''
              : 'offline: runs if it checks in within 15 minutes'
            : m.permissions?.['terminal.exec']
              ? 'not opted in on the machine (w3bs fleet allow-exec on)'
              : 'Run commands permission is off';
          return el('label', { className: `consent${ok ? '' : ' unavailable'}` }, [
            el('input', {
              type: 'checkbox',
              name: 'machine',
              value: m.id,
              checked: ok && (all || ticked.has(m.id)),
              disabled: !ok || all,
            }),
            ` ${m.name}`,
            why ? el('small', { className: 'muted', textContent: ` · ${why}` }) : null,
          ]);
        })
      : [el('p', { className: 'muted', textContent: 'No joined machines yet.' })]),
  );
}
const STATUS_CLASS = { done: 'green', failed: 'red', skipped: '' };
function resultView(r) {
  const failed = r.status === 'done' && r.exit_code !== 0 && r.exit_code != null;
  return el('article', { className: 'fleet-run-result' }, [
    el('div', { className: 'fleet-head' }, [
      el('strong', { textContent: r.machine_name || r.machine_id }),
      el('span', {
        className: `pill ${failed ? 'red' : (STATUS_CLASS[r.status] ?? '')}`,
        textContent: r.exit_code != null ? `${r.status} · exit ${r.exit_code}` : r.status,
      }),
    ]),
    r.reason ? el('p', { className: 'muted', textContent: r.reason }) : null,
    r.stdout ? el('pre', { className: 'instructions', textContent: r.stdout }) : null,
    r.stderr ? el('pre', { className: 'instructions fleet-stderr', textContent: r.stderr }) : null,
  ]);
}
function runView(run) {
  const counts = Object.entries(run.counts || {})
    .map(([k, n]) => `${n} ${k}`)
    .join(' · ');
  return el('div', {}, [
    el('p', {}, [
      el('code', { textContent: run.command }),
      el('span', {
        className: 'muted',
        textContent: ` · ${ago(run.created_at)} · ${counts}${run.finished ? '' : ' · waiting…'}`,
      }),
    ]),
    ...run.results.map(resultView),
  ]);
}

let runTimer;
// A finished run: the stored audit record with each machine's output tail.
async function showStoredRun(id, into = runCurrent) {
  const run = await call(`/api/fleet/runs/${encodeURIComponent(id)}`);
  into.replaceChildren(runView(run));
  return run;
}
// A running run, live: Server-Sent Events from /api/fleet/runs/<id>/stream, one pane per
// machine; Cancel stops it everywhere. Ends with the stored record.
function followRun(id, into = runCurrent, onDone) {
  clearTimeout(runTimer);
  into.liveSource?.close();
  const panes = new Map();
  const head = el('p', {}, []);
  const cancel = el('button', {
    type: 'button',
    className: 'small-button',
    textContent: 'Cancel',
    onclick: async () => {
      cancel.disabled = true;
      try {
        await call(`/api/fleet/runs/${encodeURIComponent(id)}/cancel`, {
          method: 'POST',
          body: {},
        });
        cancel.textContent = 'Cancelling…';
      } catch (error) {
        cancel.textContent = error.message;
      }
    },
  });
  const box = el('div', { className: 'fleet-live' }, [head, cancel]);
  into.replaceChildren(box);
  const pane = (machineId, name) => {
    let p = panes.get(machineId);
    if (!p) {
      const pill = el('span', { className: 'pill', textContent: 'running' });
      const pre = el('pre', { className: 'instructions fleet-live-out' });
      p = { pill, pre };
      box.append(
        el('article', { className: 'fleet-run-result' }, [
          el('div', { className: 'fleet-head' }, [
            el('strong', { textContent: name || machineId }),
            pill,
          ]),
          pre,
        ]),
      );
      panes.set(machineId, p);
    }
    return p;
  };
  const source = new EventSource(`/api/fleet/runs/${encodeURIComponent(id)}/stream`);
  into.liveSource = source;
  source.addEventListener('run', (ev) => {
    const run = JSON.parse(ev.data);
    head.replaceChildren(
      el('code', { textContent: run.command }),
      el('span', { className: 'muted', textContent: ' · live' }),
    );
    for (const r of run.results)
      if (r.status === 'skipped') {
        const p = pane(r.machine_id, r.machine_name);
        p.pill.textContent = 'skipped';
        p.pre.textContent = r.reason;
      } else pane(r.machine_id, r.machine_name);
  });
  source.addEventListener('output', (ev) => {
    const c = JSON.parse(ev.data);
    const p = pane(c.machine_id, c.machine);
    const stick = p.pre.scrollTop + p.pre.clientHeight >= p.pre.scrollHeight - 8;
    p.pre.append(
      c.stream === 'stderr'
        ? el('span', { className: 'fleet-stderr', textContent: c.data })
        : c.data,
    );
    if (p.pre.childNodes.length > 4000) p.pre.firstChild.remove();
    if (stick) p.pre.scrollTop = p.pre.scrollHeight;
  });
  source.addEventListener('exit', (ev) => {
    const x = JSON.parse(ev.data);
    const p = pane(x.machine_id, x.machine);
    const secs = x.duration_ms != null ? ` · ${(x.duration_ms / 1000).toFixed(1)}s` : '';
    p.pill.textContent = `${x.exit_code != null ? `exit ${x.exit_code}` : x.status}${secs}`;
    p.pill.className = `pill ${x.status === 'done' && x.exit_code === 0 ? 'green' : 'red'}`;
    if (x.reason)
      p.pre.append(el('span', { className: 'fleet-stderr', textContent: `\n${x.reason}\n` }));
  });
  source.addEventListener('done', () => {
    source.close();
    cancel.remove();
    head.append(el('span', { className: 'muted', textContent: ' · finished' }));
    loadRuns();
    onDone?.();
  });
  source.onerror = () => {
    if (source.readyState === EventSource.CLOSED) return;
  };
}
async function watchRun(id) {
  try {
    const run = await call(`/api/fleet/runs/${encodeURIComponent(id)}`);
    if (run.finished) runCurrent.replaceChildren(runView(run));
    else followRun(id);
  } catch (error) {
    runCurrent.replaceChildren(el('p', { className: 'form-status', textContent: error.message }));
  }
}

async function loadRuns() {
  if (!runHistory) return;
  try {
    const list = await call('/api/fleet/runs');
    runHistory.replaceChildren(
      ...(list.length
        ? [
            el(
              'ul',
              {},
              list.map((run) =>
                el('li', {}, [
                  el('button', {
                    className: 'small-button',
                    type: 'button',
                    textContent: 'Show',
                    dataset: { action: 'show-run', id: run.id },
                  }),
                  ' ',
                  el('code', { textContent: run.command.slice(0, 120) }),
                  el('span', {
                    className: 'muted',
                    textContent: ` · ${ago(run.created_at)} · ${Object.entries(run.counts)
                      .map(([k, n]) => `${n} ${k}`)
                      .join(' · ')}`,
                  }),
                ]),
              ),
            ),
          ]
        : [el('p', { className: 'muted', textContent: 'No runs yet.' })]),
    );
  } catch {
    // The next run reloads it.
  }
}
loadRuns();

runForm?.elements.all?.addEventListener('change', () => runTargets(latestMachines));
document.addEventListener('click', (event) => {
  const button = event.target.closest('button[data-action="show-run"]');
  if (button) watchRun(button.dataset.id);
});
runForm?.addEventListener('submit', async (event) => {
  event.preventDefault();
  const status = runForm.querySelector('.form-status');
  status.textContent = '';
  const values = new FormData(runForm);
  const command = String(values.get('command') || '');
  const all = values.get('all') === '1';
  const machineIds = all ? 'all' : values.getAll('machine').map(String);
  if (!all && !machineIds.length) {
    status.textContent = 'Tick at least one machine, or All.';
    return;
  }
  const where = all ? 'every machine with Run commands' : `${machineIds.length} machine(s)`;
  if (!confirm(`Run this on ${where}?\n\n${command}`)) return;
  const button = runForm.querySelector('button[type="submit"]');
  button.disabled = true;
  try {
    const run = await call('/api/fleet/runs', {
      method: 'POST',
      body: { command, timeoutSec: Number(values.get('timeoutSec')) || undefined, machineIds },
    });
    status.textContent = `Queued on ${run.queued}, skipped ${run.skipped}.`;
    if (run.queued) followRun(run.id);
    else await showStoredRun(run.id);
  } catch (error) {
    status.textContent = error.message;
  } finally {
    button.disabled = false;
  }
});

// ------------------------------------------------------------------ disk clean (DiskPush)
function GB(b) {
  return Number.isFinite(b) ? `${(b / 1e9).toFixed(1)} GB` : '?';
}
function cleanTargets(machines) {
  if (!cleanSelect) return;
  const keep = cleanSelect.value;
  cleanSelect.replaceChildren(
    ...machines.map((m) => {
      const ok = m.permissions?.['disk.clean'] && m.info?.clean;
      const free = m.info?.disk?.available != null ? ` · ${GB(m.info.disk.available)} free` : '';
      return el('option', {
        value: m.id,
        textContent: `${m.name}${free}${ok ? '' : m.info?.clean ? ' (Clean the disk permission is off)' : ' (needs w3bs 0.1.26+ and allow-exec on)'}`,
        disabled: !ok,
      });
    }),
  );
  if ([...cleanSelect.options].some((o) => o.value === keep)) cleanSelect.value = keep;
  else {
    const first = [...cleanSelect.options].find((o) => !o.disabled);
    if (first) cleanSelect.value = first.value;
  }
}
const SAFETY = {
  safe: ['SAFE', 'green'],
  'safe-if-idle': ['IF IDLE', ''],
  human: ['NEEDS A PERSON', 'red'],
};
async function showClean(id) {
  if (!id || !cleanState) return;
  const st = await call(`/api/fleet/machines/${encodeURIComponent(id)}/clean`).catch(() => null);
  if (!st) return;
  const apply = cleanForm.querySelector('button[value="apply"]');
  const parts = [];
  if (st.disk)
    parts.push(
      el('p', {
        textContent: `${st.name}: ${GB(st.disk.available)} free of ${GB(st.disk.total)} on ${st.disk.mount || '/'}`,
      }),
    );
  if (st.applied)
    parts.push(
      el('p', {
        className: 'fleet-clean-freed',
        textContent: `Last clean ${ago(st.applied.created_at)}: freed ${GB(st.applied.freedBytes)}.`,
      }),
    );
  // What that clean freed on each filesystem (the root and every attached volume), with
  // the free space before and after.
  const freedRows = cleanVolumeRows(st.applied);
  if (freedRows.length)
    parts.push(
      el(
        'ul',
        { className: 'fleet-clean-volumes muted' },
        freedRows.map((v) => el('li', { textContent: v.text })),
      ),
    );
  const items = st.report?.items ?? [];
  const safe = items.filter((i) => i.safety === 'safe' && i.eligible);
  const fresh = st.report && Date.now() - Date.parse(st.report.created_at) < 60 * 60_000;
  apply.disabled = !(fresh && safe.length);
  apply.textContent =
    safe.length && fresh
      ? `Free safe items (${GB(safe.reduce((n, i) => n + (i.bytes || 0), 0))})`
      : 'Free safe items';
  if (st.report) {
    parts.push(
      el('p', {
        className: 'muted',
        textContent: `Report ${ago(st.report.created_at)}: ${items.length} items, ${safe.length} safe to free now.${fresh ? '' : ' Older than an hour: make a new report before cleaning.'}`,
      }),
    );
    for (const line of reportVolumeLines(st.report))
      parts.push(el('p', { className: 'muted', textContent: line }));
    parts.push(
      el('div', { className: 'table-wrap' }, [
        el('table', { className: 'platform-table fleet-clean-table' }, [
          el('thead', {}, [
            el(
              'tr',
              {},
              ['Safety', 'Size', 'What', 'Why'].map((h) =>
                el('th', { scope: 'col', textContent: h }),
              ),
            ),
          ]),
          el(
            'tbody',
            {},
            items.slice(0, 200).map((i) => {
              const [label, tone] = SAFETY[i.safety] ?? [i.safety, ''];
              return el('tr', {}, [
                el('td', {}, [
                  el('span', {
                    className: `pill ${i.eligible || i.safety !== 'safe' ? tone : ''}`,
                    textContent: i.safety === 'safe' && !i.eligible ? 'SAFE, NOT NOW' : label,
                  }),
                ]),
                el('td', {
                  className: 'fleet-num',
                  textContent: `${i.upTo ? '≥ ' : ''}${GB(i.bytes)}`,
                }),
                el('td', {}, [
                  el('strong', { textContent: i.title }),
                  i.path ? el('div', { className: 'muted break', textContent: i.path }) : null,
                  itemVolume(st.report, i)
                    ? el('span', {
                        className: 'pill',
                        textContent: `on ${itemVolume(st.report, i)}`,
                        title: 'On an attached volume',
                      })
                    : null,
                ]),
                el('td', {
                  className: 'muted',
                  textContent:
                    i.safety === 'human' && i.suggested
                      ? `${i.why} By hand: ${i.suggested}`
                      : i.why,
                }),
              ]);
            }),
          ),
        ]),
      ]),
    );
  }
  cleanState.replaceChildren(...parts);
}
cleanSelect?.addEventListener('change', () => showClean(cleanSelect.value));
cleanForm?.addEventListener('submit', async (event) => {
  event.preventDefault();
  const mode = ['apply', 'run'].includes(event.submitter?.value) ? event.submitter.value : 'report';
  const status = cleanForm.querySelector('.form-status');
  const id = cleanSelect.value;
  if (!id) return (status.textContent = 'Pick a machine that allows Clean the disk.');
  const name = cleanSelect.selectedOptions[0]?.textContent.split(' · ')[0] ?? 'this machine';
  if (mode === 'apply' && !confirm('Free the items the latest report marked safe on this machine?'))
    return;
  if (
    mode === 'run' &&
    !confirm(
      `Run diskpush clean run --apply on ${name}?\n\nIt frees every eligible item DiskPush finds, on the system disk and on every attached volume: caches, rotated logs, old unused images, stale partial files, and build output idle for days. Databases, backups, volumes and containers are never removed; on an attached volume, c0mpute data, Docker and database data, archives, deployed sites, downloads and .config trees are never touched.`,
    )
  )
    return;
  status.textContent =
    mode === 'report' ? 'Reading the disk (a few minutes on a big machine)…' : 'Cleaning…';
  try {
    const run = await call(`/api/fleet/machines/${encodeURIComponent(id)}/clean`, {
      method: 'POST',
      body: { mode },
    });
    const live = el('div');
    cleanState.replaceChildren(live);
    followRun(run.id, live, () => {
      status.textContent = mode === 'report' ? 'Report ready.' : 'Done.';
      showClean(id);
    });
  } catch (error) {
    status.textContent = error.message;
  }
});
cleanTargets(latestMachines);
showClean(cleanSelect?.value);
