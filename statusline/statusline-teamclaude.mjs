#!/usr/bin/env node
// Claude Code status line for the TeamClaude multi-account proxy.
//
// Reads the Claude Code session JSON on stdin, reads the status of the pool Claude Code sends to (cached briefly: a
// remote pool's /teamproxy/status when ANTHROPIC_BASE_URL is another machine's, else the running proxy's
// /teamclaude/status, else `teamclaude status --json`; render.js loadClaudeStatus) and prints the model line
// plus the account table the account footer shows: a pooled FLEET row, then one row per account in the proxy's
// selection order with plan and status columns, 5h / 7d / 7d-model (Fable) gauges and the subscription end.
// The table itself is drawn by teamclaude-render.mjs (src/hud/render.js in the repository), the one copy the
// footer uses too. Settings: TC_SL_* variables and NO_COLOR (statusline/README.md).

import { existsSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
// Installed: the copy next to this file; in the repository: the source.
export const render = await import(existsSync(join(here, 'teamclaude-render.mjs')) ? './teamclaude-render.mjs' : '../src/hud/render.js');

/** The text the status line prints for `payload` (the session JSON Claude Code sends), without the final newline. */
export async function statusLine(payload, env = process.env) {
  let session = {};
  try {
    const parsed = JSON.parse(payload.toString() || '{}');
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) session = parsed;
  } catch { /* no session JSON */ }
  // Under the account footer (or embedded Herdr Desktop HUD mod) the footer already shows the table: no status read.
  const hideTable = Boolean(env.TEAMCLAUDE_HUD) || Boolean(render.herdrEmbeddedHudActive?.(env));
  const data = hideTable ? null : await render.loadClaudeStatus({ env });
  return render.claudeStatusText(session, data, { env });
}

export async function readStdin() {
  const chunks = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  return Buffer.concat(chunks);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.stdout.write(`${await statusLine(await readStdin())}\n`);
}
