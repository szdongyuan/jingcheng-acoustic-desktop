"""Run the develop CPAL recording path against an isolated real-model database."""

from argparse import ArgumentParser
from contextlib import closing
from dataclasses import dataclass
import hashlib
import json
from math import isfinite
import os
from pathlib import Path
import sqlite3
import struct
import sys
import tempfile
from time import perf_counter, sleep
from uuid import uuid4
import wave
import zlib

ROOT = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(ROOT), str(ROOT / "desktop" / "tests")]

from develop_fault_fixture import CONFIG_MODELS, RUN_MODELS, run_schema_markers
from model.channel_config_table import ChannelConfigTable
from model.managed_audio_input_table import ManagedAudioInputTable
from model.test_config_table import TestConfigTable
from model.users_table import UsersTable
from peewee import SqliteDatabase
from base.utils import get_mac_address
from verify_dongyuan_manual_recording import PASSWORD, Rpc

RATE_HZ = 48_000
OVERLAP_SECONDS = (8, 4)
HOST_NAMES = {"Wasapi": "Windows WASAPI", "Asio": "ASIO"}


@dataclass(frozen=True)
class CaptureConfigs:
    hardware_id: str
    full: str
    partial: str
    overlap: tuple[str, str] | None


def create_stores(settings: Path, run_path: Path) -> None:
    configuration = SqliteDatabase(str(settings), pragmas={"foreign_keys": 1})
    with configuration.bind_ctx(CONFIG_MODELS), configuration.connection_context():
        configuration.create_tables(CONFIG_MODELS)
        mac = get_mac_address()
        for name, role in (("fixture_admin", "Admin"), ("fixture_operator", "Operator")):
            password = hashlib.sha1((mac + name + PASSWORD).encode()).hexdigest()
            UsersTable.create(user_name=name, password=password, access_level=role)

    run_db = SqliteDatabase(str(run_path), pragmas={"foreign_keys": 1})
    with run_db.bind_ctx(RUN_MODELS), run_db.connection_context():
        run_db.create_tables(RUN_MODELS)
        application_id, user_version = run_schema_markers()
        run_db.execute_sql(f"PRAGMA application_id={application_id}")
        run_db.execute_sql(f"PRAGMA user_version={user_version}")


def add_capture_config(
    settings: Path, device: dict, host: str, channels: int,
    verify_analysis: bool, verify_overlap: bool,
) -> CaptureConfigs:
    columns = [1, 0] if channels > 1 else [0]
    # These values belong to a disposable geometry fixture. No calibration or
    # sound-pressure measurement is being performed on the physical input.
    calibration = {"version": 1, "channels": [
        {"channel_index": n, "trusted": n in columns, "channel_calibration_revision": int(n in columns),
         "correction_db": (94.0 if verify_analysis else 0.0) if n in columns else None}
        for n in range(channels)
    ]}
    db = SqliteDatabase(str(settings), pragmas={"foreign_keys": 1})
    with db.bind_ctx(CONFIG_MODELS), db.connection_context(), db.atomic():
        hardware = ManagedAudioInputTable.create(
            alias=f"隔离董源 {host}", hardware_revision=1, calibration_revision=1,
            descriptor_device_name=device["name"], descriptor_hostapi_name=HOST_NAMES[host],
            descriptor_sample_rate_hz=RATE_HZ, descriptor_input_channels=channels,
            calibration_json=json.dumps(calibration, separators=(",", ":")),
        )
        ids = []
        configurations = [("完整录音", 1.0, columns), ("停止录音", 8.0, columns)]
        if verify_overlap:
            assert channels >= 2, "重叠验收需要两条可反序核对的物理输入通道"
            configurations.extend([
                ("重叠录音 A", OVERLAP_SECONDS[0], [1, 0]),
                ("重叠录音 B", OVERLAP_SECONDS[1], [0, 1]),
            ])
        for name, duration, selected in configurations:
            config = TestConfigTable.create(
                config_name=f"隔离董源 {host} {name}", input_hardware_device_id=hardware.hardware_id,
                input_device_name=device["name"], input_device_hostapi=HOST_NAMES[host],
                input_device_samplerate=RATE_HZ, selected_channels=json.dumps(selected),
                record_duration=duration, analysis_duration=0.5, analysis_window_offset_ms=100,
            )
            for column in selected:
                ChannelConfigTable.create(config=config, channel_index=column,
                    spl_average_upper_enabled=verify_analysis and name == "完整录音", spl_average_upper_limit=150.0)
            ids.append(str(config.config_id))
        return CaptureConfigs(str(hardware.hardware_id), ids[0], ids[1], (ids[2], ids[3]) if verify_overlap else None)


def status_for_run(snapshot: dict, run_id: str) -> dict | None:
    # Single recording mode provides the focused run. With overlapping runs
    # the focused run can change while both runs are still observable.
    if snapshot.get("run_id") == run_id:
        return snapshot
    runs = snapshot.get("runs", [])
    assert isinstance(runs, list), snapshot
    matches = [run for run in runs if run.get("run_id") == run_id]
    assert len(matches) <= 1, (run_id, matches)
    return matches[0] if matches else None


def poll_status(rpc: Rpc, run_id: str, condition, timeout: float = 14.0) -> dict:
    deadline = perf_counter() + timeout
    status = None
    while perf_counter() < deadline:
        status = status_for_run(rpc.call("develop.capture_status"), run_id)
        if status and (condition(status) or status["phase"] in {"failed", "commit_pending", "canceled"}):
            return status
        sleep(0.03)
    raise TimeoutError(f"录音 {run_id} 未在 {timeout} 秒内达到预期。最近状态：{status}")


def exact_count(value: int | str) -> int:
    # Absolute frame numbers and source generations are accepted without
    # conversion through a floating-point type.
    if type(value) is int and value >= 0:
        return value
    if isinstance(value, str) and value.isascii() and value.isdecimal() and (value == "0" or value[0] != "0"):
        return int(value)
    raise AssertionError(f"录音计数不是精确非负整数：{value!r}")


def source_span(status: dict, frame_origin: str) -> tuple[int, int]:
    assert status["frame_origin"] == frame_origin, status

    start = exact_count(status["source_start_frame"])
    generation = exact_count(status["source_generation"])
    assert generation > 0, status

    return start, generation


def run_status(rpc: Rpc, config: str, barcode: str) -> dict:
    return rpc.call("develop.capture_start", {
        "config_id": config, "workorder": {"barcode": barcode, "product_model": "隔离声卡校验"},
    })


def validate_saved(
    base: Path, run_path: Path, status: dict, *, config_id: str, frames: int,
    columns: list[int], frame_origin: str, trigger_source: str = "MANUAL",
) -> dict:
    assert status["phase"] == "saved" and status["durable_frames"] == frames, status
    assert status["target_frames"] == frames, status
    assert status["native_accepted_frames"] >= frames and status["volatile_recovery_blocks"] == 0, status
    start, generation = source_span(status, frame_origin)
    with closing(sqlite3.connect(run_path)) as db:
        db.row_factory = sqlite3.Row
        run = db.execute("SELECT * FROM run WHERE run_id=?", (status["run_id"],)).fetchone()
        assert run is not None and str(run["config_id"]) == config_id, status
        assert run["trigger_source"] == trigger_source
        if trigger_source not in {"MANUAL", "SCANNER"}:
            assert (run["state"], run["causal_revision"], run["judgment"]) == ("ACTIVE", 0, None)
            assert db.execute("SELECT count(*) FROM analysis_attempt WHERE run_id=?", (status["run_id"],)).fetchone()[0] == 0
        audio = db.execute("SELECT * FROM audio WHERE run_id=?", (status["run_id"],)).fetchone()
        duration_ms = (frames * 1000 + RATE_HZ - 1) // RATE_HZ
        assert audio is not None and audio["audio_id"] == status["audio_id"], status
        assert (audio["container_format"], audio["sample_rate_hz"], audio["frame_count"], audio["duration_ms"]) == (
            "WAV_PCM", RATE_HZ, frames, duration_ms,
        )
        assert audio["channel_count"] == len(columns)
        path = Path(audio["final_path"])
        assert path.parent.samefile(base / "data" / "run_audio")
        assert path.samefile(status["path"])
        assert audio["byte_size"] == path.stat().st_size
        snapshot = json.loads(run["config_snapshot_json"])
        assert snapshot["schema"] == "analysis-input/v1"
        assert snapshot["channel_mapping"]["channel_order"] == columns
        if trigger_source == "SCANNER":
            assert snapshot["workorder"]["scanner_ingress"]["schema"] == "develop-scanner-ingress/v1"
        elif trigger_source == "MANUAL":
            assert snapshot["workorder"]["manual_ingress"]["schema"] == "develop-manual-ingress/v1"
        artifacts = json.loads(run["hardware_snapshot_json"])["capture_artifacts"]
        assert artifacts["run_id"] == status["run_id"] and artifacts["audio_id"] == audio["audio_id"]
        assert artifacts["source_channels"] == columns
        assert (artifacts["expected_frames"], artifacts["sample_rate"], artifacts["channels"]) == (frames, RATE_HZ, len(columns))
        assert (artifacts["container"], artifacts["sample_format"], artifacts["header_bytes"]) == ("RIFF", "PCM_S16LE", 44)
        assert audio["byte_size"] == 44 + frames * len(columns) * 2
        assert path.samefile(artifacts["logical_wav_path"]) and Path(artifacts["journal_guid_path"]).is_file()
        durable_generation = exact_count(artifacts["source_generation"])
        assert durable_generation == generation, artifacts
    with wave.open(str(path), "rb") as wav:
        assert wav.getparams()[:4] == (len(columns), 2, RATE_HZ, frames)
        assert wav.getcomptype() == "NONE"
        pcm = wav.readframes(frames)
        assert len(pcm) == frames * len(columns) * 2 and wav.readframes(1) == b""
        digest = hashlib.sha256(pcm).hexdigest()
    return {
        "run_id": status["run_id"], "config_id": config_id, "audio_id": audio["audio_id"],
        "frame_origin": frame_origin, "source_start_frame": str(start), "source_generation": str(durable_generation),
        "sample_rate_hz": RATE_HZ, "frames": frames, "channels": columns, "path": str(path), "pcm16_sha256": digest,
    }


def validate_stopped(base: Path, run_path: Path, status: dict, *, channels: int) -> int:
    assert status["phase"] == "canceled" and 0 < status["durable_frames"] < status["target_frames"], status
    with closing(sqlite3.connect(run_path)) as db:
        assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        row = db.execute("SELECT state, terminal_code FROM run WHERE run_id=?", (status["run_id"],)).fetchone()
        assert row == ("CANCELED", "MANUAL_STOP"), row
        assert db.execute("SELECT count(*) FROM audio WHERE run_id=?", (status["run_id"],)).fetchone()[0] == 0
    path = Path(status["path"])
    assert path.resolve().parent == (base / "data" / "run_audio").resolve()
    with wave.open(str(path), "rb") as wav:
        assert wav.getparams()[:4] == (channels, 2, RATE_HZ, status["durable_frames"])
    return status["durable_frames"]


def wait_analysis(rpc: Rpc, request: dict, timeout: float = 45.0) -> dict:
    deadline = perf_counter() + timeout
    analysis = None
    while perf_counter() < deadline:
        analysis = rpc.call("develop.analysis_status", request)
        if all(analysis.get(key) == value for key, value in request.items()) and analysis["phase"] not in {
            "verifying", "queued", "running", "saving", "commit_pending"
        }:
            return analysis
        sleep(0.07)
    raise TimeoutError(f"录音后分析未在 {timeout} 秒内结束。最近状态：{analysis}")


def verify_completed_analysis(rpc: Rpc, root: Path, run_path: Path, recording: dict, *, automatic: bool = False) -> dict:
    wav = Path(recording["path"])
    before = hashlib.sha256(wav.read_bytes()).hexdigest()
    with closing(sqlite3.connect(run_path)) as db:
        audio, = db.execute("SELECT audio_id FROM audio WHERE run_id=?", (recording["run_id"],)).fetchone()
    request = {"run_id": recording["run_id"], "audio_id": audio}
    if not automatic:
        started = rpc.call("develop.analysis_start", request)
        assert rpc.call("develop.analysis_start", request)["attempt_id"] == started["attempt_id"]
    analysis = wait_analysis(rpc, request)
    assert analysis["phase"] == "succeeded" and analysis["judgment"] == "PASS", analysis
    attempt_id = analysis["attempt_id"]
    if not automatic:
        assert attempt_id == started["attempt_id"]
    with closing(sqlite3.connect(run_path)) as db:
        db.row_factory = sqlite3.Row
        facts = db.execute("SELECT state, causal_revision, judgment, judgment_source FROM run WHERE run_id=?", (recording["run_id"],)).fetchone()
        assert tuple(facts) == ("SUCCEEDED", 2, "PASS", "AUTOMATIC"), dict(facts)
        attempts = db.execute("SELECT attempt_id, attempt_kind, state, judgment, result_payload_json, audio_id FROM analysis_attempt WHERE run_id=?", (recording["run_id"],)).fetchall()
        assert len(attempts) == 1
        stored = attempts[0]
        assert (stored["attempt_id"], stored["attempt_kind"], stored["state"], stored["judgment"], stored["audio_id"]) == (
            attempt_id, "INITIAL", "SUCCEEDED", "PASS", audio)
        reference = json.loads(stored["result_payload_json"])
        assert db.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
    artifact = root / "data" / "run_results" / reference["artifact_file"]
    compressed = artifact.read_bytes()
    raw = zlib.decompress(compressed)
    assert (reference["compressed_bytes"], reference["uncompressed_bytes"]) == (len(compressed), len(raw))
    assert hashlib.sha256(raw).hexdigest() == reference["sha256"]
    stored = json.loads(raw)
    assert stored["judgment"] == "PASS" and stored["result"]["summary_payload"]["overall_status"] == "pass"
    assert set(stored["result"]["chart_payload"]) == {"0", "1"}
    readback = rpc.call("runs.historical_dashboard", {"run_id":recording["run_id"], "config_id":recording["config_id"],
        "expected":{"causal_revision":"2", "manual_judgment_revision":None, "latest_successful_attempt_id":attempt_id}})
    assert readback["charts_state"] == "saved" and readback["review"]["chart_payload"] == stored["result"]["chart_payload"]
    assert hashlib.sha256(wav.read_bytes()).hexdigest() == before
    return {"attempt_id": attempt_id, "result_sha256": reference["sha256"], "fixture_judgment": "PASS", "automatic": automatic}


def verify_checkpoint_identity(rpc: Rpc, saved: dict) -> None:
    observed = rpc.call("runs.capture_recovery", {"run_id": saved["run_id"]})
    assert observed["run_id"] == saved["run_id"] and observed["audio_id"] == saved["audio_id"], observed
    assert observed["audio_registration"] == "matching_metadata" and observed["recording_sealed"], observed
    assert str(exact_count(observed["source_generation"])) == saved["source_generation"], observed
    assert observed["source_channels"] == saved["channels"], observed
    prefix = observed["verified_prefix"]
    start = exact_count(saved["source_start_frame"])
    assert exact_count(prefix["start_frame"]) == start, observed
    assert exact_count(prefix["end_frame_exclusive"]) == start + saved["frames"], observed
    assert exact_count(prefix["frames"]) == saved["frames"], observed
    assert prefix["pcm16_sha256"] == saved["pcm16_sha256"], observed


def pcm16_lane(data: bytes, channels: int, lane: int) -> bytes:
    stride = 2 * channels
    assert len(data) % stride == 0 and 0 <= lane < channels
    lane_start = 2 * lane
    output = bytearray(len(data) // channels)
    output[0::2] = data[lane_start::stride]
    output[1::2] = data[lane_start + 1::stride]
    return bytes(output)


def compare_overlap(first: dict, second: dict) -> dict:
    first_start = exact_count(first["source_start_frame"])
    second_start = exact_count(second["source_start_frame"])
    generation = exact_count(first["source_generation"])
    assert generation > 0 and generation == exact_count(second["source_generation"]), (first, second)
    assert first["config_id"] != second["config_id"], (first, second)
    assert first["run_id"] != second["run_id"] and first["audio_id"] != second["audio_id"], (first, second)
    assert not Path(first["path"]).samefile(second["path"]), (first, second)
    assert second_start > first_start, (first, second)
    start = max(first_start, second_start)
    end = min(first_start + first["frames"], second_start + second["frames"])
    assert end > start, ("两条录音没有正重叠", first, second)

    shared = sorted(set(first["channels"]) & set(second["channels"]))
    assert shared, (first, second)
    lanes = [(column, first["channels"].index(column), second["channels"].index(column)) for column in shared]
    digests = {column: hashlib.sha256() for column in shared}
    has_nonzero_sample = False
    with wave.open(first["path"], "rb") as left, wave.open(second["path"], "rb") as right:
        left.setpos(start - first_start)
        right.setpos(start - second_start)
        for offset in range(start, end, 4096):
            frames = min(4096, end - offset)
            left_data = left.readframes(frames)
            right_data = right.readframes(frames)
            assert len(left_data) == frames * left.getnchannels() * 2
            assert len(right_data) == frames * right.getnchannels() * 2
            for column, lidx, ridx in lanes:
                original = pcm16_lane(left_data, left.getnchannels(), lidx)
                compared = pcm16_lane(right_data, right.getnchannels(), ridx)
                assert original == compared, (
                    f"重叠 PCM16 不一致：物理通道 {column}，绝对源帧块 {offset}–{offset + frames}",
                    first["run_id"], second["run_id"],
                )
                digests[column].update(original)
                has_nonzero_sample |= any(original)

    return {
        "source_generation": str(generation), "start_frame": str(start),
        "end_frame_exclusive": str(end), "frames": end - start,
        "shared_physical_channels": shared,
        "pcm16_sha256_by_physical_channel": {str(channel): digest.hexdigest() for channel, digest in digests.items()},
        "has_nonzero_sample": has_nonzero_sample,
    }


def verify_overlap(rpc: Rpc, root: Path, run_path: Path, configs: tuple[str, str]) -> dict:
    first = run_status(rpc, configs[0], "OVERLAP-WASAPI-A")
    first_id = first["run_id"]
    active = poll_status(rpc, first_id, lambda value: value["phase"] == "capturing"
                         and value.get("received_frames", 0) >= RATE_HZ // 8)
    assert active["phase"] == "capturing", active
    second = run_status(rpc, configs[1], "OVERLAP-WASAPI-B")
    second_id = second["run_id"]
    assert first_id != second_id, (first, second)
    expected_lanes = ([1, 0], [0, 1])
    previews = {}
    deadline = perf_counter() + 2.5
    while len(previews) < len(configs) and perf_counter() < deadline:
        for run_id, config_id, lanes in zip((first_id, second_id), configs, expected_lanes, strict=True):
            if run_id in previews:
                continue
            view = rpc.call("develop.live_preview", {"run_id": run_id})
            assert (view["run_id"], view["config_id"], view["phase"]) == (run_id, config_id, "capturing"), view
            snapshot = view["snapshot"]
            if snapshot is None:
                continue
            assert view["measurement"] == "provisional_preview" and not view["audio_stale"], view
            assert exact_count(view["revision"]) > 0 and snapshot["sample_rate"] == RATE_HZ, view
            assert [channel["source_channel"] for channel in snapshot["channels"]] == lanes, view
            for channel in snapshot["channels"]:
                envelope = channel["waveform"]
                assert 1 <= len(envelope) <= 160, channel
                assert all(isfinite(point["time_sec"]) and point["time_sec"] >= 0
                           and isfinite(point["min"]) and isfinite(point["max"])
                           and point["min"] <= point["max"] for point in envelope), channel
            previews[run_id] = {
                "revision": view["revision"], "source_generation": snapshot["source_generation"],
                "source_start_frame": snapshot["source_start_frame"], "start_frame": snapshot["start_frame"],
                "end_frame": snapshot["end_frame"], "physical_channels": lanes,
            }
        if len(previews) < len(configs):
            sleep(0.04)
    assert len(previews) == len(configs), previews
    terminals = [
        poll_status(rpc, run_id, lambda value: value["phase"] == "saved")
        for run_id in (first_id, second_id)
    ]
    recordings = [
        validate_saved(root, run_path, terminal, config_id=config_id, frames=frames,
                       columns=columns, frame_origin="resident_cursor")
        for terminal, config_id, frames, columns in zip(
            terminals, configs, (seconds * RATE_HZ for seconds in OVERLAP_SECONDS), expected_lanes, strict=True,
        )
    ]
    for each in recordings:
        verify_checkpoint_identity(rpc, each)
        run_id = each["run_id"]
        preview = previews[run_id]
        assert preview["source_generation"] == each["source_generation"], (preview, each)
        source_start = exact_count(each["source_start_frame"])
        assert source_start == exact_count(preview["source_start_frame"]), (preview, each)
        assert source_start <= exact_count(preview["start_frame"]) < exact_count(preview["end_frame"]) <= source_start + each["frames"]
        ended = rpc.call("develop.live_preview", {"run_id": run_id, "after": preview["revision"]})
        assert ended["phase"] == "ended" and ended["snapshot"] is None, ended
        analysis = wait_analysis(rpc, {"run_id": run_id, "audio_id": each["audio_id"]})
        assert analysis["phase"] == "no_result" and analysis["judgment"] is None, analysis
        each["analysis"] = {"attempt_id": analysis["attempt_id"], "phase": analysis["phase"]}
    with closing(sqlite3.connect(run_path)) as db:
        assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert db.execute("PRAGMA foreign_key_check").fetchall() == []
    return {"runs": recordings, "shared_pcm": compare_overlap(*recordings), "previews": previews}


def verify_interruption(
    executable: Path, settings: Path, root: Path, config: str, host: str, frame_origin: str,
) -> dict:
    # Deliberately interrupt only the test sidecar after recording a durable
    # checkpoint. All files and the device binding are inside this fixture.
    if not root.name.startswith("jingchen-develop-dongyuan-") or settings.parent != root:
        raise ValueError("interruption test requires the isolated fixture")
    recording = Rpc(executable, settings, root, root / f"interrupted-{host}-stderr.txt")
    try:
        recording.login(admin=False)
        started = run_status(recording, config, f"INTERRUPT-{host}")
        checkpoint = poll_status(recording, started["run_id"], lambda value: value.get("durable_frames", 0) >= 4096)
        assert checkpoint["phase"] == "capturing", checkpoint
        source_start, source_generation = source_span(checkpoint, frame_origin)
        recording.process.kill()
        recording.process.wait(timeout=8)
        assert recording.process.returncode != 0
    finally:
        if recording.process.poll() is None:
            recording.close_safely()
        elif recording.process.stdin:
            recording.process.stdin.close()

    reopened = Rpc(executable, settings, root, root / f"reopened-{host}-stderr.txt")
    try:
        reopened.login(admin=False)
        recovered = reopened.call("runs.capture_recovery", {"run_id": started["run_id"]})
        assert recovered["run_state"] == "ACTIVE" and not recovered["recording_sealed"], recovered
        assert recovered["audio_registration"] == "absent" and not recovered["business_completion_proved"], recovered
        verified = recovered["verified_prefix"]
        frames = int(verified["frames"])
        assert checkpoint["durable_frames"] <= frames < checkpoint["target_frames"], (checkpoint, recovered)
        assert (verified["start_frame"], verified["end_frame_exclusive"]) == (str(source_start), str(source_start + frames))
        assert exact_count(recovered["source_generation"]) == source_generation, recovered
        path = Path(checkpoint["path"])
        assert path.resolve().parent == (root / "data" / "run_audio").resolve()
        with path.open("rb") as file:
            file.seek(44)
            samples = file.read(frames * recovered["channels"] * 2)
            assert len(samples) == frames * recovered["channels"] * 2
        assert hashlib.sha256(samples).hexdigest() == verified["pcm16_sha256"]
        original_digest = hashlib.sha256(path.read_bytes()).hexdigest()
        exported = reopened.call("runs.capture_export_recovery", {"run_id": started["run_id"]})
        assert exported["run_id"] == started["run_id"] and int(exported["frames"]) == frames, exported
        assert exported["pcm16_sha256"] == verified["pcm16_sha256"] and not exported["business_completion_proved"]
        copy = Path(exported["path"])
        assert copy.parent.samefile(root / "data" / "run_audio" / "recovered")
        with wave.open(str(copy), "rb") as wav:
            assert wav.getparams()[:4] == (recovered["channels"], 2, recovered["sample_rate"], frames)
            assert wav.readframes(frames) == samples
        assert hashlib.sha256(path.read_bytes()).hexdigest() == original_digest
        return {"run_id": started["run_id"], "frames": frames, "pcm16_sha256": verified["pcm16_sha256"],
                "frame_origin": frame_origin, "source_start_frame": str(source_start),
                "source_generation": str(exact_count(recovered["source_generation"])), "recovered_copy": str(copy)}
    finally:
        reopened.close_safely()


def verify_volatile_eof(executable: Path, settings: Path, root: Path, run_path: Path, config: str) -> dict:
    audio = root / "data" / "run_audio"
    obstruction = audio / "volatile"
    displaced = audio / "volatile-test-obstruction"
    with obstruction.open("xb") as marker:
        marker.write(b"Isolated failure injection")
    rpc = Rpc(executable, settings, root, root / "volatile-eof-stderr.txt")
    try:
        rpc.login(admin=False)
        with closing(sqlite3.connect(run_path)) as database_lock:
            # WAL/header reads can still prepare a resident window. Deny the
            # writer's run acceptance while CPAL continues handing it samples.
            database_lock.execute("BEGIN IMMEDIATE")
            started = run_status(rpc, config, "VERIFY-VOLATILE-EOF")
            deadline = perf_counter() + 8
            terminal = None
            while perf_counter() < deadline:
                terminal = status_for_run(rpc.call("develop.capture_status"), started["run_id"])
                if terminal and terminal["phase"] == "failed" and terminal["volatile_recovery_error"]:
                    break
                sleep(0.02)
            assert terminal and terminal["phase"] == "failed" and terminal["volatile_recovery_blocks"] > 0, terminal
            assert terminal["code"] == "CAPTURE_STORE_DATABASE" and terminal["durable_frames"] == 0, terminal
        rpc.process.stdin.close()
        sleep(0.2)
        assert rpc.process.poll() is None, "后端在诊断副本尚无法保存时退出"
        obstruction.rename(displaced)
        assert rpc.process.wait(timeout=12) == 0
    finally:
        if obstruction.is_file():
            obstruction.rename(displaced)
        if rpc.process.poll() is None:
            if not rpc.process.stdin.closed:
                rpc.process.stdin.close()
            assert rpc.process.wait(timeout=12) == 0

    copies = list(obstruction.glob("*.JCR"))
    assert len(copies) == 1, copies
    evidence = copies[0].read_bytes()
    magic, metadata_bytes, sample_count = struct.unpack("<8sIQ", evidence[:20])
    assert magic == b"JCDVOL01" and evidence[-8:] == b"JCVEND01"
    assert len(evidence) == 20 + metadata_bytes + sample_count * 4 + 40
    digest = hashlib.sha256(evidence[:-40]).digest()
    assert digest == evidence[-40:-8]
    metadata = json.loads(evidence[20:20 + metadata_bytes])
    assert metadata["run_id"] == started["run_id"] and metadata["diagnostic_only"] is True
    start, generation = source_span(terminal, "resident_cursor")
    assert metadata["window_start_frame"] == start and metadata["declared_source_generation"] == generation
    assert metadata["durable_wav_frames"] == 0 and metadata["projected"] and sample_count > 0
    channels = len(metadata["projected_physical_columns"])
    cursor = start
    for block in metadata["projected"]:
        assert block["absolute_start_frame"] == cursor and block["source_generation"] == generation
        assert block["sample_count"] % channels == 0
        cursor += block["sample_count"] // channels
    return {"run_id": started["run_id"], "projected_frames": cursor - start,
            "path": str(copies[0]), "content_sha256": digest.hex()}


def main() -> None:
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("--backend", type=Path, default=ROOT / "rust-backend" / "target" / "debug" / "jingchen-backend.exe")
    parser.add_argument("--host", choices=HOST_NAMES, action="append", required=True)
    parser.add_argument("--verify-interruption", action="store_true")
    parser.add_argument("--verify-analysis", action="store_true")
    parser.add_argument("--verify-overlap", action="store_true", help="验证董源 WASAPI 同源双配置重叠录音")
    parser.add_argument("--verify-scan", action="store_true", help="验证扫码录音、扫描标识去重及声学分析")
    parser.add_argument("--verify-volatile-eof", action="store_true", help="验证 SQLite 写入受阻后的断连保全")
    args = parser.parse_args()
    if args.verify_overlap and "Wasapi" not in args.host:
        parser.error("--verify-overlap 需要 --host Wasapi")
    if args.verify_volatile_eof and "Wasapi" not in args.host:
        parser.error("--verify-volatile-eof 需要 --host Wasapi")
    if os.name != "nt":
        raise RuntimeError("董源 CPAL 验收需在 Windows 上执行")
    root = Path(tempfile.mkdtemp(prefix="jingchen-develop-dongyuan-")).resolve()
    print(f"隔离声卡测试目录 {root}", flush=True)
    settings = root / "fixture-settings.db"
    run_path = root / "data" / "run_v2.db"
    run_path.parent.mkdir()
    create_stores(settings, run_path)
    executable = args.backend.resolve(strict=True)
    rpc = Rpc(executable, settings, root, root / "backend-stderr.txt")
    results = {}
    partial_configs = {}
    try:
        assert rpc.call("system.status")["database"]["schema"] == "develop"
        assert rpc.call("system.status")["capabilities"]["develop_manual_recording"]
        for host in args.host:
            rpc.login(admin=True)
            candidates = [device for device in rpc.call("devices.enumerate", {"host": host})
                          if any(term in device["name"].casefold() for term in ("dongyuan", "董源"))]
            assert len(candidates) == 1, f"{host} 需要唯一董源输入，检测到 {len(candidates)} 项"
            device = candidates[0]
            matching = [fmt["channels"] for fmt in device["formats"]
                        if fmt["min_sample_rate"] <= RATE_HZ <= fmt["max_sample_rate"] and fmt["channels"] <= 508]
            assert matching, f"{host} 董源没有 {RATE_HZ} Hz 受支持的输入格式"
            channels = max(matching)
            configs = add_capture_config(settings, device, host, channels, args.verify_analysis,
                                         args.verify_overlap and host == "Wasapi")
            frame_origin = "resident_cursor"
            partial_configs[host] = (configs.partial, frame_origin)
            binding = rpc.call("devices.bind_native_input", {"hardware_id": configs.hardware_id, "expected_hardware_revision": "1",
                "expected_binding_revision": None, "host": host, "device_id": device["id"]})
            assert binding["state"] == "bound" and binding["binding_revision"] == "1", binding
            if args.verify_scan:
                assert rpc.call("system.status")["capabilities"]["develop_scan_trigger"]
                scan = rpc.call("config.scan_status", {"config_id": configs.full})
                rpc.call("config.update_scan", {"config_id": configs.full, "revision": scan["revision"], "enabled": True})
            rpc.login(admin=False)
            started_at = perf_counter()
            started = run_status(rpc, configs.full, f"VERIFY-{host}")
            terminal = poll_status(rpc, started["run_id"], lambda value: value["phase"] == "saved")
            result = validate_saved(root, run_path, terminal, config_id=configs.full, frames=RATE_HZ,
                                    columns=[1, 0] if channels > 1 else [0], frame_origin=frame_origin)
            result["request_to_saved_seconds"] = round(perf_counter() - started_at, 3)
            if args.verify_analysis:
                result["analysis"] = verify_completed_analysis(rpc, root, run_path, result, automatic=True)
            if args.verify_scan:
                request = {"config_id": configs.full, "config_generation": None, "scan_id": str(uuid4()),
                           "workorder": {"sn": f"SCAN-VERIFY-{host}"}}
                scanned = rpc.call("develop.capture_scan", request)
                scanned = poll_status(rpc, scanned["run_id"], lambda value: value["phase"] == "saved")
                result["scanner"] = validate_saved(root, run_path, scanned, config_id=configs.full, frames=RATE_HZ,
                    columns=[1, 0] if channels > 1 else [0], frame_origin="scanner_resident_cursor", trigger_source="SCANNER")
                rpc.call("develop.capture_scan", request, error="SCAN_DUPLICATE")
                rpc.call("develop.capture_scan", {**request, "workorder": {"sn": "OTHER-SN"}}, error="SCAN_ID_CONFLICT")
                with closing(sqlite3.connect(run_path)) as connection:
                    snapshot, = connection.execute("SELECT config_snapshot_json FROM run WHERE run_id=?", (scanned["run_id"],)).fetchone()
                    assert json.loads(snapshot)["workorder"]["sn"] == request["workorder"]["sn"]
                    assert connection.execute("SELECT count(*) FROM run WHERE trigger_source='SCANNER' AND config_id=?",
                                              (int(configs.full),)).fetchone() == (1,)
                if args.verify_analysis:
                    result["scanner"]["analysis"] = verify_completed_analysis(rpc, root, run_path, scanned, automatic=True)
            started = run_status(rpc, configs.partial, f"STOP-{host}")
            active = poll_status(rpc, started["run_id"], lambda value: value.get("durable_frames", 0) >= 1024)
            assert active["phase"] == "capturing", active
            rpc.call("develop.capture_stop", {"run_id": started["run_id"]})
            terminal = poll_status(rpc, started["run_id"], lambda value: value["phase"] == "canceled")
            source_span(terminal, frame_origin)
            result["stopped_durable_frames"] = validate_stopped(root, run_path, terminal,
                                                              channels=2 if channels > 1 else 1)
            if configs.overlap is not None:
                result["overlap"] = verify_overlap(rpc, root, run_path, configs.overlap)
            results[host] = result
            print(json.dumps({host: result}, ensure_ascii=False), flush=True)
    finally:
        rpc.close_safely()
    if args.verify_interruption:
        for host, (config, frame_origin) in partial_configs.items():
            results[host]["interruption_recovery"] = verify_interruption(executable, settings, root, config, host, frame_origin)
            print(json.dumps({host: results[host]["interruption_recovery"]}, ensure_ascii=False), flush=True)
    if args.verify_volatile_eof:
        results["Wasapi"]["volatile_eof"] = verify_volatile_eof(executable, settings, root, run_path, partial_configs["Wasapi"][0])
        print(json.dumps({"Wasapi": results["Wasapi"]["volatile_eof"]}, ensure_ascii=False), flush=True)
    (root / "verification.json").write_text(json.dumps(results, ensure_ascii=False, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
