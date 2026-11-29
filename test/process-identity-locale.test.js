// The macOS start token is `ps lstart` (src/platform.js processStartToken). Under a non-POSIX ambient locale ps
// would print a localized date the recorded identity could not be compared with, so the token forces LC_TIME=C.
// (Linux no longer reads lstart for the identity: its token is /proc start ticks, see process-identity.test.js.)
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';

const PLATFORM_URL = new URL('../src/platform.js', import.meta.url).href;

function availableNonPosixLocale() {
  if (process.platform === 'win32') return null;
  const listed = spawnSync('locale', ['-a'], { encoding: 'utf8' });
  if (listed.status !== 0) return null;
  return listed.stdout
    .split('\n')
    .map(line => line.trim())
    .find(line => /^(ko_KR|ja_JP|zh_CN|de_DE|fr_FR)\.UTF-?8$/i.test(line)) || null;
}

test('the macOS start token stays a C-locale lstart under a non-POSIX ambient locale', t => {
  const locale = availableNonPosixLocale();
  if (!locale) {
    t.skip('no non-POSIX UTF-8 locale installed on this machine');
    return;
  }
  const script = `const { processStartToken } = await import(${JSON.stringify(PLATFORM_URL)});
process.stdout.write(JSON.stringify(processStartToken(process.pid, { platform: 'darwin' })));`;
  const run = spawnSync(process.execPath, ['--input-type=module', '-e', script], {
    encoding: 'utf8', env: { ...process.env, LC_ALL: locale, LANG: locale },
  });
  assert.equal(run.status, 0, run.stderr);
  const token = JSON.parse(run.stdout);
  assert.equal(typeof token, 'string', `a token under ambient ${locale}`);
  assert.match(token, /^[A-Z][a-z]{2} [A-Z][a-z]{2} [ \d]\d \d\d:\d\d:\d\d \d{4}$/);
  assert.ok(Number.isFinite(new Date(token).getTime()), 'the token must be a Date-parseable C-locale lstart');
});
