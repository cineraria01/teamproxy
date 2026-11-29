// "Wait up to N seconds from now" is measured on the monotonic clock (src/platform.js monotonicDeadline / waitFor),
// never as a Date.now() difference: the wall clock steps (chw-wsl, WSL: +2.7 s every ~35 s), and every such step used
// to spend that much of a wait at once (2026-11-29, tp-monotonic-waits). "When that time comes" (a quota reset, a token
// expiry, rateLimitedUntil, a continuity deadline) stays on the wall clock; so, by decision, does the config lock's
// 120 s wait. The helper is tested once; each waiting site gets a thin check: Date frozen (test/helpers/clock.js) and
// stepped +3 s at the moment the wait looks at it, the result must not change.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import http from 'node:http';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { monotonicDeadline, waitFor } from '../src/platform.js';
import { quiesce } from '../src/update.js';
import { taskLifecycle } from '../src/win32.js';
import { createLoopStallMeter } from '../src/worker-health.js';
import { freezeDate } from './helpers/clock.js';

const STEP_MS = 3000;

test('monotonicDeadline: a wall-clock step changes nothing; real time ends it', async t => {
  const clock = freezeDate(t);
  const deadline = monotonicDeadline(200);
  clock.tick(STEP_MS);
  assert.equal(deadline.expired(), false, 'a +3 s wall-clock step does not spend a 200 ms wait');
  assert.ok(deadline.remainingMs() > 100, `remaining ${deadline.remainingMs()} ms`);
  await delay(250);
  assert.equal(deadline.expired(), true);
  assert.equal(deadline.remainingMs(), 0);
  assert.equal(monotonicDeadline(-5).expired(), true, 'a negative wait is already over');
});

test('waitFor: keeps asking through wall-clock steps until the check passes; gives up after real time', async t => {
  const clock = freezeDate(t);
  let calls = 0;
  assert.equal(await waitFor(() => { clock.tick(STEP_MS); return ++calls === 3; }, 1000, 5), true);
  assert.equal(calls, 3);
  const started = performance.now();
  assert.equal(await waitFor(() => false, 60, 5), false);
  assert.ok(performance.now() - started >= 55, 'the wait lasted its real length');
});

test('quiesce (src/update.js): a wall-clock step while the pool goes idle still ends idle and fenced', async t => {
  const clock = freezeDate(t);
  const seen = [];
  const server = http.createServer((req, res) => {
    seen.push(`${req.method} ${req.url}`);
    res.setHeader('content-type', 'application/json');
    if (req.url === '/teamclaude/status') {
      clock.tick(STEP_MS); // the step lands between two polls
      res.setHeader('x-teamcodex-active-requests', '0');
      return res.end('{"accounts":[]}');
    }
    res.end(JSON.stringify({ draining: req.method === 'POST', activeRequests: 0 }));
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    const pool = { config: { proxy: { apiKey: 'k' } }, port: server.address().port, lifecycleId: 'life' };
    const quiet = await quiesce([pool], 2000, 10);
    assert.equal(quiet.ok, true, JSON.stringify(quiet));
    assert.deepEqual(seen.filter(l => l.includes('drain')), ['POST /teamclaude/deployment/drain']);
    await quiet.release();
  } finally {
    server.close();
  }
});

test('taskLifecycle (src/win32.js): a wall-clock step while the old server stops is not "still answers"', async t => {
  const clock = freezeDate(t);
  const calls = [];
  const run = (cmd, args) => { calls.push(args[0]); return { status: 0, stdout: '', stderr: '' }; };
  let answers = 3; // up for the first check and two more polls after /End
  const isUp = async () => { clock.tick(STEP_MS); return answers-- > 0; };
  const said = [];
  const failure = await taskLifecycle('stop', { cli: 'teamcodex', isUp, run, say: line => said.push(line), stopMs: 2000 });
  assert.equal(failure, '', failure);
  assert.deepEqual(calls, ['/Query', '/End']);
  assert.match(said.join('\n'), /서버를 껐습니다/);
});

test('createLoopStallMeter: a wall-clock step is not read as an event-loop stall', t => {
  const clock = freezeDate(t);
  let tick;
  const meter = createLoopStallMeter({ tickMs: 100, schedule: fn => { tick = fn; return null; }, cancel: () => {} });
  clock.tick(STEP_MS);
  assert.ok(meter.read() < 1000, `read ${meter.read()} ms`);
  tick();
  assert.ok(meter.read() < 1000, `read ${meter.read()} ms after a tick`);
});

// The waits inside index.js / update.js / win32-update.js run in child processes or behind real supervisors; their
// thin check is that each one takes its time from the helper, not from a Date.now() difference.
const source = file => readFileSync(fileURLToPath(new URL(`../src/${file}`, import.meta.url)), 'utf8');
function body(file, name) {
  const text = source(file);
  const start = text.search(new RegExp(`\\n(?:export )?(?:async )?function ${name}\\(`));
  assert.ok(start >= 0, `${file}: function ${name} not found`);
  return text.slice(start, text.indexOf('\n}\n', start));
}

test('every "wait up to N from now" site takes its time from monotonicDeadline / waitFor, not Date.now()', () => {
  const sites = {
    'index.js': ['waitForExit', 'findRunningServer', 'ensureProxyRunning', 'waitForClaudeProxyRecovery',
      'quiesceRunningServer', 'consumeCodexRecoveryReceipt', 'runCommand'],
    'update.js': ['updateInstall', 'restartAndVerify', 'waitIdle', 'quiesce'],
    'platform.js': ['waitFor', 'unixLifecycle'],
    'win32.js': ['taskLifecycle'],
    'win32-update.js': ['updateClone'],
  };
  for (const [file, names] of Object.entries(sites)) {
    for (const name of names) {
      assert.doesNotMatch(body(file, name), /Date\.now\(\)/, `${file} ${name} measures a wait on the wall clock`);
    }
  }
});
