// Live output for Fleet runs (Run commands and the disk cleaner). While a command runs, the
// machine's agent (w3bs 0.1.26+) posts its stdout and stderr in small batches to
// /api/fleet/actions/<id>/output; this hub keeps the newest FLEET_LIMITS.streamKB per machine
// in memory and fans every chunk out to Server-Sent Events subscribers of
// /api/fleet/runs/<id>/stream. The stored audit record (src/fleet.mjs) is unchanged: it keeps
// the final tails, who ran what, where and how it ended. Live chunks are never written to disk.
//
// SSE events: `run` (the run as stored, once), `output` {machine_id, machine, stream, data,
// seq}, `exit` {machine_id, machine, status, exit_code, reason, duration_ms}, `done` {} when
// every machine has finished (the stream then closes), and `: ping` comments every 15 s.
import { FLEET_LIMITS } from './fleet.mjs';

const KEEP = FLEET_LIMITS.streamKB * 1024;
const PING_EVERY = 15_000;
const FORGET_AFTER = 10 * 60_000; // a finished run's buffer stays for late viewers this long
const FINAL = ['done', 'failed', 'skipped'];

export function createRunStream(fleet) {
  const runs = new Map(); // run id -> { machines: Map(machine id -> {chunks, size, seq}), subs: Set }
  const waiters = new Map(); // machine id -> Set(resolve): agents long-polling for work

  const entry = (runId) => {
    let r = runs.get(runId);
    if (!r) {
      r = { machines: new Map(), subs: new Set(), timer: null };
      runs.set(runId, r);
    }
    return r;
  };
  const send = (res, event, data) =>
    res.write(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
  const broadcast = (r, event, data) => {
    for (const res of r.subs) send(res, event, data);
  };

  fleet.on((event) => {
    if (event.type === 'queued') {
      for (const resolve of waiters.get(event.machine_id) ?? []) resolve(true);
      waiters.delete(event.machine_id);
    }
    if (event.type === 'result' && event.run_id) {
      const r = entry(event.run_id);
      const m = r.machines.get(event.machine_id);
      const exit = {
        machine_id: event.machine_id,
        machine: event.machine_name ?? m?.name ?? '',
        status: event.status,
        exit_code: event.exit_code,
        reason: event.reason ?? '',
        duration_ms: event.duration_ms,
      };
      if (m) m.exit = exit;
      else
        r.machines.set(event.machine_id, { chunks: [], size: 0, seq: 0, name: exit.machine, exit });
      broadcast(r, 'exit', exit);
      finishIfDone(event.run_id);
    }
  });

  async function finishIfDone(runId) {
    const r = runs.get(runId);
    if (!r || !r.subs.size) return schedule(runId);
    const any = [...r.subs][0];
    const stored = await fleet.run(any.userId, runId).catch(() => null);
    if (stored?.finished) {
      broadcast(r, 'done', { id: runId, counts: stored.counts });
      for (const res of r.subs) res.end();
      r.subs.clear();
    }
    schedule(runId);
  }
  function schedule(runId) {
    const r = runs.get(runId);
    if (!r) return;
    clearTimeout(r.timer);
    r.timer = setTimeout(() => {
      if (!r.subs.size) runs.delete(runId);
    }, FORGET_AFTER);
    r.timer.unref?.();
  }

  return {
    // From the agent: chunks [{stream: 'stdout'|'stderr', data}] for its running action.
    push(target, chunks) {
      const r = entry(target.run_id);
      let m = r.machines.get(target.machine_id);
      if (!m) {
        m = { chunks: [], size: 0, seq: 0, name: target.machine_name };
        r.machines.set(target.machine_id, m);
      }
      for (const c of Array.isArray(chunks) ? chunks.slice(0, 200) : []) {
        const stream = c?.stream === 'stderr' ? 'stderr' : 'stdout';
        const data = typeof c?.data === 'string' ? c.data.slice(0, 256 * 1024) : '';
        if (!data) continue;
        const chunk = {
          machine_id: target.machine_id,
          machine: m.name,
          stream,
          data,
          seq: ++m.seq,
        };
        m.chunks.push(chunk);
        m.size += data.length;
        while (m.size > KEEP && m.chunks.length > 1) m.size -= m.chunks.shift().data.length;
        broadcast(r, 'output', chunk);
      }
      schedule(target.run_id);
    },
    // An agent asking whether work is waiting; resolves early when some is queued.
    async wait(machineId, ms) {
      if (await fleet.hasQueued(machineId)) return true;
      return new Promise((resolve) => {
        const set = waiters.get(machineId) ?? new Set();
        const done = (value) => {
          clearTimeout(timer);
          set.delete(done);
          resolve(value);
        };
        const timer = setTimeout(() => done(false), ms);
        set.add(done);
        waiters.set(machineId, set);
      });
    },
    // A viewer: replay what is buffered, then follow until every machine has finished.
    async subscribe(req, res, userId, runId) {
      const stored = await fleet.run(userId, runId); // 404s for someone else's run
      res.status(200).set({
        'Content-Type': 'text/event-stream; charset=utf-8',
        'Cache-Control': 'no-store',
        Connection: 'keep-alive',
        'X-Accel-Buffering': 'no',
      });
      res.flushHeaders?.();
      res.userId = userId;
      send(res, 'run', stored);
      const r = entry(runId);
      for (const m of r.machines.values()) for (const chunk of m.chunks) send(res, 'output', chunk);
      for (const result of stored.results)
        if (FINAL.includes(result.status) && result.status !== 'skipped')
          send(res, 'exit', {
            machine_id: result.machine_id,
            machine: result.machine_name,
            status: result.status,
            exit_code: result.exit_code,
            reason: result.reason,
            duration_ms:
              result.started_at && result.finished_at
                ? Date.parse(result.finished_at) - Date.parse(result.started_at)
                : null,
          });
      if (stored.finished) {
        send(res, 'done', { id: runId, counts: stored.counts });
        return res.end();
      }
      r.subs.add(res);
      const ping = setInterval(() => res.write(': ping\n\n'), PING_EVERY);
      req.on('close', () => {
        clearInterval(ping);
        r.subs.delete(res);
        schedule(runId);
      });
    },
    close() {
      for (const r of runs.values()) {
        clearTimeout(r.timer);
        for (const res of r.subs) res.end();
      }
      runs.clear();
      for (const set of waiters.values()) for (const resolve of set) resolve(false);
      waiters.clear();
    },
  };
}
