const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

test('synthetic develop history keeps WAV geometry and each compressed chart digest', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jingchen-develop-faults-'));
  const env = { ...process.env };
  for (const name of Object.keys(env)) {
    if (/^(APP_DB_PATH|JINGCHEN_.*|ELECTRON_.*|VITE_.*|PYTHONPATH|PYTHONSTARTUP|TEMP|TMP)$/i.test(name)) delete env[name];
  }
  Object.assign(env, { APP_DB_PATH:path.join(root, 'database', 'settings.db'),
    JINGCHEN_BASE_DIR:path.join(root, 'application'), TEMP:path.join(root, 'scratch'), TMP:path.join(root, 'scratch'),
    PYTHONDONTWRITEBYTECODE:'1', PYTHONUTF8:'1', PYTHONIOENCODING:'utf-8' });
  for (const directory of ['database', 'scratch', 'application/data']) fs.mkdirSync(path.join(root, directory), { recursive:true });
  const helper = path.join(__dirname, 'develop_fault_fixture.py');
  const python = args => {
    const result = spawnSync('python', args, { cwd:root, env, encoding:'utf8', windowsHide:true, timeout:30_000 });
    assert.equal(result.status, 0, result.stderr || result.error?.message);
    return result.stdout;
  };
  try {
    python([helper, 'create', root]);
    python(['-c', String.raw`
import json, sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    faults=json.dumps([f"合成故障{i}" for i in range(10)], ensure_ascii=False)
    db.execute("UPDATE test_config_table SET fault_types_json=?, manual_judgment_buttons_visible=1 WHERE config_id=101", (faults,))
    db.execute("UPDATE test_config_table SET fault_types_json=?, manual_judgment_buttons_visible=0 WHERE config_id=102", (faults,))
`, env.APP_DB_PATH]);
    python([helper, 'seed-judgments', root]);
    const summary = JSON.parse(python(['-c', String.raw`
import hashlib, json, sqlite3, sys, wave, zlib
from pathlib import Path
root=Path(sys.argv[1]); directory=root/'application'/'data'
with sqlite3.connect((directory/'run_v2.db').as_uri()+'?mode=ro', uri=True) as db:
    runs=db.execute("SELECT run_id,config_id,config_snapshot_json FROM run WHERE run_id LIKE '%020%' ORDER BY config_id").fetchall()
    result=[]
    for run_id, config_id, raw_config in runs:
        frozen=json.loads(raw_config)['config']
        assert frozen['selected_channels']==[0,1] and frozen['vibration_view_channel_index']==1
        audio=db.execute("SELECT final_path,sample_rate_hz,channel_count,frame_count,duration_ms FROM audio WHERE run_id=?", (run_id,)).fetchone()
        with wave.open(audio[0], 'rb') as wav:
            assert (wav.getframerate(),wav.getnchannels(),wav.getnframes())==tuple(audio[1:4])==(48000,2,14400)
        assert audio[4]==300
        reference=json.loads(db.execute("SELECT result_payload_json FROM analysis_attempt WHERE run_id=?", (run_id,)).fetchone()[0])
        compressed=(directory/'run_results'/reference['artifact_file']).read_bytes()
        raw=zlib.decompress(compressed)
        assert len(compressed)==reference['compressed_bytes'] and len(raw)==reference['uncompressed_bytes']
        assert hashlib.sha256(raw).hexdigest()==reference['sha256']
        saved=json.loads(raw)['result']
        assert set(saved['chart_payload'])=={'0','1'} and saved['chart_payload']['1']['vibration']['channel_index']==1
        assert saved['displayed_config_id']==config_id and saved['analysis_window']==[0.05,0.25]
        result.append(saved['chart_payload']['0']['fft']['levels_db'])
assert len(result)==2 and result[0]!=result[1]
print(json.dumps(result))
`, root]));
    assert.equal(summary.length, 2);
  } finally {
    const absolute = path.resolve(root);
    assert.equal(path.dirname(absolute), path.resolve(os.tmpdir()));
    assert.ok(path.basename(absolute).startsWith('jingchen-develop-faults-'));
    fs.rmSync(absolute, { recursive:true, force:true, maxRetries:4, retryDelay:100 });
  }
});
