// Stop a spawned server: SIGTERM, then SIGKILL when it is still alive after 6.5 s (past the server's shutdown grace).
import { once } from 'node:events';
import { setTimeout as delay } from 'node:timers/promises';

export async function stopChild(child) {
  if (child.exitCode != null || child.signalCode != null) return;
  const exited = once(child, 'exit');
  child.kill('SIGTERM');
  // Unref'd: the losing timer must not keep the test process alive 6.5 s after the child already exited.
  await Promise.race([exited, delay(6500, undefined, { ref: false })]);
  if (child.exitCode == null && child.signalCode == null) {
    child.kill('SIGKILL');
    await exited;
  }
}
