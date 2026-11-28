// The Node tables draw exactly what the Python footer (src/hud/statusline.py) and Claude status line
// (statusline/statusline-teamclaude.py) drew on 2026-11-29: test/fixtures/footer-golden (five pools, 0/1/6
// accounts, limit/error/off/no-5h accounts, widths 80/120/160, colors on and off, proxy down, not installed).
process.env.TZ = 'Asia/Seoul';

const { test } = await import('node:test');
const assert = (await import('node:assert/strict')).default;
const { readFileSync } = await import('node:fs');
const { claudeStatusText, normalize, renderPool } = await import('../src/hud/render.js');

const here = new URL('./fixtures/footer-golden/', import.meta.url);
const scenarios = JSON.parse(readFileSync(new URL('scenarios.json', here), 'utf8'));
const golden = JSON.parse(readFileSync(new URL('golden.json', here), 'utf8'));
const NOW = scenarios.now * 1000;
const clone = value => structuredClone(value);
const colorEnv = color => (color ? {} : { NO_COLOR: '1' });
const claude = (status, color, model) => claudeStatusText(model ? { model: { display_name: model } } : {},
  status === null || status === 'missing' ? status : normalize(clone(status)), { now: NOW, env: colorEnv(color) }).split('\n');

test('golden: every captured render is drawn byte for byte', () => {
  let checked = 0;
  for (const [key, want] of Object.entries(golden)) {
    const parts = key.split('/');
    const [pool, kind] = parts;
    const color = parts.includes('color');
    let got;
    if (pool === 'claude') {
      const status = kind === 'down' ? null : kind === 'missing' ? 'missing' : scenarios.status[`${pool}/${kind}`];
      got = claude(status, color, parts.at(-1) === 'model' ? 'Opus 5.5' : null);
    } else {
      got = renderPool(clone(scenarios.status[`${pool}/${kind}`]), { now: NOW, color, width: Number(parts[2]), pool });
    }
    assert.deepEqual(got, want, key);
    checked++;
  }
  assert.equal(checked, 92);
});
