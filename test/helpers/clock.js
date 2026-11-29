// Deadline time for tests. The proxy's continuity deadline is wall-clock arithmetic (Date.now()), while its waits
// and per-attempt timeouts are real timers armed with "what is left of the deadline". A test that lets the wall
// clock run asks whether N localhost round trips fit into 70 ms: false under load (several `npm test` runs on one
// machine), and on a host whose clock steps (WSL moved +2.7 s every ~35 s). freezeDate keeps every timer real and
// stops Date, so deadline time passes only where the test says so — tick(ms) at the event the test is about (an
// upstream hit, a slow token check). With Date frozen a deadline that the test never ticks past never expires,
// which is how a test says "within the deadline" without racing it.
//
//   const clock = freezeDate(t);   // t = the node:test context; undone when the test ends
//   ... upstream handler: clock.tick(25_000) ...
export function freezeDate(t) {
  t.mock.timers.enable({ apis: ['Date'], now: Date.now() });
  return { tick: ms => t.mock.timers.tick(ms) };
}
