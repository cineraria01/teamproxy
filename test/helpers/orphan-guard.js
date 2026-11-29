// Every node process a test starts ends when the test run that started it is gone (2026-11-30: a cancelled merger
// spec verify left 19–20 test servers on mini-m6-3 and mini-m6-4 for 15 hours). A server outlived its run two ways:
// spawned `detached` (`run`'s auto-start, update.test.js's fake installs) it sits in its own session, out of reach of
// a hang-up or kill of the run's process group; and a plain child of a test file process killed by its pid alone
// (how the runner ends a test file) is reparented to 1 — nothing in a server stops it when its parent goes away.
//
// `npm test` loads this with `--import` (package.json), which the runner hands to each test file process. There it
// records the owners — the runner and the test file — in TEAMPROXY_TEST_OWNERS and adds itself to NODE_OPTIONS, so
// every node process started below (servers and their workers, fake CLIs, detached or not) loads it too and, once
// an owner is gone, sends itself SIGTERM (a server drains and stops its worker), then SIGKILL 10 s later.
// Test-side only: no product code reads either variable. A test that sets NODE_OPTIONS for a child keeps this in
// by appending (`${process.env.NODE_OPTIONS || ''} --import=…`).
const OWNERS = 'TEAMPROXY_TEST_OWNERS';
const CHECK_MS = 1000;
const KILL_AFTER_MS = 10_000;

const alive = pid => {
  try { process.kill(pid, 0); return true; } catch (err) { return err.code === 'EPERM'; }
};

if (process.env[OWNERS]) {
  const owners = process.env[OWNERS].split(',').map(Number).filter(pid => Number.isInteger(pid) && pid > 1);
  const timer = setInterval(() => {
    if (owners.every(alive)) return;
    clearInterval(timer);
    setTimeout(() => process.kill(process.pid, 'SIGKILL'), KILL_AFTER_MS).unref();
    process.kill(process.pid, 'SIGTERM');
  }, CHECK_MS);
  timer.unref();
} else if (process.env.NODE_TEST_CONTEXT) {
  // A test file process under the runner (the runner itself never sets NODE_TEST_CONTEXT for itself).
  process.env[OWNERS] = `${process.ppid},${process.pid}`;
  process.env.NODE_OPTIONS = `${process.env.NODE_OPTIONS ?? ''} --import=${import.meta.url}`.trim();
}
