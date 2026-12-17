// Attached volumes on the fleet: what the server keeps from an agent's report, what the
// API and the page hand back, and what the page says about each volume.
import test from 'node:test';
import assert from 'node:assert/strict';
import { startServer } from '../src/server.mjs';
import { openStore } from '../src/store.mjs';
import { cleanVolumes, LARGE_VOLUME_BYTES, VOLUME_LIMITS } from '../src/fleet.mjs';
import {
  bytes,
  cleanVolumeRows,
  itemVolume,
  reportVolumeLines,
  volumeRows,
} from '../public/fleet-volumes.js';

const ORIGIN = 'http://localhost:3000';
const GIB = 1024 ** 3;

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
  const user = async (username) => {
    const signup = await accounts.startSignup({ username, email: `${username}@example.com` });
    const { user: created } = await accounts.consumeLink(signup.link);
    return `w3bs_session=${await accounts.createSession(created.id)}`;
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
  return { http, user, close: () => instance.close() };
}

const INFO = {
  hostname: 'seed.vienna.example',
  os: 'Ubuntu 24.04.3 LTS',
  arch: 'x86_64',
  cpus: 8,
  mem: { total: 32e9, available: 12e9 },
  disk: { mount: '/', total: 150 * GIB, available: 60 * GIB },
  w3bs_version: '0.1.30',
};
const VDB = {
  mount: '/mnt/vdb',
  device: '/dev/vdb',
  fs: 'ext4',
  total: 3700 * GIB,
  available: 3100 * GIB,
};
const SCRATCH = {
  mount: '/mnt/scratch',
  device: '/dev/vdc1',
  fs: 'xfs',
  total: 50 * GIB,
  available: 49 * GIB,
};

test('cleanVolumes keeps well-formed volumes and drops the rest, one entry at a time', () => {
  assert.equal(cleanVolumes(undefined), undefined, 'an old agent sends nothing');
  assert.equal(cleanVolumes('x'), undefined);
  assert.equal(cleanVolumes({ mount: '/mnt/vdb' }), undefined);
  assert.deepEqual(cleanVolumes([]), []);
  const cleaned = cleanVolumes([
    VDB,
    null,
    'text',
    [VDB],
    { ...VDB, mount: 'relative' },
    { ...VDB, mount: '/' },
    { ...VDB, mount: '' },
    { ...VDB, mount: 7 },
    { ...VDB, mount: `/mnt/${'x'.repeat(300)}` },
    { ...VDB, mount: '/mnt/new\nline' },
    { ...VDB, mount: '/mnt/‮gpj.exe' },
    { ...VDB, mount: '/mnt/a', total: '100' },
    { ...VDB, mount: '/mnt/b', total: 0 },
    { ...VDB, mount: '/mnt/c', total: -5 },
    { ...VDB, mount: '/mnt/d', total: Infinity },
    { ...VDB, mount: '/mnt/e', total: 1e30 },
    { ...VDB, mount: '/mnt/f', available: -1 },
    { ...VDB, mount: '/mnt/g', available: VDB.total + 1 },
    { ...VDB, mount: '/mnt/h', available: null },
    { ...VDB, available: 1 }, // the same mount point twice: the first one stays
    // Kept, without the fields that are not plain short text.
    { ...SCRATCH, device: { path: '/dev/vdc1' }, fs: 'x'.repeat(40), extra: '<script>' },
    {
      mount: '/mnt/<img src=x onerror=alert(1)>',
      device: '/dev/sdb1',
      fs: 'ext4',
      total: 20.9 * GIB,
      available: 0.5,
    },
  ]);
  assert.deepEqual(cleaned, [
    VDB,
    {
      mount: '/mnt/scratch',
      device: undefined,
      fs: undefined,
      total: 50 * GIB,
      available: 49 * GIB,
    },
    {
      mount: '/mnt/<img src=x onerror=alert(1)>',
      device: '/dev/sdb1',
      fs: 'ext4',
      total: Math.floor(20.9 * GIB),
      available: 0,
    },
  ]);
  // Capped: at most 16 kept, and only the first 64 entries are even looked at.
  const many = Array.from({ length: 200 }, (_, i) => ({ ...VDB, mount: `/mnt/d${i}` }));
  assert.equal(cleanVolumes(many).length, VOLUME_LIMITS.count);
  const lateGood = [...Array.from({ length: VOLUME_LIMITS.scanned }, () => null), VDB];
  assert.deepEqual(cleanVolumes(lateGood), []);
});

test('fleet API and page list each machine’s attached volumes; old agents still work', async () => {
  const t = await boot();
  try {
    const owner = await t.user('vera');
    const join = async (name, info) => {
      const { token } = await (
        await t.http('/api/fleet/tokens', { cookie: owner, body: { name } })
      ).json();
      const res = await t.http('/api/fleet/join', { body: { token, info } });
      assert.equal(res.status, 200);
      return res.json();
    };
    // A 0.1.30 agent with two volumes and one bad entry; an agent from before volumes.
    const seed = await join('seed.vienna', {
      ...INFO,
      volumes: [SCRATCH, VDB, { mount: '/mnt/bad', total: 'big', available: 1 }],
    });
    const { volumes: _none, w3bs_version: _v, ...oldInfo } = INFO;
    const legacy = await join('legacy', { ...oldInfo, w3bs_version: '0.1.29' });

    for (const path of ['/api/fleet/machines', '/api/fleet']) {
      const body = await (await t.http(path, { cookie: owner })).json();
      const machines = Array.isArray(body) ? body : body.machines;
      const byName = Object.fromEntries(machines.map((m) => [m.name, m]));
      assert.deepEqual(
        byName['seed.vienna'].volumes,
        [
          { ...SCRATCH, large: false },
          { ...VDB, large: true },
        ],
        path,
      );
      assert.deepEqual(byName['seed.vienna'].info.volumes, [SCRATCH, VDB], path);
      // The root disk still rides next to them, as before.
      assert.deepEqual(byName['seed.vienna'].info.disk, INFO.disk);
      assert.deepEqual(byName.legacy.volumes, [], 'always an array');
      assert.equal('volumes' in byName.legacy.info, false, 'nothing invented for an old agent');
      assert.equal(byName.legacy.online, true);
    }
    assert.ok(VDB.total >= LARGE_VOLUME_BYTES && SCRATCH.total < LARGE_VOLUME_BYTES);

    // A later heartbeat replaces the list: a volume that was detached is gone, and an old
    // CLI that reports nothing reads as no volumes instead of failing.
    const beat = (machine, info) =>
      t.http('/api/fleet/heartbeat', { bearer: machine.agent_key, body: { info } });
    assert.equal((await beat(seed, { ...INFO, volumes: [VDB] })).status, 200);
    assert.equal((await beat(legacy, { ...oldInfo, volumes: 'nonsense' })).status, 200);
    let list = await (await t.http('/api/fleet/machines', { cookie: owner })).json();
    assert.deepEqual(
      list.find((m) => m.name === 'seed.vienna').volumes.map((v) => v.mount),
      ['/mnt/vdb'],
    );
    assert.deepEqual(list.find((m) => m.name === 'legacy').volumes, []);
    assert.equal((await beat(seed, { ...INFO, volumes: [] })).status, 200);
    list = await (await t.http('/api/fleet/machines', { cookie: owner })).json();
    assert.deepEqual(list.find((m) => m.name === 'seed.vienna').volumes, []);
    assert.deepEqual(list.find((m) => m.name === 'seed.vienna').info.volumes, []);

    // The page carries the same data for fleet.js, with markup-looking text inert: every
    // `<` in the embedded JSON is escaped, and the card is built with textContent.
    const hostile = '/mnt/</script><script>alert(1)</script>';
    await beat(seed, { ...INFO, volumes: [VDB, { ...SCRATCH, mount: hostile }] });
    const html = await (await t.http('/fleet', { cookie: owner })).text();
    const embedded = html.match(
      /<script type="application\/json" id="fleet-data">([\s\S]*?)<\/script>/,
    )[1];
    assert.equal(embedded.includes('<'), false);
    assert.equal(html.includes('<script>alert(1)</script>'), false);
    const data = JSON.parse(embedded);
    const shown = data.machines.find((m) => m.name === 'seed.vienna');
    assert.deepEqual(
      shown.volumes.map((v) => [v.mount, v.large]),
      [
        ['/mnt/vdb', true],
        [hostile, false],
      ],
    );
    assert.deepEqual(
      volumeRows(shown).map((r) => [r.mount, r.size, r.free, r.used_pct, r.large]),
      [
        [hostile, '50 GB', '49 GB', 2, false],
        ['/mnt/vdb', '3.6 TB', '3.0 TB', 16, true],
      ],
    );
    assert.deepEqual(volumeRows(data.machines.find((m) => m.name === 'legacy')), []);

    // fleet.js loads the volume module from the same origin.
    const script = await (await t.http('/assets/fleet.js')).text();
    assert.match(script, /from '\.\/fleet-volumes\.js'/);
    const module = await t.http('/assets/fleet-volumes.js');
    assert.equal(module.status, 200);
    assert.match(module.headers.get('content-type'), /javascript/);

    // Volumes are the owner's: another account sees none of it.
    const other = await t.user('walt');
    assert.deepEqual((await (await t.http('/api/fleet', { cookie: other })).json()).machines, []);
  } finally {
    await t.close();
  }
});

test('the page describes a volume: mount, size, free, and a mark on large ones', () => {
  assert.equal(bytes(3700 * GIB), '3.6 TB');
  assert.equal(bytes(100 * GIB), '100 GB');
  assert.equal(bytes(1536), '1.5 KB');
  assert.equal(bytes(0), '0 B');
  assert.equal(bytes(2 * 1024 ** 5), '2.0 PB');
  assert.equal(bytes(NaN), '?');
  assert.equal(bytes(-1), '?');

  const [scratch, vdb] = volumeRows({
    volumes: [
      { ...VDB, large: true },
      { ...SCRATCH, large: false },
    ],
  });
  assert.deepEqual(vdb, {
    mount: '/mnt/vdb',
    device: '/dev/vdb',
    fs: 'ext4',
    total: 3700 * GIB,
    available: 3100 * GIB,
    used_pct: 16,
    large: true,
    size: '3.6 TB',
    free: '3.0 TB',
    detail: '3.0 TB free of 3.6 TB · ext4',
    title: '/mnt/vdb · /dev/vdb · ext4 · large volume (100 GB or more)',
  });
  assert.equal(scratch.large, false);
  assert.equal(scratch.detail, '49 GB free of 50 GB · xfs');
  assert.equal(scratch.title, '/mnt/scratch · /dev/vdc1 · xfs');

  // Exactly 100 GiB is large; one byte less is not. `large` is worked out from the size,
  // not taken from the report.
  const edge = volumeRows({
    volumes: [
      { mount: '/a', total: 100 * GIB, available: 0, large: false },
      { mount: '/b', total: 100 * GIB - 1, available: 0, large: true },
    ],
  });
  assert.deepEqual(
    edge.map((r) => [r.mount, r.large, r.used_pct]),
    [
      ['/a', true, 100],
      ['/b', false, 100],
    ],
  );
  assert.equal(edge[0].detail, '0 B free of 100 GB');

  // No volumes, an agent or server from before them, and junk: nothing extra to show.
  for (const machine of [
    null,
    {},
    { volumes: [] },
    { info: {} },
    { volumes: 'x' },
    {
      volumes: [
        null,
        {},
        { mount: '/x' },
        { mount: '/x', total: 0, available: 0 },
        { mount: 5, total: 1, available: 1 },
      ],
    },
  ])
    assert.deepEqual(volumeRows(machine), []);
  // A server from before `volumes` was listed still has what the agent sent.
  assert.deepEqual(
    volumeRows({ info: { volumes: [VDB] } }).map((r) => r.mount),
    ['/mnt/vdb'],
  );
  // More free than total cannot be shown as a negative bar.
  assert.equal(volumeRows({ volumes: [{ mount: '/m', total: 10, available: 99 }] })[0].used_pct, 0);
});

test('a clean says what it freed on each filesystem, with free space before and after', () => {
  assert.deepEqual(cleanVolumeRows(null), []);
  assert.deepEqual(cleanVolumeRows({ freedBytes: 5 }), [], 'an older diskpush: the total only');
  const rows = cleanVolumeRows({
    freedBytes: 8 * GIB,
    volumes: [
      { mount: '/', attached: false, freedBytes: 2 * GIB, beforeAvailBytes: 10 * GIB, afterAvailBytes: 12 * GIB, items: 3 },
      { mount: '/home', attached: false, freedBytes: 0, beforeAvailBytes: GIB, afterAvailBytes: GIB, items: 0 },
      { mount: '/mnt/vdb', attached: true, freedBytes: 6 * GIB, beforeAvailBytes: 40 * GIB, afterAvailBytes: 46 * GIB, items: 1 },
      { mount: '/mnt/idle', attached: true, freedBytes: 0, beforeAvailBytes: null, afterAvailBytes: null, items: 0 },
      { mount: '<b>x</b>', attached: true, freedBytes: 1 },
      null,
      'x',
    ],
  });
  assert.deepEqual(
    rows.map((r) => r.text),
    [
      '/: freed 2.0 GB in 3 items; free space 10 GB → 12 GB',
      '/mnt/vdb (attached volume): freed 6.0 GB in 1 item; free space 40 GB → 46 GB',
      '/mnt/idle (attached volume): freed 0 B in 0 items; free space ? → ?',
    ],
  );
  assert.deepEqual(
    rows.map((r) => [r.mount, r.attached, r.freed]),
    [
      ['/', false, 2 * GIB],
      ['/mnt/vdb', true, 6 * GIB],
      ['/mnt/idle', true, 0],
    ],
  );
});

test('a report item says which attached volume it is on', () => {
  const report = {
    attachedVolumes: [
      {
        mount: '/mnt/vdb',
        sizeBytes: 3600 * GIB,
        availBytes: 40 * GIB,
        kept: [
          { path: '/mnt/vdb/c0mpute', reason: 'c0mpute data' },
          { path: '/mnt/vdb/docker', reason: 'a Docker or containerd data root' },
        ],
      },
    ],
  };
  assert.equal(itemVolume(report, { volume: '/mnt/vdb' }), '/mnt/vdb');
  assert.equal(itemVolume(report, { volume: '/' }), null, 'the root filesystem is not a volume');
  assert.equal(itemVolume(report, {}), null);
  assert.equal(itemVolume({}, { volume: '/mnt/vdb' }), null, 'an older report lists no volumes');
  assert.deepEqual(reportVolumeLines(report), [
    'Attached volume /mnt/vdb: 40 GB free of 3.5 TB, cleaned too. Never touched there: c0mpute, docker.',
  ]);
  assert.deepEqual(reportVolumeLines({}), []);
});
