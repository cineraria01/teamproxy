#!/usr/bin/env node
// node scripts/rename-cursor-pool.mjs [--dry-run]
//
// Once per machine (2026-12-03): the Cursor pool's commands became `teambuild` (Cursor was renamed Grok Build).
// Moves a hand install (docs/install/INSTALL-ALL.md: wrapper ~/.local/bin/teamcursor, ~/.config/teamcursor.json and
// the files beside it; macOS: launchd <prefix>.teamcursor running `teamproxy-hc-server teamcursor`, hc terminal
// teamcursor-proxy; Linux: systemd user unit teamcursor) to the new names, and leaves `teamcursor` as an alias
// (`exec …/teambuild "$@"`). Unchanged: provider `cursor`, the port, the install folder (…/teamcursor-global), the
// accounts. An app-mode install (selvi) is not moved: scripts/install-app.mjs puts teambuild beside it.
//
// It copies what is there, renamed, rather than writing a template: every file it makes is an existing one with
// TeamCursor → TeamBuild and teamcursor → teambuild. --dry-run only reads and prints the plan. Run twice, the
// second run says "이미 옮김". A failed step puts everything back (the journal is in
// ~/.local/state/teamproxy-rename/<time>/undo.json) and starts the old supervisor again; exit 1.
import { spawnSync } from 'node:child_process';
import { chmodSync, copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { PLATFORM, supervisorOf, waitFor } from '../src/platform.js';
import { quiesce } from '../src/update.js';
import { cursorArgv, cursorConfigFile, installStatusLine } from '../src/hud/pool-statusline.js';

const OLD = 'teamcursor';
const NEW = 'teambuild';
const APP_MARKER = '# teamproxy-app';
// Tests only (node --test): a supervisor that never starts is given up on sooner.
const START_MS = (process.env.NODE_TEST_CONTEXT && Number(process.env.TEAMPROXY_RENAME_START_MS)) || 120_000;

const say = line => console.log(`[rename-cursor-pool] ${line}`);
const home = homedir();
const tilde = p => (p.startsWith(`${home}/`) ? `~${p.slice(home.length)}` : p);
const read = p => { try { return readFileSync(p, 'utf8'); } catch { return null; } };
// shortcut: a home folder whose own name holds "teamcursor" would be renamed inside file contents too; none does.
const renamed = text => text.replaceAll('TeamCursor', 'TeamBuild').replace(/teamcursor(?!-global)/g, NEW);
const renamedPath = p => join(dirname(p), renamed(basename(p)));
const run = (cmd, args) => spawnSync(cmd, args, { encoding: 'utf8', timeout: 60_000 });
const must = (cmd, args) => {
  const r = run(cmd, args);
  if (r.status !== 0) throw new Error(`${[cmd, ...args].join(' ')} 실패(종료 ${r.status}): ${(r.stderr || r.error?.message || '').trim().slice(-200)}`);
  return r;
};
const answers = async port => {
  try { return (await fetch(`http://127.0.0.1:${port}/teamclaude/status`, { signal: AbortSignal.timeout(3000) })).status === 200; } catch { return false; }
};

class Stop extends Error {}
const stop = message => { throw new Stop(message); };

/** Step 1: read everything, change nothing. Returns the plan, or ends the run (already moved, nothing to do). */
function inspect() {
  if (PLATFORM !== 'darwin' && PLATFORM !== 'linux') stop(`${PLATFORM}: macOS(launchd)와 Linux(systemd)만 다룹니다 — Windows에는 cursor 풀이 없습니다`);
  const cfgDir = process.env.XDG_CONFIG_HOME || join(home, '.config');
  const oldConfig = join(cfgDir, `${OLD}.json`);
  const newConfig = join(cfgDir, `${NEW}.json`);
  if (!existsSync(oldConfig)) {
    say(existsSync(newConfig) ? `이미 옮김: ${tilde(newConfig)}이 있고 ${tilde(oldConfig)}은 없습니다` : `옮길 것 없음: ${tilde(oldConfig)}이 없습니다`);
    return null;
  }
  const bin = join(home, '.local', 'bin');
  const wrapper = join(bin, OLD);
  const wrapperText = read(wrapper);
  if (wrapperText?.includes(APP_MARKER)) {
    say(`앱 모드 설치본(${tilde(wrapper)}에 ${APP_MARKER}): 셀비 앱이 맡습니다 — install-app.mjs가 teambuild와 별칭 teamcursor를 깝니다. 할 일 없음`);
    return null;
  }
  if (existsSync(newConfig)) stop(`${tilde(oldConfig)}과 ${tilde(newConfig)}이 둘 다 있습니다 — 어느 쪽이 맞는지 손으로 정하세요`);
  if (wrapperText === null) stop(`${tilde(wrapper)}이 없습니다 — 감독이 부를 새 래퍼를 본뜰 원본이 없습니다`);
  // The moved supervisor runs the wrapper's install (PKG), not this checkout: older code there would not know a
  // teambuild.json supervisor (supervisorOf) and `restart`/`run` would start a server beside launchd/systemd.
  const pkg = wrapperText.match(/^PKG=["']?([^"'\s]+)/m)?.[1]?.replace(/^\\?\$\{?HOME\}?(?=\/)/, home);
  if (!pkg) stop(`${tilde(wrapper)}에서 설치본(PKG=…)을 찾지 못했습니다`);
  if (!read(join(pkg, 'src', 'config.js'))?.includes('OLD_POOL_NAMES')) {
    stop(`설치본 ${tilde(pkg)}이 아직 옛 코드입니다 — 먼저 ${OLD} update --all로 갱신한 뒤 다시 돌리세요(바꾼 것 없음)`);
  }

  let config;
  try { config = JSON.parse(read(oldConfig)); } catch { stop(`${tilde(oldConfig)}을 JSON으로 읽지 못했습니다`); }
  const plan = {
    cfgDir, oldConfig, newConfig, wrapper, wrapperText, newWrapper: join(bin, NEW),
    port: config?.proxy?.port ?? 3460, apiKey: config?.proxy?.apiKey,
    accounts: (config?.accounts ?? []).map(a => a.name),
    files: readdirSync(cfgDir).filter(n => n.startsWith(`${OLD}.`)).map(n => join(cfgDir, n)),
    state: null, supervisor: null, logDir: null,
  };
  try { plan.state = JSON.parse(read(oldConfig.replace(/\.json$/, '.server.json'))); } catch { /* not running */ }
  const stateDir = join(home, '.local', 'state', OLD);
  if (existsSync(stateDir) && !existsSync(renamedPath(stateDir))) plan.logDir = stateDir;

  const uid = process.getuid();
  if (PLATFORM === 'darwin') {
    const agents = join(home, 'Library', 'LaunchAgents');
    const found = (existsSync(agents) ? readdirSync(agents) : [])
      .filter(n => n.endsWith('.plist') && !n.startsWith('kr.selvi.teamproxy.'))
      .map(n => ({ plist: join(agents, n), text: read(join(agents, n)) ?? '' }))
      .filter(({ text }) => /teamcursor/i.test(text));
    if (found.length > 1) stop(`teamcursor를 부르는 launchd 에이전트가 ${found.length}개입니다: ${found.map(f => tilde(f.plist)).join(', ')}`);
    if (found.length) {
      const { plist, text } = found[0];
      const label = text.match(/<key>Label<\/key>\s*<string>([^<]+)<\/string>/)?.[1];
      if (!label) stop(`${tilde(plist)}에 Label이 없습니다`);
      const args = [...(text.match(/<key>ProgramArguments<\/key>\s*<array>([\s\S]*?)<\/array>/)?.[1] ?? '').matchAll(/<string>([^<]*)<\/string>/g)].map(m => m[1]);
      plan.supervisor = {
        kind: 'launchd', plist, text, label, newLabel: renamed(label), newPlist: join(agents, `${renamed(label)}.plist`),
        domain: `gui/${uid}`, loaded: run('launchctl', ['print', `gui/${uid}/${label}`]).status === 0,
        // A launcher the job runs (e.g. …/launchers/TeamCursor Proxy) is copied under its new name too.
        launchers: args.filter(a => a.startsWith('/') && /teamcursor/i.test(basename(a)) && existsSync(a)),
      };
    }
  } else {
    const unitDir = join(cfgDir, 'systemd', 'user');
    const unit = join(unitDir, `${OLD}.service`);
    if (existsSync(unit)) plan.supervisor = { kind: 'systemd', unit, text: read(unit), newUnit: join(unitDir, `${NEW}.service`) };
  }

  const taken = [plan.newWrapper, ...plan.files.map(renamedPath)];
  if (plan.supervisor?.kind === 'launchd') {
    taken.push(plan.supervisor.newPlist, ...plan.supervisor.launchers.map(renamedPath));
    if (run('launchctl', ['print', `gui/${uid}/${plan.supervisor.newLabel}`]).status === 0) stop(`launchd ${plan.supervisor.newLabel}이 이미 올라 있습니다`);
  }
  if (plan.supervisor?.kind === 'systemd') taken.push(plan.supervisor.newUnit);
  const clash = taken.filter(p => existsSync(p));
  if (clash.length) stop(`새 이름이 이미 있습니다: ${clash.map(tilde).join(', ')} — 덮지 않습니다`);
  return plan;
}

function describe(plan) {
  const s = plan.supervisor;
  say(`옛 구성: ${tilde(plan.oldConfig)} (포트 ${plan.port}, 계정 ${plan.accounts.length}개: ${plan.accounts.join(', ') || '없음'}), 래퍼 ${tilde(plan.wrapper)}`);
  say(`감독: ${s ? (s.kind === 'launchd' ? `launchd ${s.label} (${tilde(s.plist)}${s.loaded ? ', 올라 있음' : ', 안 올라 있음'})` : `systemd ${tilde(s.unit)}`) : '없음'}`
    + `, 서버 상태 파일: ${plan.state?.pid ? `pid ${plan.state.pid}, 포트 ${plan.state.port}` : '없음'}`);
  return [
    `2. 요청 비우기: 포트 ${plan.state?.port ?? plan.port}의 진행 중 요청이 0이 되기를 기다리고 drain`,
    `3. 옛 감독 정지: ${!s ? '(감독 없음)' : s.kind === 'launchd' ? `launchctl bootout ${s.domain}/${s.label}, hc kill ${OLD}-proxy` : `systemctl --user stop ${OLD}; systemctl --user disable ${OLD}`}`,
    ...plan.files.map(f => `4. 이름 바꾸기: ${tilde(f)} → ${basename(renamedPath(f))}`),
    ...(plan.logDir ? [`4. 이름 바꾸기: ${tilde(plan.logDir)} → ${basename(renamedPath(plan.logDir))}`] : []),
    `5. 새 래퍼 ${tilde(plan.newWrapper)} (${tilde(plan.wrapper)}의 사본, 설정 경로만 ${NEW}.json), ${OLD}는 별칭 exec '${plan.newWrapper}' "$@"`,
    ...(!s ? ['6. 새 감독: (옛 감독이 없어 등록하지 않음)']
      : s.kind === 'launchd' ? [
        `6. 새 감독: ${tilde(s.newPlist)} (라벨 ${s.newLabel}, ${tilde(s.plist)}의 사본), 옛 plist는 백업 폴더로`,
        ...s.launchers.map(l => `6. 실행기 사본: ${tilde(l)} → ${basename(renamedPath(l))}`),
        `7. 시작: launchctl bootstrap ${s.domain} ${tilde(s.newPlist)} (hc 터미널 ${NEW}-proxy)`,
      ] : [
        `6. 새 감독: ${tilde(s.newUnit)} (${tilde(s.unit)}의 사본), 옛 단위는 백업 폴더로, systemctl --user daemon-reload`,
        `7. 시작: systemctl --user enable --now ${NEW}`,
      ]),
    `8. 확인: ${NEW} status --json이 running, 포트 ${plan.port}, 계정 ${plan.accounts.length}개 같음${s ? `, supervisorOf(${NEW})가 새 감독을 찾음` : ''}`,
    `9. ${tilde(cursorConfigFile())}: 상태 줄 명령이 우리 것(pool-statusline.js --pool cursor)일 때만 --config를 ${NEW}.json으로`,
  ];
}

async function move(plan) {
  const stamp = new Date().toISOString().replace(/[-:]/g, '').replace(/\.\d+Z$/, 'Z');
  const backupDir = join(home, '.local', 'state', 'teamproxy-rename', stamp);
  mkdirSync(backupDir, { recursive: true, mode: 0o700 });
  const journal = [];
  const undo = [];
  const note = (entry, back) => {
    journal.push(entry);
    undo.push(back);
    writeFileSync(join(backupDir, 'undo.json'), `${JSON.stringify(journal, null, 2)}\n`, { mode: 0o600 });
  };
  const moveFile = (from, to) => { renameSync(from, to); note({ op: 'rename', from, to }, () => renameSync(to, from)); };
  const create = (path, text, mode) => { writeFileSync(path, text, { mode, flag: 'wx' }); chmodSync(path, mode); note({ op: 'create', path }, () => rmSync(path, { force: true })); };
  const s = plan.supervisor;

  try {
    // 2. Drain: nothing in flight, new requests held (the 15 s lease) while the old server stops.
    const live = plan.state?.port && await answers(plan.state.port);
    if (live && !s) stop(`감독 없이 도는 서버가 포트 ${plan.state.port}에 있습니다 — ${OLD} stop으로 끈 뒤 다시 돌리세요`);
    if (live) {
      const quiet = await quiesce([{ port: plan.state.port, config: { proxy: { apiKey: plan.apiKey } }, lifecycleId: plan.state.lifecycle?.id ?? null }], 60_000, 1000);
      if (!quiet.ok) stop(`진행 중 요청 ${quiet.active}개가 60초 안에 끝나지 않았습니다 — 아무것도 바꾸지 않았습니다`);
      if (quiet.release) undo.push(() => quiet.release());
      say(`2. 요청 0, drain 걸림`);
    }

    // 3. Stop the old supervisor (and its server).
    if (s?.kind === 'launchd') {
      if (s.loaded) {
        must('launchctl', ['bootout', `${s.domain}/${s.label}`]);
        note({ op: 'launchd-bootout', label: s.label }, () => must('launchctl', ['bootstrap', s.domain, s.plist]));
      }
      if (run('hc', ['get', `${OLD}-proxy`, '--json']).status === 0) {
        run('hc', ['kill', `${OLD}-proxy`]);
        run('hc', ['rm', `${OLD}-proxy`]);
      }
    } else if (s?.kind === 'systemd') {
      must('systemctl', ['--user', 'stop', OLD]);
      must('systemctl', ['--user', 'disable', OLD]);
      note({ op: 'systemd-stop-disable', unit: OLD }, () => {
        must('systemctl', ['--user', 'daemon-reload']);
        must('systemctl', ['--user', 'enable', '--now', OLD]);
      });
    }
    if (live && !await waitFor(async () => !await answers(plan.state.port), 30_000, 250)) stop(`옛 서버가 30초 뒤에도 포트 ${plan.state.port}에서 응답합니다`);
    say(`3. 옛 감독 정지${s ? '' : '(감독 없음)'}`);

    // 4. Config and the files beside it, the log folder. Listed again: the stopped server took its state file along.
    const files = readdirSync(plan.cfgDir).filter(n => n.startsWith(`${OLD}.`)).map(n => join(plan.cfgDir, n));
    for (const f of files) moveFile(f, renamedPath(f));
    if (plan.logDir) moveFile(plan.logDir, renamedPath(plan.logDir));
    say(`4. 파일 ${files.length + (plan.logDir ? 1 : 0)}개 이름 바꿈`);

    // 5. teambuild = the old wrapper renamed; teamcursor = an alias of it.
    create(plan.newWrapper, renamed(plan.wrapperText), 0o755);
    copyFileSync(plan.wrapper, join(backupDir, OLD));
    writeFileSync(plan.wrapper, `#!/bin/sh\n# ${OLD} = ${NEW} (the Cursor pool, renamed 2026-12-03 by scripts/rename-cursor-pool.mjs)\nexec '${plan.newWrapper}' "$@"\n`);
    note({ op: 'alias', path: plan.wrapper, backup: join(backupDir, OLD) }, () => writeFileSync(plan.wrapper, plan.wrapperText));
    say(`5. 래퍼 ${NEW}, 별칭 ${OLD}`);

    // 6-7. The new supervisor, started.
    if (s?.kind === 'launchd') {
      for (const l of s.launchers) create(renamedPath(l), renamed(read(l)), statSync(l).mode & 0o777);
      create(s.newPlist, renamed(s.text), statSync(s.plist).mode & 0o777);
      moveFile(s.plist, join(backupDir, basename(s.plist)));
      if (plan.logDir === null) mkdirSync(renamedPath(join(home, '.local', 'state', OLD)), { recursive: true });
      must('launchctl', ['bootstrap', s.domain, s.newPlist]);
      note({ op: 'launchd-bootstrap', label: s.newLabel }, () => {
        run('launchctl', ['bootout', `${s.domain}/${s.newLabel}`]);
        run('hc', ['kill', `${NEW}-proxy`]);
        run('hc', ['rm', `${NEW}-proxy`]);
      });
    } else if (s?.kind === 'systemd') {
      create(s.newUnit, renamed(s.text), statSync(s.unit).mode & 0o777);
      moveFile(s.unit, join(backupDir, basename(s.unit)));
      must('systemctl', ['--user', 'daemon-reload']);
      must('systemctl', ['--user', 'enable', '--now', NEW]);
      note({ op: 'systemd-enable', unit: NEW }, () => run('systemctl', ['--user', 'disable', '--now', NEW]));
    }
    if (s) {
      say(`6. 새 감독 ${s.kind === 'launchd' ? `launchd ${s.newLabel}` : `systemd ${NEW}`} 등록`);
      if (!await waitFor(() => answers(plan.port), START_MS, 500)) stop(`새 감독이 ${START_MS / 1000}초 안에 포트 ${plan.port}에 서버를 띄우지 않았습니다`);
      say(`7. 포트 ${plan.port} 응답`);
    }

    // 8. The same pool, through the new names.
    const env = { ...process.env };
    for (const k of ['TEAMCLAUDE_PROVIDER', 'TEAMCLAUDE_CONFIG', 'TEAMCLAUDE_SESSION_SUPERVISED']) delete env[k];
    const r = spawnSync(plan.newWrapper, ['status', '--json'], { encoding: 'utf8', env, timeout: 60_000 });
    let status = null;
    try { status = JSON.parse((r.stdout ?? '').trim().split('\n').pop()); } catch { /* checked below */ }
    const names = (status?.accounts ?? []).map(a => a.name);
    if (!status?.ok) stop(`${NEW} status --json이 읽히지 않습니다(종료 ${r.status})`);
    if (s && (!status.running || status.port !== plan.port)) stop(`${NEW} status: running ${status.running}, 포트 ${status.port} (기대: running, ${plan.port})`);
    if (names.join('\n') !== plan.accounts.join('\n')) stop(`계정이 다릅니다: 전 ${plan.accounts.join(', ')} / 뒤 ${names.join(', ')}`);
    if (s) {
      const sup = supervisorOf(NEW, plan.newConfig);
      if (!sup?.owns(status.pid)) stop(`supervisorOf(${NEW})가 pid ${status.pid}를 돌리는 새 감독을 찾지 못했습니다`);
      say(`8. 확인: ${NEW} running, 포트 ${status.port}, 계정 ${names.length}개 같음, 감독 ${sup.label}`);
    } else say(`8. 확인: ${NEW} 설정을 읽음, 계정 ${names.length}개 같음 (감독 없음: 서버는 띄우지 않음)`);

    // 9. cursor-agent's status line, only when it is ours and names the old config.
    const file = cursorConfigFile();
    let line = null;
    try { line = JSON.parse(read(file) ?? 'null')?.statusLine?.command ?? null; } catch { /* not JSON: not ours to touch */ }
    const words = typeof line === 'string' ? cursorArgv(line) : [];
    const at = words.indexOf('--config');
    const ours = basename(words[1] ?? '') === 'pool-statusline.js' && /^node(\.exe)?$/.test(basename(words[0] ?? ''))
      && words[words.indexOf('--pool') + 1] === 'cursor' && words[at + 1] === plan.oldConfig;
    if (ours) {
      const result = installStatusLine('cursor', { configPath: plan.newConfig, node: words[0], script: words[1], log: say });
      if (result.action !== 'updated') stop(`${tilde(file)} 상태 줄을 바꾸지 못했습니다(${result.action})`);
      if (result.backup) note({ op: 'statusline', path: file, backup: result.backup }, () => copyFileSync(result.backup, file));
      say(`9. ${tilde(file)} 상태 줄 --config → ${NEW}.json (백업 ${tilde(result.backup ?? '-')})`);
    } else say(`9. ${tilde(file)}: 우리 상태 줄이 아니거나 없음 — 그대로 둠`);
  } catch (err) {
    say(`실패: ${err.message}`);
    say(`되돌립니다(${undo.length}단계)`);
    for (const back of undo.reverse()) {
      try { await back(); } catch (e) { say(`  되돌리기 실패: ${e.message} — ${tilde(join(backupDir, 'undo.json'))}를 보고 손으로`); }
    }
    if (s && plan.state?.port && !await waitFor(() => answers(plan.state.port), START_MS, 500)) say(`옛 감독이 아직 서버를 띄우지 않았습니다 — ${OLD} status로 보세요`);
    return 1;
  }
  say(`끝: ${NEW}로 옮김. 되돌리기 목록 ${tilde(join(backupDir, 'undo.json'))}`);
  return 0;
}

async function main(argv) {
  const extra = argv.filter(a => a !== '--dry-run');
  if (extra.length) { console.error('Usage: node scripts/rename-cursor-pool.mjs [--dry-run]'); return 2; }
  try {
    const plan = inspect();
    if (!plan) return 0;
    const steps = describe(plan);
    if (argv.includes('--dry-run')) {
      for (const line of steps) say(`(dry-run) ${line}`);
      say('(dry-run) 아무것도 바꾸지 않았습니다');
      return 0;
    }
    return await move(plan);
  } catch (err) {
    if (!(err instanceof Stop)) throw err;
    say(`멈춤: ${err.message}`);
    return 1;
  }
}

process.exitCode = await main(process.argv.slice(2));
