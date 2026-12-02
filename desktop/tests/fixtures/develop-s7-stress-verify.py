"""Read-only verification of the disposable Electron alternating PLC run."""

from contextlib import closing
import hashlib
import json
import math
from pathlib import Path
import sqlite3
import struct
import sys
import zlib


def connect(path):
    assert path.is_absolute() and path.is_file()
    connection = sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)
    connection.row_factory = sqlite3.Row
    return closing(connection)


def document(path):
    return json.loads(path.read_text(encoding="utf-8"))


def sha(data):
    return hashlib.sha256(data).hexdigest()


def get_result(data, attempt):
    reference = json.loads(attempt["result_payload_json"])
    assert reference["schema"] == "analysis-result-artifact/v1" and reference["codec"] == "zlib"
    artifact_name = reference["artifact_file"]
    assert Path(artifact_name).name == artifact_name
    path = (data / "run_results" / artifact_name).resolve(strict=True)
    assert path.parent == (data / "run_results").resolve(strict=True)
    compressed = path.read_bytes()
    assert len(compressed) == reference["compressed_bytes"]
    raw = zlib.decompress(compressed)
    assert len(raw) == reference["uncompressed_bytes"] and sha(raw) == reference["sha256"]
    envelope = json.loads(raw)
    assert envelope["judgment"] == attempt["judgment"] == reference["judgment"]
    return envelope["result"], reference["sha256"]


def verify_audio(data, row, cycle, recovery):
    observed, geometry = cycle["raw"], cycle["geometry"]
    assert row["audio_id"] == observed["audio_id"] == recovery["audio_id"]
    audio_path = Path(row["final_path"]).resolve(strict=True)
    assert audio_path.parent == (data / "run_audio").resolve(strict=True)
    assert audio_path == Path(observed["path"]).resolve(strict=True)
    content = audio_path.read_bytes()
    assert content[:4] == b"RIFF" and content[8:16] == b"WAVEfmt "
    assert len(content) == row["byte_size"] == struct.unpack_from("<I", content, 4)[0] + 8
    fmt_size, tag, channels, rate, byte_rate, align, bits, extra = struct.unpack_from("<IHHIIHHH", content, 16)
    assert (fmt_size, tag, align, bits, extra) == (18, 3, channels * 4, 32, 0)
    assert byte_rate == rate * align
    assert content[38:42] == b"fact" and content[50:54] == b"data"
    fact_size, frames = struct.unpack_from("<II", content, 42)
    data_bytes, = struct.unpack_from("<I", content, 54)
    assert fact_size == 4 and data_bytes == frames * align
    end = 58 + data_bytes
    pcm = content[58:end]
    assert len(pcm) == data_bytes and all(math.isfinite(sample) for sample, in struct.iter_unpack("<f", pcm))
    if end != len(content):
        assert content[end:end + 4] == b"LIST" and content[end + 8:end + 12] == b"INFO"
        assert end + 8 + struct.unpack_from("<I", content, end + 4)[0] == len(content)
    assert rate == geometry["sample_rate_hz"] == row["sample_rate_hz"] == recovery["sample_rate"]
    assert channels == len(geometry["channels"]) == row["channel_count"] == recovery["channels"]
    assert frames == geometry["frames"] == row["frame_count"] == int(recovery["expected_frames"])
    assert row["source_kind"] == "CAPTURED_AUDIO" and row["container_format"] == "WAV_IEEE_FLOAT"
    assert [observed[key] for key in ("target_frames", "received_frames", "durable_frames", "native_accepted_frames")] == [frames] * 4
    assert observed["phase"] == "saved" and observed["frame_origin"] == "plc_observed_cursor"
    assert observed["volatile_recovery_blocks"] == 0 and not observed["preparation_custody_retained"]
    assert recovery["recording_sealed"] and recovery["audio_for_run_exists"] and recovery["trigger_source"] == "PLC"
    assert recovery["source_channels"] == geometry["channels"]
    generation = observed["source_generation"]
    start = observed["source_start_frame"]
    assert generation > 0 and int(recovery["source_generation"]) == generation
    plc = recovery["plc_observation"]
    assert int(plc["source_start_frame"]) == start and not plc["trigger_clock_verified"]
    digest = sha(pcm)
    assert recovery["verified_prefix"] == {
        "start_frame": str(start), "end_frame_exclusive": str(start + frames),
        "frames": str(frames), "pcm16_sha256": digest,
    }
    return digest, [start, start + frames]


def verify_analysis(data, control, row, cycle, result, attempt, digest, seed):
    observed, order = cycle["raw"], cycle["order"]
    config = json.loads(row["config_snapshot_json"])
    workorder = {name: order[name] for name in ("sn", "model", "rotation_speed")}
    assert config["workorder"] == result["review"]["workorder"] == workorder
    assert config["channel_mapping"]["channel_order"] == cycle["geometry"]["channels"]
    config_id = int(cycle["configId"])
    assert config_id == row["config_id"] == result["displayed_config_id"]
    assert row["state"] == "SUCCEEDED" and row["judgment_source"] == "AUTOMATIC"
    assert row["judgment"] == attempt["judgment"] == ("PASS" if cycle["feedback"]["pass"] else "FAIL")
    assert attempt["audio_id"] == observed["audio_id"] and attempt["attempt_kind"] == "INITIAL" and attempt["state"] == "SUCCEEDED"
    attempt_id, sn = attempt["attempt_id"], order["sn"]
    ai = result["review"]["ai_result"]
    identity = {"attempt_id": attempt_id, "audio_id": observed["audio_id"], "run_id": observed["run_id"]}
    assert {name: ai["evidence"][name] for name in identity} == identity
    assert ai["status"] == "success" and ai["toolchain_id"] == "fixture-stress-ai" and ai["ai_label"] == "OK"
    assert ai["execution_mode"] == "resident_process"
    score = int(sha((seed + "\0" + sn).encode("ascii"))[:6], 16) / 16777216
    assert ai["score"] == result["ai_score"] == cycle["feedback"]["metrics"]["ai_score"] == score
    choice = document(data / "ai_runs" / attempt_id / "artifacts" / "choice.json")
    assert choice == document(control / f"ai-{sn}.json")
    expected = {"request_id": attempt_id, "test_run_id": observed["run_id"], "audio_id": observed["audio_id"],
                "sn": sn, "config_id": config_id, "ai_label": "OK", "score": score, "pcm16_sha256": digest,
                "source_channels": cycle["geometry"]["channels"], "frames": observed["durable_frames"],
                "sample_rate_hz": row["sample_rate_hz"], "toolchain_id": "fixture-stress-ai"}
    for name, value in expected.items():
        assert choice[name] == value, (sn, name, choice[name], value)
    rate = row["sample_rate_hz"]
    window = config["analysis"]
    assert result["analysis_window"] == [window["window_start_seconds"], window["window_end_seconds"]]
    window_frames = [round(seconds * rate) for seconds in result["analysis_window"]]
    for key, frame in zip(("window_start_frame", "window_end_frame_exclusive"), window_frames, strict=True):
        assert choice[key] == ai["evidence"][key] == frame
    assert ai["evidence"]["pcm16_sha256"] == digest
    assert ai["evidence"]["channel_order"] == cycle["geometry"]["channels"]
    return score, window_frames


def verify_plc(effects, cycle, result, score, recovery):
    observed, feedback = cycle["raw"], cycle["feedback"]
    attempts = effects.execute("""SELECT a.kind, a.association, a.intent, r.kind AS receipt_kind, r.evidence
       FROM plc_attempt AS a JOIN plc_receipt AS r ON r.token=a.token WHERE a.run_id=? ORDER BY a.kind""", (observed["run_id"],)).fetchall()
    assert [attempt["kind"] for attempt in attempts] == [1, 2]
    for attempt in attempts:
        association, intent = json.loads(attempt["association"]), json.loads(attempt["intent"])
        assert association["run_id"] == observed["run_id"] and association["plc_id"] == cycle["plcId"]
        assert association["audio_generation"] == str(observed["source_generation"])
        assert association["trigger_sequence"] == recovery["plc_observation"]["trigger_sequence"]
        assert attempt["receipt_kind"] == 1 and attempt["evidence"] == bytes(intent["expected_readback_sha256"])
    completion = json.loads(attempts[1]["intent"])
    writes = {operation["field"]: operation for operation in json.loads(completion["request_payload"])[-1]}
    sonic_channels = result["judgment_payload"]["channel_results"]
    chart = result["chart_payload"]
    summary = next((row["actual_value"] for row in result["summary_payload"]["rows"] if row["item_key"] == "stft_score"), None)
    if summary is None:
        summary = next(lane["stft_score"]["summary_score"] for lane in chart.values()
                       if lane.get("stft_score", {}).get("summary_score") is not None)
    metrics = {"score": summary, "spl": max(channel["spl_max_db"] for channel in sonic_channels),
               "loudness": max(channel["loudness_max_sone"] for channel in sonic_channels),
               "vibration": max(lane["vibration"]["overall_rms"] for lane in chart.values() if "vibration" in lane),
               "ai_score": score}
    for name, value in metrics.items():
        assert bytes(writes[name]["big_endian"]) == struct.pack(">f", value) == struct.pack(">f", feedback["metrics"][name]), name
    assert writes["result"]["value"] == feedback["pass"]
    assert bytes(writes["output_sn"]["length_and_body"]) == bytes([len(cycle["order"]["sn"])]) + cycle["order"]["sn"].encode("ascii")
    assert bytes(writes["error"]["big_endian"]) == b"\0\0"


def verify(root, evidence_path, recovery_path):
    assert root.is_absolute() and root.name.startswith("jingchen-develop-dongyuan-")
    data = root / "data"
    evidence = document(evidence_path)
    control = evidence_path.parent / "alternating-control"
    recovered = document(recovery_path)
    cycles = evidence["cycles"]
    assert len(cycles) == len(recovered) == 16
    assert len(list(control.glob("ai-*.json"))) == len(list(control.glob("release-*"))) == 16
    assert len({cycle["order"]["sn"] for cycle in cycles}) == 16
    records = []
    with (connect(data / "run_v2.db") as runs, connect(data / "develop_plc_effects.db") as effects,
          connect(root / "fixture-settings.db") as original):
        persisted = {entry[0] for entry in runs.execute("SELECT run_id FROM run")}
        assert persisted == set(evidence["baseline"]) | {cycle["raw"]["run_id"] for cycle in cycles}
        for index, (cycle, recovery) in enumerate(zip(cycles, recovered, strict=True)):
            run_id = cycle["raw"]["run_id"]
            assert cycle["index"] == index % 2 and cycle["round"] == index // 2 + 1
            assert run_id == recovery["run_id"] and cycle["raw"]["trigger_source"] == "PLC"
            row, = runs.execute("SELECT r.*,a.* FROM run AS r JOIN audio AS a USING (run_id) WHERE r.run_id=?", (run_id,)).fetchall()
            assert row["trigger_source"] == "PLC" and row["ingress_kind"] == "CAPTURED"
            attempt, = runs.execute("SELECT * FROM analysis_attempt WHERE run_id=?", (run_id,)).fetchall()
            digest, source_window = verify_audio(data, row, cycle, recovery)
            result, artifact_sha = get_result(data, attempt)
            score, analysis_window = verify_analysis(data, control, row, cycle, result, attempt, digest, evidence["seed"])
            recording, analysis, offset, channels = original.execute("""SELECT record_duration,analysis_duration,
                analysis_window_offset_ms,selected_channels FROM test_config_table WHERE config_id=?""", (row["config_id"],)).fetchone()
            rate = row["sample_rate_hz"]
            assert round(recording * rate) == row["frame_count"] and json.loads(channels) == cycle["geometry"]["channels"]
            assert analysis_window == [round(offset / 1000 * rate), round((offset / 1000 + analysis) * rate)]
            verify_plc(effects, cycle, result, score, recovery)
            if index + 1 < len(cycles):
                following = cycles[index + 1]
                assert cycle["rawObservedMs"] <= following["triggeredMs"] <= cycle["aiReleasedMs"]
            if records and records[-1]["source_generation"] == cycle["raw"]["source_generation"]:
                assert source_window[0] >= records[-1]["source_window"][1]
            records.append({"run_id": run_id, "audio_id": row["audio_id"], "attempt_id": attempt["attempt_id"], "pcm16_sha256": digest,
                            "artifact_sha256": artifact_sha, "sn": cycle["order"]["sn"], "score": score,
                            "source_generation": cycle["raw"]["source_generation"], "source_window": source_window,
                            "analysis_window": analysis_window, "plc": cycle["feedback"]})
        assert effects.execute("SELECT count(*) FROM plc_attempt").fetchone()[0] == 32
    return records


def main():
    mode, *paths = sys.argv[1:]
    if mode == "baseline":
        with connect(Path(paths[0])) as runs:
            print(json.dumps([row[0] for row in runs.execute("SELECT run_id FROM run ORDER BY run_id")]))
    elif mode == "verify":
        print(json.dumps(verify(*map(Path, paths)), separators=(",", ":")))
    else:
        raise ValueError("unknown fixture verification stage")


if __name__ == "__main__":
    main()
