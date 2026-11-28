// The supervisor's kill/keep decisions (src/worker-health.js). The 'inconclusive' and 'keep' branches are what stopped
// a frozen supervisor from killing a healthy worker (2026-08-07: 198 consecutive worker deaths); no integration test
// reaches them, since those only stop the worker, never the supervisor.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  DEFAULT_STALL_TICK_MS, PROBE_BROKEN, createLoopStallMeter, healthProbeVerdict, unhealthyWorkerAction,
} from '../src/worker-health.js';

test('healthProbeVerdict: healthy, broken, our own freeze, strike', () => {
  const cases = [
    [{ ok: true, selfStallMs: 10_000, timeoutMs: 1000 }, 'healthy'],
    // The listener answered (refused/reset/non-200): a frozen judge cannot fabricate that.
    [{ ok: false, failure: PROBE_BROKEN, selfStallMs: 10_000, timeoutMs: 1000 }, 'broken'],
    // Our loop stalled for half the budget or more: the timeout says nothing about the worker.
    [{ ok: false, selfStallMs: 500, timeoutMs: 1000 }, 'inconclusive'],
    [{ ok: false, selfStallMs: 499, timeoutMs: 1000 }, 'strike'],
    [{ ok: false, timeoutMs: 1000 }, 'strike'],
    // A tiny budget is floored at the meter's tick, so scheduling jitter cannot discount every probe.
    [{ ok: false, selfStallMs: 100, timeoutMs: 10 }, 'strike'],
    [{ ok: false, selfStallMs: DEFAULT_STALL_TICK_MS, timeoutMs: 10 }, 'inconclusive'],
    [{ ok: false, selfStallMs: 40, timeoutMs: 10, tickMs: 20 }, 'inconclusive'],
  ];
  for (const [probe, verdict] of cases) assert.equal(healthProbeVerdict(probe), verdict, JSON.stringify(probe));
});

test('unhealthyWorkerAction: kill only a silent worker whose silence our own freeze does not explain', () => {
  const cases = [
    [{ broken: false, ipcAlive: true }, 'keep'], // loop running, host starved: replacing it fixes nothing
    [{ broken: true, ipcAlive: true }, 'drain'],
    [{ broken: false, ipcAlive: false }, 'kill'],
    [{ broken: true, ipcAlive: false }, 'kill'],
    [{ broken: false, ipcAlive: false, selfStallMs: 100, timeoutMs: 1000 }, 'kill'],
    // No IPC pong, but we were frozen through the IPC wait: the silence is ours.
    [{ broken: false, ipcAlive: false, selfStallMs: 500, timeoutMs: 1000 }, 'keep'],
    [{ broken: true, ipcAlive: false, selfStallMs: 500, timeoutMs: 1000 }, 'keep'],
    // Without a budget the stall cannot be judged: kill as before.
    [{ broken: false, ipcAlive: false, selfStallMs: 10_000 }, 'kill'],
  ];
  for (const [state, action] of cases) assert.equal(unhealthyWorkerAction(state), action, JSON.stringify(state));
});

test('createLoopStallMeter: counts late ticks and a stall still in progress', () => {
  let now = 0;
  let tick;
  let cancelled = null;
  const meter = createLoopStallMeter({
    tickMs: 100,
    now: () => now,
    schedule: (fn, ms) => { tick = fn; assert.equal(ms, 100); return { id: 1 }; },
    cancel: timer => { cancelled = timer; },
  });
  now = 100; tick();
  assert.equal(meter.read(), 0);
  now = 450; tick(); // 250 ms late
  assert.equal(meter.read(), 250);
  now = 850; // no tick yet: 300 ms of a stall still in progress
  assert.equal(meter.read(), 550);
  meter.stop();
  assert.deepEqual(cancelled, { id: 1 });
});
