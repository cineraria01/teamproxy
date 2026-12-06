// Documents that drifted from the code they describe (docs audit 2026-11-29). Each check is mechanical: a name the
// agent guide cites must exist, an example config key must be read, the docs index must list every runbook and
// install guide, usage guides must not send people to removed tools or an old Node floor, and the CLI help must
// name the command people type.
import test from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, readdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = dirname(dirname(fileURLToPath(import.meta.url)));
const read = path => readFileSync(join(root, path), 'utf8');
const tracked = (...paths) => execFileSync('git', ['ls-files', ...paths], { cwd: root, encoding: 'utf8' })
  .split('\n').filter(Boolean);
const code = tracked('src', 'scripts', 'statusline')
  .map(path => { try { return read(path); } catch { return ''; } })
  .join('\n');

// camelCase names inside `code spans` (`ctx.held`, `poolConfigMismatch`): each must still appear in the code.
function citedNames(markdown) {
  const names = new Set();
  for (const [, span] of markdown.matchAll(/`([^`\n]+)`/g)) {
    for (const [name] of span.matchAll(/\b[a-z_][A-Za-z0-9_]*[A-Z][A-Za-z0-9_]*\b/g)) names.add(name);
  }
  return [...names];
}

test('every camelCase name CLAUDE.md and AGENTS.md cite exists in src/, scripts/ or statusline/', () => {
  for (const doc of ['CLAUDE.md', 'AGENTS.md']) {
    const missing = citedNames(read(doc)).filter(name => !code.includes(name));
    assert.deepEqual(missing, [], `${doc} cites names the code no longer has`);
  }
});

test('AGENTS.md only points at CLAUDE.md, and CLAUDE.md says so at the top', () => {
  const agents = read('AGENTS.md');
  assert.ok(agents.split('\n').length <= 40, 'AGENTS.md is a short pointer, not a second copy of the guide');
  assert.match(agents, /CLAUDE\.md/);
  assert.match(read('CLAUDE.md').split('\n').slice(0, 6).join('\n'), /AGENTS\.md/);
});

test('every key in the example configs is read by src/', () => {
  const src = tracked('src').filter(path => path.endsWith('.js')).map(read).join('\n');
  for (const example of ['config.example.json', 'config.codex.example.json']) {
    const keys = new Set();
    const walk = value => {
      if (Array.isArray(value)) return value.forEach(walk);
      if (value && typeof value === 'object') {
        for (const [key, inner] of Object.entries(value)) { keys.add(key); walk(inner); }
      }
    };
    walk(JSON.parse(read(example)));
    // Model ids under modelFallbacks are values the operator chooses, not keys the code reads.
    const unread = [...keys].filter(key => !key.startsWith('claude-') && !new RegExp(`\\b${key}\\b`).test(src));
    assert.deepEqual(unread, [], `${example} carries keys nothing reads`);
  }
});

test('docs/README.md lists every runbook and install guide', () => {
  const index = read('docs/README.md');
  for (const dir of ['docs/runbooks', 'docs/install']) {
    for (const file of readdirSync(join(root, dir)).filter(name => name.endsWith('.md'))) {
      assert.ok(index.includes(`${dir.slice('docs/'.length)}/${file}`), `docs/README.md does not list ${dir}/${file}`);
    }
  }
});

const usageGuides = () => ['README.md', 'CONTRIBUTING.md', 'AGENTS.md', ...tracked('docs/install')]
  .filter(path => path.endsWith('.md'));

test('usage guides state the Node floor package.json enforces (26), not Node 18 or 20.19', () => {
  assert.equal(JSON.parse(read('package.json')).engines.node, '>=26');
  for (const path of usageGuides()) {
    assert.doesNotMatch(read(path), /Node(\.js)? (18|20\.19)\b/, `${path} still says Node 18 or 20.19`);
  }
});

test('usage guides no longer mention cmux; dated docs and runbooks that do carry the removal line', () => {
  for (const path of usageGuides()) assert.doesNotMatch(read(path), /cmux/i, `${path} still mentions cmux`);
  const kept = tracked('docs').filter(path => path.endsWith('.md') && !path.startsWith('docs/reference/')
    && !path.startsWith('docs/install/') && path !== 'docs/README.md');
  for (const path of kept) {
    const text = read(path);
    if (!/cmux/i.test(text)) continue;
    assert.match(text.split('\n').slice(0, 8).join('\n'), /2026-11-29 cmux 코드 삭제|2026-11 현재 이 운영 환경\(Herdr\)에서는 쓰지 않는다/,
      `${path} mentions cmux without the removal line at the top`);
  }
});

test('runbooks that show the old launchd label or kickstart lead with the current restart (hc kill)', () => {
  for (const path of tracked('docs/runbooks', 'docs/install')) {
    const text = read(path);
    if (!/com\.qjc\.teamcodex|kickstart -k/.test(text)) continue;
    if (path === 'docs/install/INSTALL-ALL.md') continue; // the install guide describes the current job itself
    assert.match(text.split('\n').slice(0, 12).join('\n'), /hc kill/, `${path} shows launchd kickstart without the current method`);
  }
});

test('fork docs send Codex commands to teamcodex, never `teamclaude codex` (that writes the Claude config)', () => {
  // A line may name it only to warn against it (it then says where the accounts would land).
  for (const path of [...usageGuides(), ...tracked('docs/runbooks'), 'CLAUDE.md']) {
    const told = read(path).split('\n')
      .filter(line => /teamclaude codex /.test(line) && !/teamclaude\.json|Claude config|Claude 설정/.test(line));
    assert.deepEqual(told, [], `${path} tells people to run teamclaude codex`);
  }
});

function help(args, env = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'teamproxy-help-'));
  const run = spawnSync(process.execPath, args, {
    cwd: root,
    encoding: 'utf8',
    env: { ...process.env, TEAMCLAUDE_PROVIDER: '', TEAMCLAUDE_CONFIG: join(dir, 'config.json'), ...env },
  });
  assert.equal(run.status, 0, run.stderr);
  return run.stdout;
}

test('the Claude help is headed by the command people type and lists the options the code reads', () => {
  const text = help(['src/teamclaude.js', 'help']);
  assert.match(text, /^TeamClaude - /);
  assert.match(text, /Usage: teamclaude \[command\]/);
  assert.doesNotMatch(text.split('\n').slice(0, 4).join('\n'), /teamcodex/i);
  for (const option of ['--version', 'accounts [-v]', '--account', '--method', '--data', '--no-check']) {
    assert.ok(text.includes(option), `help does not mention ${option}`);
  }
});

test('the Codex help shows `teamcodex [command]` (the wrapper adds the codex prefix itself)', () => {
  const text = help(['src/index.js', 'codex', 'help'], { TEAMCLAUDE_PROVIDER: 'codex' });
  assert.match(text, /Usage: teamcodex \[command\]/);
  assert.match(text, /--version/);
});
