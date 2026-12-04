// The one place the CLI picks macOS/Linux or Windows behavior. Windows-only code lives in src/win32.js and
// src/win32-update.js; common code asks this module instead of testing process.platform itself (2026-11-18 user:
// "맥이랑 윈도우 코드 섞이면 안된다"). Older platform checks elsewhere (config.js rename retry, codex.js binary
// lookup, …) predate it.
import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';
import { OLD_POOL_NAMES } from './config.js';
import { agySettingsArgs } from './hud/pool-statusline.js';
import * as win32 from './win32.js';
import { RESTART_TIMEOUT_MS, updateCommand as unixUpdateCommand } from './update.js';
import { updateCommand as win32UpdateCommand } from './win32-update.js';

// Tests only (node --test, like scripts/install-app.mjs): TEAMPROXY_APP_PLATFORM=win32 takes the Windows branch
// on any OS, and darwin/linux pick the launchd or systemd supervisor below. Ignored outside the test runner.
export const PLATFORM = (process.env.NODE_TEST_CONTEXT && process.env.TEAMPROXY_APP_PLATFORM) || process.platform;
const WIN32 = PLATFORM === 'win32';
const DARWIN = PLATFORM === 'darwin';

/** ps and lsof exist (macOS/Linux), so a process's identity can be verified before it is signalled. */
export const hasProcessTools = !WIN32;

/**
 * `<pool> run` puts the account table into the CLI's own status line (src/hud/pool-statusline.js) for codex, grok
 * and cursor-agent: POSIX shell quoting and process groups, measured on macOS/Linux only, so Windows launches get
 * none of those (agy has its own Windows builder in `agyStatusLine`).
 */
export const poolStatusLine = !WIN32;

/**
 * How `agy run` attaches the pool status line (`--settings` + child env overrides). Windows uses a quote-free
 * `cmd /c` command in `src/win32.js`; macOS/Linux use POSIX quoting (`agySettingsArgs`).
 */
export function agyStatusLine(opts, platform = PLATFORM) {
  return platform === 'win32'
    ? win32.agyStatusLine(opts)
    : { args: agySettingsArgs(opts), env: {} };
}

/**
 * How src/agy.js finds the agy binary on Windows (agy.exe, `\` paths, the official install folder — src/win32.js),
 * or null for its macOS/Linux lookup. `platform` lets tests take either branch on any machine.
 */
export function agyBinaryLookup(platform = PLATFORM) {
  return platform === 'win32' ? { resolve: win32.agyBin, locate: win32.locateWinBinary } : null;
}

/** Lines `stop`/`restart` print instead of signalling an unverifiable server, or null (macOS/Linux: always). */
export const unverifiedServerHint = WIN32 ? win32.unverifiedServerHint : () => null;

/**
 * A value fixed for the whole life of process `pid` and different for a later process reusing that pid, or null
 * (gone, unreadable, Windows) — the start half of a server's recorded identity. Linux: the kernel's start ticks
 * (`/proc/<pid>/stat` field 22) with the boot id, because `ps lstart` there is computed as "now − uptime + start
 * ticks" and moves for every live process whenever the wall clock steps (2026-11-29: chw-wsl stepped +2.7 s every
 * 35 s, so `stop` refused every server older than one step). macOS: `ps lstart`, the start time XNU recorded at
 * fork, in the C locale so the recorded value stays comparable. The branch follows the kernel actually read
 * (`process.platform`), not the TEAMPROXY_APP_PLATFORM supervisor override: a darwin-supervisor test on Linux still
 * reads Linux's moving lstart otherwise. `platform`/`procRoot` let tests take either branch on any machine.
 */
export function processStartToken(pid, { platform = process.platform, procRoot = '/proc' } = {}) {
  if (!Number.isInteger(pid) || pid <= 0 || platform === 'win32') return null;
  try {
    if (platform !== 'darwin') {
      const stat = readFileSync(join(procRoot, String(pid), 'stat'), 'utf8');
      const close = stat.lastIndexOf(')'); // the command name may hold spaces and parentheses
      const starttime = close > 0 ? stat.slice(close + 2).split(' ')[19] : null; // fields 3.. → field 22
      const boot = readFileSync(join(procRoot, 'sys', 'kernel', 'random', 'boot_id'), 'utf8').trim();
      return /^\d+$/.test(starttime ?? '') && boot ? `linux:${boot}:${starttime}` : null;
    }
    return psStartTime(pid);
  } catch {
    return null;
  }
}

/** `ps lstart` of `pid` in the C locale, or null: the macOS start token, and what servers before 2026-11-29 recorded. */
export function psStartTime(pid) {
  if (!Number.isInteger(pid) || pid <= 0 || WIN32) return null;
  const r = spawnSync('ps', ['-o', 'lstart=', '-p', String(pid)], {
    encoding: 'utf8',
    env: {
      ...process.env,
      LC_CTYPE: process.env.LC_ALL || process.env.LC_CTYPE || process.env.LANG || 'C',
      LC_ALL: '',
      LC_TIME: 'C',
    },
  });
  const lstart = r.status === 0 ? (r.stdout ?? '').trim() : '';
  return lstart || null;
}

function sh(cmd, args) {
  const r = spawnSync(cmd, args, { encoding: 'utf8', timeout: 30_000 });
  return { status: r.status, stdout: r.stdout ?? '' };
}

/** Is `pid` the process `root` or one of its descendants? (ps parent chain, a few hops.) */
function descendsFrom(pid, root) {
  for (let p = pid, hops = 0; Number.isInteger(p) && p > 1 && hops < 8; hops++) {
    if (p === root) return true;
    p = Number(sh('ps', ['-o', 'ppid=', '-p', String(p)]).stdout.trim());
  }
  return false;
}

/** The loaded launchd job for this pool (running or between runs): label `….<pool>`, or `teamproxy-hc-server <pool>`. */
function launchdLabel(pool) {
  const jobs = sh('launchctl', ['list']).stdout.split('\n').map(l => l.trim().split(/\s+/))
    .filter(([pid, , label]) => /^(\d+|-)$/.test(pid) && label?.includes(pool));
  const byLabel = jobs.find(([, , label]) => label.endsWith(`.${pool}`));
  if (byLabel) return byLabel[2];
  const runs = new RegExp(`teamproxy-hc-server ${pool}(\\s|$)`);
  // shortcut: a job between runs whose label does not end in .<pool> is not recognized (no process to read).
  return jobs.find(([pid]) => pid !== '-' && runs.test(sh('ps', ['-ww', '-o', 'command=', '-p', pid]).stdout))?.[2] ?? null;
}

/**
 * Who runs this pool's server on macOS/Linux, or null: a systemd user unit `<pool>` (Linux), or a launchd job
 * owning the Herdr core terminal `<pool>-proxy` (`teamproxy-hc-server`, macOS). Only for the pool's default config
 * (what the supervisor serves; a test or hand config elsewhere is never its). `running` = it runs a server now;
 * `restart`/`stop`/`start` = commands (null: none); `owns(pid)` = that server is the supervisor's (a server started
 * by hand while the hc terminal runs something else is not). The one place this is decided: `update`, `restart`,
 * `stop` and `run`'s auto-start all ask here (2026-11-28: it lived only in update.js, so one `teamclaude restart`
 * left a server outside launchd and launchd's restart spun 3,778 times).
 */
export function supervisorOf(pool, configPath) {
  if (WIN32) return null;
  if (configPath) {
    // The supervisor carries its config file's name: a pool's old name (OLD_POOL_NAMES) until the machine is moved.
    const dirs = [join(homedir(), '.config'), ...(process.env.XDG_CONFIG_HOME ? [process.env.XDG_CONFIG_HOME] : [])];
    const names = [pool, ...(Object.hasOwn(OLD_POOL_NAMES, pool) ? [OLD_POOL_NAMES[pool]] : [])];
    pool = names.find(name => dirs.some(dir => join(dir, `${name}.json`) === configPath));
    if (!pool) return null;
  }
  if (!DARWIN) {
    const running = sh('systemctl', ['--user', 'is-active', '--quiet', pool]).status === 0;
    if (!running && sh('systemctl', ['--user', 'is-enabled', '--quiet', pool]).status !== 0) return null;
    const unit = verb => ['systemctl', '--user', verb, pool];
    return {
      label: `systemd user unit ${pool}`, running, restart: unit('restart'), restartLabel: unit('restart').join(' '),
      stop: unit('stop'), start: unit('start'), off: `systemctl --user disable --now ${pool}`,
      // systemctl stop/restart reach only the unit's own processes, so a server started beside it is not its.
      owns: pid => {
        const main = Number(sh('systemctl', ['--user', 'show', '-p', 'MainPID', '--value', pool]).stdout.trim());
        return main > 1 && (pid === main || descendsFrom(pid, main));
      },
    };
  }
  const label = launchdLabel(pool);
  if (!label) return null;
  const name = `${pool}-proxy`;
  const terminal = () => {
    const r = sh('hc', ['get', name, '--json']);
    try {
      const t = r.status === 0 ? JSON.parse(r.stdout) : null;
      return t?.state === 'live' ? t : null;
    } catch { return null; } // not hc JSON
  };
  const running = Boolean(terminal());
  return {
    label: `launchd ${label}`,
    running,
    restart: running ? ['hc', 'kill', name] : null,
    restartLabel: `hc kill ${name} (launchd ${label})`,
    stop: null,
    start: null,
    off: `launchctl bootout gui/${process.getuid?.()}/${label}`,
    // bootout lasts until the next login (the plist loads again, RunAtLoad + KeepAlive); disable persists.
    offForGood: `launchctl bootout gui/${process.getuid?.()}/${label} && launchctl disable gui/${process.getuid?.()}/${label}`,
    owns: pid => {
      const t = terminal();
      const root = Number(t?.pid);
      return root > 1 && (pid === root || pid === t.foreground?.pid || descendsFrom(pid, root));
    },
  };
}

/**
 * A deadline counted on the monotonic clock, for every "wait up to `ms` from now" (stop/restart, update, run's
 * auto-start, the Windows task, the Codex recovery receipt). A Date.now() deadline moves with the wall clock: a step
 * (chw-wsl, WSL: +2.7 s every ~35 s) spent that much of the wait at once — a verifiable server refused, in-flight
 * requests cut, a good restart rolled back (2026-11-29). Whether performance.now() counts a sleeping laptop's time
 * is up to the OS and was not measured. "When that time comes" (a quota reset, a token expiry, `rateLimitedUntil`, a
 * continuity deadline) stays on the wall clock; so, by decision, does the config lock's 120 s wait (src/config.js).
 */
export function monotonicDeadline(ms) {
  const end = performance.now() + Math.max(0, ms);
  return { remainingMs: () => Math.max(0, end - performance.now()), expired: () => performance.now() >= end };
}

const pause = ms => new Promise(resolve => setTimeout(resolve, ms));

/** true once `check()` passes, asked every `step` ms; false when it still fails after `ms` (monotonic). */
export async function waitFor(check, ms, step) {
  const deadline = monotonicDeadline(ms);
  for (;;) {
    if (await check()) return true;
    if (deadline.expired()) return false;
    await pause(step);
  }
}

/**
 * macOS/Linux `stop`/`restart` of a supervised pool (the shape of win32.taskLifecycle). `livePid()` = the pid
 * owning the pool's port, or null. launchd's KeepAlive would start a stopped server again at once, so `stop`
 * there is refused with how to turn the job off. A server outside the supervisor holding the port (the 2026-11-28
 * state: the supervisor's own start keeps failing on it) is stopped through `stopOutside()` (the verified,
 * drained signal path; '' or the error line) and the supervisor is left to start its own — never one served here.
 */
async function unixLifecycle(verb, {
  cli, configPath, livePid, stopOutside, quiesce = async () => ({ ok: true }), say = console.log, stopMs = 15_000,
  startMs = RESTART_TIMEOUT_MS,
}) {
  const s = supervisorOf(cli, configPath);
  if (!s) return null;
  let oldPid = await livePid();
  if (oldPid && !s.owns(oldPid)) {
    const failure = await stopOutside();
    if (failure) return failure;
    say(`[${cli}] ${s.label} 밖에서 돌던 서버(pid ${oldPid})를 껐습니다.`);
    oldPid = null;
    if (verb === 'stop' && !s.stop) {
      say(`[${cli}] ${s.label}이(가) 곧 자기 서버를 띄웁니다. 끄려면: ${s.off}`);
      return '';
    }
  }
  if (verb === 'stop' && !s.stop) {
    return `${s.label}이(가) 이 풀을 감독합니다 — 멈춰도 곧 다시 띄웁니다. 끄려면: ${s.off}   (다시 띄우기만: ${cli} restart)`;
  }
  if (oldPid) {
    const quiet = await quiesce();
    if (!quiet.ok) say(`[${cli}] 진행 중 요청 ${quiet.active}개가 끊깁니다.`);
  }
  const cmd = verb === 'stop' ? s.stop : oldPid && s.restart ? s.restart : s.start;
  if (cmd) {
    const r = sh(cmd[0], cmd.slice(1));
    if (r.status !== 0) return `${cmd.join(' ')} 실패(종료 ${r.status})`;
  }
  if (verb === 'stop') {
    if (!await waitFor(async () => !await livePid(), stopMs, 250)) return `${cmd.join(' ')} 뒤에도 서버가 응답합니다`;
    say(`[${cli}] 서버를 껐습니다(${cmd.join(' ')}).`);
    return '';
  }
  let fresh = null;
  if (!await waitFor(async () => { fresh = await livePid(); return fresh && fresh !== oldPid; }, startMs, 500)) {
    return `${s.label}이(가) ${startMs / 1000}초 안에 새 서버를 띄우지 않았습니다 — ${cli} status로 보세요`;
  }
  say(`[${cli}] 서버를 다시 띄웠습니다(${cmd ? cmd.join(' ') : s.label}, pid ${fresh}).`);
  return '';
}

/**
 * `stop`/`restart` through the service or supervisor that runs the pool (Windows: the scheduled task the installer
 * made; macOS/Linux: supervisorOf). null = none here, take the usual path; '' = done; else the error line.
 */
export const serviceLifecycle = WIN32 ? win32.taskLifecycle : unixLifecycle;

/**
 * Start the pool's server through that service (true: it starts it, wait for it), or false: spawn it the usual
 * way. macOS: a loaded launchd job starts it by itself (between runs, after launchd's throttle) — never spawn a
 * second server beside it.
 */
export const serviceStart = WIN32 ? cli => win32.taskStart(cli) : (cli, configPath) => {
  const s = supervisorOf(cli, configPath);
  if (!s) return false;
  if (s.start && !s.running) sh(s.start[0], s.start.slice(1));
  return true;
};

/**
 * What keeps this pool's server up here, as { label, off } (`off` = the command that turns it off), or null.
 * `remote use` refuses while one does: in client mode `server` is refused (exit 1), so launchd KeepAlive, a systemd
 * unit or a Windows task (RestartOnFailure) would restart it forever. Only for the pool's default config, as supervisorOf.
 */
export function poolService(cli, configPath) {
  if (WIN32) {
    // shortcut: the install's config path (install-win.mjs); a config elsewhere is never the task's.
    // A turned-off task restarts nothing: that is what the `off` line below leaves.
    if (configPath !== join(homedir(), '.config', `${cli}.json`) || !win32.taskEnabled(cli)) return null;
    return { label: `예약 작업 ${cli}`, off: `schtasks /Change /TN ${cli} /Disable` };
  }
  const s = supervisorOf(cli, configPath);
  // Client mode is for good: the off line must survive a login (systemd's `disable --now` already does).
  return s ? { label: s.label, off: s.offForGood ?? s.off } : null;
}

/** `<pool> update`: macOS/Linux replace an npm-style install (src/update.js), Windows pulls its git clone. */
export const updateCommand = WIN32 ? win32UpdateCommand : unixUpdateCommand;
