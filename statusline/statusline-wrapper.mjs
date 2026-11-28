#!/usr/bin/env node
// The command install.sh registers as Claude Code's statusLine: runs the status line that was there before (saved
// in teamclaude-statusline-config.json), then the TeamClaude status line in this process, then (opt-in) the daily
// self-update check.

import { spawn, spawnSync } from 'node:child_process';
import { readFileSync, realpathSync, statSync, utimesSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { readStdin, render, statusLine } from './statusline-teamclaude.mjs';

// Set for the preserved command: if it reaches this wrapper again (under any spelling), the nested copy prints
// nothing, so the chain never grows (the outer copy prints the TeamClaude rows). The Python wrapper (until
// 2026-11-29) honours the same variable.
const WRAPPED = 'TEAMCLAUDE_STATUSLINE_WRAPPED';
const UPDATE_INTERVAL_MS = 86_400_000;

const self = realpathSync(fileURLToPath(import.meta.url));
const base = dirname(self);

function readConfig() {
  try {
    const config = JSON.parse(readFileSync(join(base, 'teamclaude-statusline-config.json'), 'utf8'));
    return config && typeof config === 'object' && !Array.isArray(config) ? config : {};
  } catch {
    return {};
  }
}

async function main() {
  if (process.env[WRAPPED]) return;
  const payload = await readStdin();
  const config = readConfig();
  const outputs = [];
  const previous = config.previousStatusLine;
  const command = previous && typeof previous === 'object' ? previous.command : null;
  if (typeof command === 'string' && command.trim() && !render.isOurStatusLine(command, base)) {
    const result = spawnSync('/bin/sh', ['-c', command], {
      input: payload, env: { ...process.env, [WRAPPED]: '1' }, stdio: ['pipe', 'pipe', 'ignore'], maxBuffer: 16 * 1024 * 1024,
    });
    const out = result.stdout?.toString() ?? '';
    if (out.trim()) outputs.push(out.replace(/[\r\n]+$/, ''));
  }
  const ours = await statusLine(payload);
  if (ours.trim()) outputs.push(ours.replace(/[\r\n]+$/, ''));
  if (outputs.length) process.stdout.write(`${outputs.join('\n')}\n`);

  // Self-update check: at most once a day, fully detached AFTER the status line is printed. The stamp is touched
  // before spawning so a failed run still waits a day before retrying.
  const script = join(base, 'statusline-autoupdate.sh');
  const stamp = join(base, 'teamclaude-statusline-update-stamp');
  if (!config.autoUpdate) return;
  try { statSync(script); } catch { return; }
  let due = true;
  try { due = Date.now() - statSync(stamp).mtimeMs >= UPDATE_INTERVAL_MS; } catch { /* never ran */ }
  if (!due) return;
  try {
    try { utimesSync(stamp, new Date(), new Date()); } catch { writeFileSync(stamp, ''); }
    spawn('/bin/bash', [script, base], { stdio: 'ignore', detached: true }).unref();
  } catch { /* no bash */ }
}

if (process.argv[1] && realpathSync(process.argv[1]) === self) await main();
