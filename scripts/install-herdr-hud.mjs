#!/usr/bin/env node
// Install or update the native TypeScript Herdr Desktop mods (`teamproxy-hud` + `teamproxy-workers`)
// and the `teamproxy` personal layout into `~/.config/herdr-app` (or `$HERDR_APP_HOME`).
// Zero runtime dependencies — uses Node built-in modules only.

import { execFileSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const MODS_SRC = join(REPO_ROOT, 'src', 'hud', 'herdr-mods');
const DIST_DIR = join(MODS_SRC, 'dist');

function embedIntoSheet(node) {
  if (!node || typeof node !== 'object') return false;
  if (node.id === 'sheet' && Array.isArray(node.children)) {
    const hasHud = JSON.stringify(node).includes('"teamproxy-hud"');
    if (hasHud) return true;
    const next = [];
    for (const child of node.children) {
      if (child && typeof child === 'object' && child.id === 'main') {
        next.push({
          id: 'work-main',
          type: 'column',
          divider: { width: 1, color: 'border' },
          children: [
            child,
            {
              id: 'teamproxy-hud',
              type: 'block',
              size: { px: 163 },
              min: 92,
              max: 260,
              content: { mod: 'teamproxy-hud' },
            },
          ],
        });
        next.push({
          id: 'workers-panel',
          type: 'column',
          hidden: true,
          size: { px: 320 },
          min: 240,
          max: 560,
          children: [
            {
              id: 'workers',
              type: 'block',
              content: { mod: 'teamproxy-workers' },
            },
          ],
        });
      } else {
        next.push(child);
      }
    }
    node.children = next;
    return true;
  }
  if (Array.isArray(node.children)) {
    for (const child of node.children) {
      if (embedIntoSheet(child)) return true;
    }
  }
  return false;
}

export function installHerdrHud({ appHome, activate = false, check = false, layoutName = 'teamproxy' } = {}) {
  const targetHome = appHome || process.env.HERDR_APP_HOME || join(homedir(), '.config', 'herdr-app');
  if (!existsSync(targetHome)) {
    return { installed: false, reason: 'herdr-app not present', appHome: targetHome };
  }
  const modsDir = join(targetHome, 'mods');
  const layoutsDir = join(targetHome, 'layouts');
  mkdirSync(modsDir, { recursive: true });
  mkdirSync(layoutsDir, { recursive: true });

  for (const name of ['teamproxy-hud', 'teamproxy-workers']) {
    const src = join(DIST_DIR, name);
    const dst = join(modsDir, name);
    mkdirSync(dst, { recursive: true });
    cpSync(src, dst, { recursive: true, force: true });
  }

  // Keep the TypeScript sources alongside ~/.config/herdr-app/teamproxy-mods for easy local rebuilds.
  const tsDst = join(targetHome, 'teamproxy-mods');
  mkdirSync(join(tsDst, 'src'), { recursive: true });
  mkdirSync(join(tsDst, 'scripts'), { recursive: true });
  for (const f of ['package.json', 'tsconfig.json']) {
    cpSync(join(MODS_SRC, f), join(tsDst, f), { force: true });
  }
  cpSync(join(MODS_SRC, 'src'), join(tsDst, 'src'), { recursive: true, force: true });
  cpSync(join(MODS_SRC, 'scripts'), join(tsDst, 'scripts'), { recursive: true, force: true });

  const layoutPath = join(layoutsDir, `${layoutName}.json`);
  const basePath = existsSync(layoutPath) ? layoutPath : join(layoutsDir, 'main.json');
  let layoutWritten = false;
  if (existsSync(basePath)) {
    const doc = JSON.parse(readFileSync(basePath, 'utf8'));
    if (embedIntoSheet(doc)) {
      writeFileSync(layoutPath, `${JSON.stringify(doc, null, 2)}\n`);
      layoutWritten = true;
    }
  }

  if (check) {
    for (const name of ['teamproxy-hud', 'teamproxy-workers']) {
      execFileSync('herdr-app', ['check', join(modsDir, name)], { stdio: 'inherit' });
    }
  }

  let activated = false;
  if (activate && layoutWritten) {
    try {
      execFileSync('herdr-app', ['do', 'layout.switch', JSON.stringify({ name: layoutName })], {
        stdio: 'ignore', timeout: 5000,
      });
      activated = true;
    } catch {
      // No running window: persist in shared.json so the next Herdr Desktop start uses it.
      const sharedPath = join(targetHome, 'shared.json');
      let shared = {};
      try { shared = JSON.parse(readFileSync(sharedPath, 'utf8')); } catch { /* fresh */ }
      if (shared && typeof shared === 'object' && !Array.isArray(shared)) {
        shared.layout = layoutName;
        writeFileSync(sharedPath, `${JSON.stringify(shared, null, 2)}\n`);
        activated = true;
      }
    }
  }

  return { installed: true, appHome: targetHome, layoutPath: layoutWritten ? layoutPath : null, activated };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const args = process.argv.slice(2);
  const activate = args.includes('--activate');
  const check = args.includes('--check');
  const idx = args.indexOf('--app-home');
  const appHome = idx >= 0 ? args[idx + 1] : undefined;
  const result = installHerdrHud({ appHome, activate, check });
  console.log(JSON.stringify(result));
}
