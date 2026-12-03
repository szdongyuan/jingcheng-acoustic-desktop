const { after, before, test } = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');

let server;
let plc;
before(async () => {
  const { createServer } = await import('vite');
  server = await createServer({ root: path.resolve(__dirname, '..'),
    server: { middlewareMode: true }, appType: 'custom', logLevel: 'silent' });
  plc = await server.ssrLoadModule('/src/plcSettingsData.ts');
});
after(async () => server?.close());

test('PLC settings declare the speed offset as a REAL', () => {
  const fields = plc.plcOffsetGroups.flatMap(group => group.fields);
  assert.deepEqual(fields.find(([key]) => key === 'rotation_speed_offset'),
    ['rotation_speed_offset', '转速地址', 'real']);
});

test('PLC address editor omits legacy spectrum score but keeps AI score on save', () => {
  const fields = plc.plcOffsetGroups.flatMap(group => group.fields);
  assert.ok(!fields.some(([key, label]) => key === 'res_score_offset' || label === '评分地址'));
  assert.deepEqual(fields.find(([key]) => key === 'res_ai_score_offset'), ['res_ai_score_offset', 'AI 评分地址', 'real']);
  const prepared = plc.preparePlcDraft({ ...plc.newPlcDraft, name: '工位', ip: '127.0.0.1',
    offsets: { res_score_offset: '132.0', res_ai_score_offset: '136.0' } });
  assert.ok(!Object.hasOwn(prepared.profile.offsets, 'res_score_offset'));
  assert.equal(prepared.profile.offsets.res_ai_score_offset, '136.0');
});

test('PLC settings accept byte addresses only when all four speed bytes fit', () => {
  const prepare = (offsets) => plc.preparePlcDraft({ ...plc.newPlcDraft, name: '工位', ip: '127.0.0.1', offsets });
  for (const address of ['2', ' 2.0 ', '2097148.0']) {
    assert.equal(prepare({ rotation_speed_offset: address }).profile?.offsets.rotation_speed_offset, address.trim());
  }
  for (const address of ['2.1', '2.', '-1', '2097149.0', '2097150', '2097151']) {
    assert.match(prepare({ rotation_speed_offset: address }).error, /转速地址无效/, address);
  }
  assert.equal(prepare({ start_signal_offset: '2097151.7' }).profile?.offsets.start_signal_offset, '2097151.7');
});
