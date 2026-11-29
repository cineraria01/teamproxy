import { test } from 'node:test';
import assert from 'node:assert/strict';

import { isCodexSessionId } from '../src/codex-session.js';

test('isCodexSessionId accepts only an exact UUID', () => {
  for (const value of [
    '01900000-0000-7000-8000-000000000001',
    '01900000-0000-7000-8000-00000000000A',
    'c0ffee00-1234-4abc-9def-0123456789ab',
  ]) {
    assert.equal(isCodexSessionId(value), true, value);
  }
  for (const value of [
    '',
    'not-a-codex-session-id',
    '01900000-0000-7000-8000-00000000000',
    ' 01900000-0000-7000-8000-000000000001',
    '01900000-0000-7000-8000-000000000001\n',
    '01900000-0000-0000-8000-000000000001',
    '01900000-0000-7000-c000-000000000001',
    '--last',
    null,
    undefined,
    42,
    { id: '01900000-0000-7000-8000-000000000001' },
  ]) {
    assert.equal(isCodexSessionId(value), false, String(value));
  }
});
