'use strict';

const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const { setTimeout: pause } = require('node:timers/promises');

const SEED = 'jingchen-plc-alternating-v1';
const ROUNDS = 8;
const MEMORY_BYTES = 256;
const LIMITS = [
  ['res_spl_limit_up_offset', 140, 150], ['res_spl_limit_down_offset', 144, 0],
  ['res_loudness_limit_up_offset', 148, 500], ['res_loudness_limit_down_offset', 152, 0],
  ['res_vibrate_limit_up_offset', 156, 250], ['res_vibrate_limit_down_offset', 160, 0],
  ['res_ai_score_limit_down_offset', 164, 0.5],
];
const METRICS = [
  ['score', 'res_score_offset', 116], ['spl', 'res_spl_offset', 108],
  ['loudness', 'res_loudness_offset', 120], ['vibration', 'res_vibrate_data_offset', 124],
  ['ai_score', 'res_ai_score_offset', 112],
];
const OFFSETS = {
  start_signal_offset: '0.0', res_testing_signal_offset: '0.1', res_finish_signal_offset: '0.2', res_result_offset: '0.3',
  rotation_speed_offset: '2.0', sn_code_offset: '6.0', product_model_offset: '32.0', res_error_code_offset: '72.0',
  res_sn_code_offset: '84.0', current_value_offset: '136.0', res_product_model_offset: '192.0',
  ...Object.fromEntries([...METRICS.map(([, key, byte]) => [key, byte]), ...LIMITS].map(([key, byte]) => [key, `${byte}.0`])),
};

function expectedScore(sn) {
  return createHash('sha256').update(`${SEED}\0${sn}`, 'ascii').digest().readUIntBE(0, 3) / 16777216;
}

function testOrder(index, round) {
  const station = index === 0 ? 'A' : 'B';
  const sequence = String(round).padStart(2, '0');
  return { sn: `PLC-${station}-${sequence}`, model: `MOTOR-${station}-${sequence}`,
    rotation_speed: index === 0 ? 1234.5 + round : -2345.25 - round, current: (index === 0 ? 1.25 : 2.5) + round / 16 };
}

function seedCycle(station, cycle) {
  const { sn, model, rotation_speed: speed, current } = cycle.order;
  station.memory.writeFloatBE(speed, 2);
  station.setText(6, 15, sn);
  station.setText(32, 36, model);
  station.memory.writeInt16BE(123, 72);
  station.setText(84, 15, 'WAITING');
  for (const [, , byte] of METRICS) station.memory.writeFloatBE(-1234.5, byte);
  station.memory.writeFloatBE(current, 136);
  for (const [, byte, value] of LIMITS) station.memory.writeFloatBE(value, byte);
  station.setText(192, 36, model);
}

function captureResult(station, cycle, view) {
  const { sn, model, current, ...workorder } = cycle.order;
  assert.deepEqual(view.workorder, { sn, model, ...workorder,
    torque: null, torque_source: null, torque_status: null }, `${sn} changed station work order`);
  const pass = station.bit(3);
  assert.deepEqual(station.writes.slice(cycle.writeStart), [
    { kind: 'bit', address: 1, value: true }, { kind: 'bit', address: 0, value: false },
    { kind: 'bytes', byte: 72, length: 2 }, { kind: 'bytes', byte: 85, length: sn.length + 1 },
    { kind: 'bit', address: 3, value: pass },
    ...METRICS.map(([, , byte]) => ({ kind: 'bytes', byte, length: 4 })),
    { kind: 'bit', address: 2, value: true }, { kind: 'bit', address: 1, value: false },
  ], `${sn} PLC reset or result write sequence mismatch`);
  assert.deepEqual([0, 1, 2].map(station.bit), [false, false, true], `${sn} PLC handshake mismatch`);
  assert.equal(station.memory.readInt16BE(72), 0, `${sn} PLC INT error`);
  assert.equal(station.memory[84], 15, `${sn} PLC STRING capacity changed`);
  assert.equal(station.text(84), sn, `${sn} PLC SN feedback mismatch`);
  assert.equal(station.text(192), model, `${sn} model slot was unexpectedly written by ResultCommit`);
  assert.equal(station.memory[192], 36);
  assert.equal(station.memory.readFloatBE(136), current);
  for (const [, byte, value] of LIMITS) assert.equal(station.memory.readFloatBE(byte), value);
  const metrics = Object.fromEntries(METRICS.map(([key, , byte]) => [key, station.memory.readFloatBE(byte)]));
  for (const metric of Object.values(metrics)) assert.ok(Number.isFinite(metric) && metric !== -1234.5, `${sn} missing PLC metric`);
  assert.equal(metrics.ai_score, expectedScore(sn), `${sn} PLC AI REAL did not match the seeded score`);
  return { pass, metrics, finish: true, returnedSn: sn, confirmedMs: performance.now() };
}

function runDatabaseProof(action, ...args) {
  const output = spawnSync('python', ['-X', 'utf8', path.join(__dirname, 'fixtures', 'develop-s7-stress-verify.py'), action, ...args], {
    encoding: 'utf8', windowsHide: true, timeout: 25_000,
  });
  if (output.error) throw output.error;
  assert.equal(output.status, 0, output.stderr);
  return JSON.parse(output.stdout);
}

async function runAlternating({ page, root, scratch, configs, geometry, stations, ready, status }) {
  const runDb = path.join(root, 'data', 'run_v2.db');
  const baseline = runDatabaseProof('baseline', runDb);
  const control = path.join(scratch, 'alternating-control');
  const plan = Array.from({ length: ROUNDS * 2 }, (_, offset) => {
    const index = offset % 2;
    const round = Math.floor(offset / 2) + 1;
    const { sample_rate_hz, frames, channels } = geometry[index];
    return { index, round, configId: configs[index], geometry: { sample_rate_hz, frames, channels }, order: testOrder(index, round) };
  });
  const connectionsAtTrigger = stations.map(station => station.connectionCount);
  const captureState = () => page.evaluate(async () => {
    const [factory, capture] = await Promise.all([
      window.backend.invoke('develop.factory_status'), window.backend.invoke('develop.capture_status'),
    ]);
    return { factory, capture };
  });
  const known = new Set(baseline);
  const pending = new Map();
  let lastState;
  let confirmed;
  const stationState = (factory, cycle) => factory.stations.find(station => station.config_id === cycle.configId);
  const ensureArmed = factory => {
    assert.equal(factory.phase, 'armed', factory.detail || 'PLC factory state changed during alternating captures');
    assert.equal(factory.arm_id, ready.arm_id);
    for (const station of stations) assert.equal(station.problem, null);
  };

  function trigger(cycle, factory) {
    const station = stations[cycle.index];
    const view = stationState(factory, cycle);
    assert.ok(view?.phase === 'ready' || cycle.afterFinishAck,
      `${cycle.order.sn} station not ready for immediate trigger (${view?.phase}/${view?.run_phase}; ${view?.detail ?? ''})`);
    assert.equal(station.activeConnections, 1);
    assert.deepEqual([0, 1, 2].map(station.bit), [false, false, false], `${cycle.order.sn} needs a cleared cycle`);
    cycle.plcId = view.plc_id;
    cycle.writeStart = station.writes.length;
    cycle.triggeredMs = performance.now();
    pending.set(cycle.index, cycle);
    station.setBit(0, true);
  }

  function drainResults(factory) {
    const acknowledged = new Set();
    for (const [index, cycle] of pending) {
      if (!cycle.raw) continue;
      const view = stationState(factory, cycle);
      assert.notEqual(view?.run_phase, 'faulted', `${cycle.order.sn} station fault: ${view?.detail ?? ''}`);
      if (view?.run_id !== cycle.raw.run_id || view.run_phase !== 'confirmed') continue;
      cycle.feedback = captureResult(stations[index], cycle, view);
      stations[index].setBit(2, false);
      acknowledged.add(index);
      pending.delete(index);
      const next = plan[(cycle.round * 2) + index];
      if (next) seedCycle(stations[index], next);
    }
    return acknowledged;
  }

  function releaseAnalysis(cycle) {
    fs.writeFileSync(path.join(control, `release-${cycle.order.sn}`), '', { flag: 'wx' });
    cycle.aiReleasedMs = performance.now();
  }

  try {
    seedCycle(stations[0], plan[0]);
    seedCycle(stations[1], plan[1]);
    trigger(plan[0], ready);
    for (const [offset, cycle] of plan.entries()) {
      const deadline = performance.now() + 25000;
      for (;;) {
        lastState = await captureState();
        const { factory, capture } = lastState;
        ensureArmed(factory);
        const acknowledged = drainResults(factory);
        const view = stationState(factory, cycle);
        assert.notEqual(view?.run_phase, 'faulted', `${cycle.order.sn} station fault: ${view?.detail ?? ''}`);
        const candidates = capture.runs.filter(row => !known.has(row.capture_id ?? row.run_id));
        assert.ok(candidates.length <= 1, `unexpected extra runs during ${cycle.order.sn}`);
        const row = candidates[0];
        if (row) {
          assert.equal(row.config_id, cycle.configId);
          assert.equal(row.trigger_source, 'PLC');
          assert.ok(!['failed', 'canceled', 'commit_pending', 'interrupted'].includes(row.phase), `${cycle.order.sn}: ${JSON.stringify(row)}`);
          const stableCaptureId = row.capture_id ?? row.run_id;
          cycle.firstCaptureId ??= stableCaptureId;
          assert.equal(cycle.firstCaptureId, stableCaptureId, 'capture identity changed before saving');
          if (row.phase === 'saved') {
            cycle.rawObservedMs = performance.now();
            const { frames } = cycle.geometry;
            assert.deepEqual([row.target_frames, row.durable_frames, row.received_frames], [frames, frames, frames],
              `${cycle.order.sn} raw capture closed without its full planned window`);
            cycle.raw = row;
            known.add(stableCaptureId);
            const next = plan[offset + 1];
            if (next) {
              next.afterFinishAck = acknowledged.has(next.index);
              trigger(next, factory);
              assert.ok(next.triggeredMs - cycle.rawObservedMs < 20, `${cycle.order.sn} handoff was delayed after the saved observation`);
            }
            // The AI fixture cannot return until this cycle's WAV is saved and
            // the companion's Start is already high. No wait for AI precedes it.
            releaseAnalysis(cycle);
            const delta = next ? `${(next.triggeredMs - cycle.rawObservedMs).toFixed(2)} ms to ${next.order.sn}` : 'final capture';
            console.log(`[${offset + 1}/${plan.length}] ${cycle.order.sn} saved ${row.durable_frames}/${row.target_frames} frames, ${delta}`);
            break;
          }
        }
        assert.ok(performance.now() < deadline, `${cycle.order.sn} did not save within its capture deadline`);
        await pause(15);
      }
    }
    const deadline = performance.now() + 25000;
    do {
      confirmed = await status();
      lastState = { ...lastState, factory: confirmed };
      ensureArmed(confirmed);
      drainResults(confirmed);
      if (pending.size === 0 && confirmed.stations.every(row => row.phase === 'ready')) break;
      assert.ok(performance.now() < deadline, 'waiting too long for the final verified PLC receipts and readiness');
      await pause(25);
    } while (true);
  } catch (error) {
    console.error('Alternating PLC capture failed:', error.message);
    // Permit the disposable mock to finish any request started before the
    // failure. This releases AI waits without generating another PLC edge.
    for (const cycle of plan.filter(cycle => cycle.triggeredMs !== undefined && cycle.aiReleasedMs === undefined)) {
      try { releaseAnalysis(cycle); }
      catch (gateError) { console.error(`Could not release ${cycle.order.sn}:`, gateError.message); }
    }
    try {
      const diagnostics = path.join(scratch, 'alternating-failure.json');
      const cycles = plan.filter(cycle => cycle.triggeredMs !== undefined);
      fs.writeFileSync(diagnostics, JSON.stringify({ error: error.stack, lastState, cycles,
        stations: stations.map(station => ({ connections: station.connectionCount, writes: station.writeTrace })) }, null, 2), { flag: 'wx' });
      console.error('Alternating failure evidence', diagnostics);
    } catch (cleanupError) {
      console.error('Could not complete alternating failure diagnostics:', cleanupError.message);
    }
    throw error;
  }
  assert.deepEqual(stations.map(station => station.connectionCount), connectionsAtTrigger, 'an alternating station reconnected');
  assert.equal(new Set(plan.map(cycle => cycle.raw.run_id)).size, ROUNDS * 2);
  assert.equal(new Set(plan.map(cycle => cycle.raw.audio_id)).size, ROUNDS * 2);
  const cycles = plan.map((cycle, index) => ({ ...cycle,
    savedToNextStartMs: plan[index + 1] ? plan[index + 1].triggeredMs - cycle.rawObservedMs : null }));
  const evidencePath = path.join(scratch, 'alternating-captures.json');
  fs.writeFileSync(evidencePath, JSON.stringify({ baseline, seed: SEED, cycles }, null, 2), { flag: 'wx' });
  return { evidencePath, cycles, confirmed, connectionsAtTrigger };
}

async function verifyAlternating({ page, root, scratch, observed }) {
  const recovery = [];
  for (const { raw } of observed.cycles) {
    recovery.push(await page.evaluate(run_id => window.backend.invoke('runs.capture_recovery', { run_id }), raw.run_id));
  }
  const recovered = path.join(scratch, 'alternating-capture-recovery.json');
  fs.writeFileSync(recovered, JSON.stringify(recovery, null, 2), { flag: 'wx' });
  const records = runDatabaseProof('verify', root, observed.evidencePath, recovered);
  return { records, recoveryPath: recovered };
}

module.exports = { MEMORY_BYTES, OFFSETS, SEED, runAlternating, verifyAlternating };
