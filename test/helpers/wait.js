// Waiting for a state change (an account measured, a server answering, a file written). Twenty test files each had
// their own copy, every one with a Date.now() budget of 0.5–8 s. Those budgets were not what the tests check — no
// test asks how fast — yet they failed tests two ways: under load (several `npm test` runs on one machine) the change
// came later than the budget, and on a host whose wall clock steps (WSL moved +2.7 s every ~35 s) one step ate a 2 s
// budget at once. So one rule here: poll until the check holds. The only bound turns a change that never comes into
// a failure instead of a hang; it is counted on the monotonic clock and is the same generous WAIT_LIMIT_MS for all.
import { performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';

export const WAIT_LIMIT_MS = 30_000;

async function poll(check, intervalMs) {
  const end = performance.now() + WAIT_LIMIT_MS;
  for (;;) {
    const value = await check();
    if (value || performance.now() >= end) return value;
    await delay(intervalMs);
  }
}

/** Resolve with the first truthy value of `check` (sync or async); throw `timed out waiting: <what>` at the limit. */
export async function waitUntil(check, what = 'condition', { intervalMs = 10 } = {}) {
  const value = await poll(check, intervalMs);
  if (!value) throw new Error(`timed out waiting: ${what}`);
  return value;
}

/** Like waitUntil, but resolve with the last (falsy) value at the limit, for `assert.ok(await eventually(...), msg)`. */
export function eventually(check, { intervalMs = 10 } = {}) {
  return poll(check, intervalMs);
}
