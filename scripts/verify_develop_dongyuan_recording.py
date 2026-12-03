"""Run the develop CPAL recording path against an isolated real-model database."""

from argparse import ArgumentParser
from contextlib import closing
from dataclasses import dataclass
import hashlib
import json
from math import isfinite
import os
from pathlib import Path
import re
import sqlite3
import struct
import sys
import tempfile
from time import perf_counter, sleep
from typing import BinaryIO, Iterator
from uuid import uuid4
import zlib

ROOT = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(ROOT / "desktop" / "tests"), str(ROOT / "scripts")]

from fixture_schema import CONFIG_TABLES, create_run_tables, create_settings_tables, get_mac_address, insert_row
from verify_dongyuan_manual_recording import PASSWORD, Rpc

RATE_HZ = 48_000
OVERLAP_SECONDS = (8, 4)
HOST_NAMES = {"Wasapi": "Windows WASAPI", "Asio": "ASIO"}
UUID4_RE = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\Z")
READABLE_RUN_ID_RE = re.compile(r"^([A-Za-z0-9][A-Za-z0-9_-]{0,47})_(\d{8})_(\d{6})_([A-Z0-9]{6})\Z")


def is_uuid4(value: object) -> bool:
    return isinstance(value, str) and bool(UUID4_RE.match(value))


def is_develop_run_id(value: object) -> bool:
    if not isinstance(value, str) or not (23 <= len(value) <= 71) or not value.isascii():
        return False
    if is_uuid4(value):
        return True
    match = READABLE_RUN_ID_RE.match(value)
    if not match:
        return False
    _, ymd, hms, _ = match.groups()
    year, month, day = int(ymd[0:4]), int(ymd[4:6]), int(ymd[6:8])
    hour, minute, second = int(hms[0:2]), int(hms[2:4]), int(hms[4:6])
    if year < 1970 or not (1 <= month <= 12):
        return False
    leap = (year % 4 == 0 and year % 100 != 0) or (year % 400 == 0)
    max_day = (31, 29 if leap else 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31)[month - 1]
    if not (1 <= day <= max_day):
        return False
    return 0 <= hour <= 23 and 0 <= minute <= 59 and 0 <= second <= 60


@dataclass(frozen=True)
class CaptureConfigs:
    hardware_id: str
    full: str
    partial: str
    overlap: tuple[str, str] | None


def create_stores(settings: Path, run_path: Path) -> None:
    configuration = sqlite3.connect(str(settings))
    try:
        configuration.execute("PRAGMA foreign_keys=ON")
        create_settings_tables(configuration, CONFIG_TABLES)
        with configuration:
            mac = get_mac_address()
            for name, role in (("fixture_admin", "Admin"), ("fixture_operator", "Operator")):
                password = hashlib.sha1((mac + name + PASSWORD).encode()).hexdigest()
                insert_row(configuration, "users_table", user_name=name, password=password, access_level=role)
    finally:
        configuration.close()

    run_db = sqlite3.connect(str(run_path))
    try:
        run_db.execute("PRAGMA foreign_keys=ON")
        with run_db:
            create_run_tables(run_db)
    finally:
        run_db.close()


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
    db = sqlite3.connect(str(settings))
    try:
        db.execute("PRAGMA foreign_keys=ON")
        with db:
            hardware_id = insert_row(
                db, "managed_audio_input_table",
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
                config_id = insert_row(
                    db, "test_config_table",
                    config_name=f"隔离董源 {host} {name}", input_hardware_device_id=hardware_id,
                    input_device_name=device["name"], input_device_hostapi=HOST_NAMES[host],
                    input_device_samplerate=RATE_HZ, selected_channels=json.dumps(selected),
                    record_duration=duration, analysis_duration=0.5, analysis_window_offset_ms=100,
                )
                for column in selected:
                    insert_row(
                        db, "channel_config_table",
                        config_id=config_id, channel_index=column,
                        spl_average_upper_enabled=verify_analysis and name == "完整录音", spl_average_upper_limit=150.0,
                    )
                ids.append(str(config_id))
            return CaptureConfigs(str(hardware_id), ids[0], ids[1], (ids[2], ids[3]) if verify_overlap else None)
    finally:
        db.close()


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


@dataclass(frozen=True)
class CaptureEncoding:
    container_format: str
    header_bytes: int
    sample_bytes: int


PCM16 = CaptureEncoding("WAV_PCM", 44, 2)
FLOAT32 = CaptureEncoding("WAV_IEEE_FLOAT", 58, 4)


def artifact_encoding(artifacts: dict) -> CaptureEncoding:
    encoding = {"PCM_S16LE": PCM16, "IEEE_FLOAT32LE": FLOAT32, "FLOAT32": FLOAT32}.get(artifacts["sample_format"])
    assert encoding is not None and artifacts["container"] == "RIFF", artifacts
    assert artifacts["header_bytes"] == encoding.header_bytes, artifacts
    return encoding


def seek_to_wav_payload(
    file: BinaryIO, *, frames: int, channels: int, rate: int,
    expected_encoding: CaptureEncoding | None = None, trailer_bytes: int | None = None,
) -> CaptureEncoding:
    prefix = file.read(36)
    assert len(prefix) == 36 and prefix[:4] == b"RIFF" and prefix[8:16] == b"WAVEfmt ", "无效的原生 RIFF WAV 头"
    fmt_size, tag, count, hz, byte_rate, align, bits = struct.unpack_from("<IHHIIHH", prefix, 16)
    assert (tag, fmt_size, bits) in ((1, 16, 16), (3, 18, 32)), "不是 PCM16 或 IEEE Float32 WAV"
    encoding = PCM16 if tag == 1 else FLOAT32
    assert expected_encoding is None or expected_encoding == encoding, "WAV 编码与登记不一致"
    assert (count, hz, align, byte_rate) == (channels, rate, channels * encoding.sample_bytes, rate * align)
    if encoding == FLOAT32:
        assert file.read(14) == struct.pack("<H4sII", 0, b"fact", 4, frames), "Float32 WAV fact 帧数不符"
    data_bytes = frames * align
    assert file.read(8) == struct.pack("<4sI", b"data", data_bytes), "WAV data 长度不符"
    data_end = encoding.header_bytes + data_bytes
    file_size = file.seek(0, os.SEEK_END)
    assert struct.unpack_from("<I", prefix, 4)[0] + 8 == file_size >= data_end, "WAV 文件长度不符"
    actual_trailer = file_size - data_end
    assert trailer_bytes is None or trailer_bytes == actual_trailer, "WAV 校准尾块长度与登记不一致"
    if actual_trailer:
        file.seek(data_end)
        trailer = file.read(12)
        assert len(trailer) == 12 and trailer[:4] == b"LIST" and trailer[8:] == b"INFO", "WAV 校准尾块无效"
        size, = struct.unpack_from("<I", trailer, 4)
        assert size >= 4 and 8 + size + (size & 1) == actual_trailer, "WAV LIST 长度不符"
    file.seek(encoding.header_bytes)
    return encoding


def read_sample_bytes(file: BinaryIO, encoding: CaptureEncoding, count: int) -> bytes:
    data = file.read(count)
    assert len(data) == count, "WAV 样本不完整"
    if encoding == FLOAT32:
        assert all(isfinite(sample) for sample, in struct.iter_unpack("<f", data)), "Float32 WAV 包含非有限样本"
    return data


def payload_blocks(file: BinaryIO, encoding: CaptureEncoding, frames: int, channels: int) -> Iterator[bytes]:
    size = frames * channels * encoding.sample_bytes
    for offset in range(0, size, 65536):
        yield read_sample_bytes(file, encoding, min(65536, size - offset))


def validate_saved(
    base: Path, run_path: Path, status: dict, *, config_id: str, frames: int,
    columns: list[int], frame_origin: str, trigger_source: str = "MANUAL",
) -> dict:
    assert is_develop_run_id(status["run_id"]), status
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
        assert (audio["sample_rate_hz"], audio["frame_count"], audio["duration_ms"]) == (RATE_HZ, frames, duration_ms)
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
        encoding = artifact_encoding(artifacts)
        assert audio["container_format"] == encoding.container_format
        assert path.samefile(artifacts["logical_wav_path"]) and Path(artifacts["journal_guid_path"]).is_file()
        durable_generation = exact_count(artifacts["source_generation"])
        assert durable_generation == generation, artifacts
    digest = hashlib.sha256()
    with path.open("rb") as wav:
        seek_to_wav_payload(wav, frames=frames, channels=len(columns), rate=RATE_HZ, expected_encoding=encoding,
                            trailer_bytes=exact_count(artifacts.get("trailer_bytes", 0)))
        for block in payload_blocks(wav, encoding, frames, len(columns)):
            digest.update(block)
    return {
        "run_id": status["run_id"], "config_id": config_id, "audio_id": audio["audio_id"],
        "frame_origin": frame_origin, "source_start_frame": str(start), "source_generation": str(durable_generation),
        "sample_rate_hz": RATE_HZ, "frames": frames, "channels": columns, "path": str(path), "pcm16_sha256": digest.hexdigest(),
    }


def validate_stopped(base: Path, run_path: Path, status: dict, *, channels: int) -> int:
    assert is_develop_run_id(status["run_id"]), status
    frames = status["durable_frames"]
    assert status["phase"] == "canceled" and 0 < frames < status["target_frames"], status
    with closing(sqlite3.connect(run_path)) as db:
        assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        state, code, hardware = db.execute(
            "SELECT state, terminal_code, hardware_snapshot_json FROM run WHERE run_id=?", (status["run_id"],),
        ).fetchone()
        assert (state, code) == ("CANCELED", "MANUAL_STOP"), (state, code)
        assert db.execute("SELECT count(*) FROM audio WHERE run_id=?", (status["run_id"],)).fetchone()[0] == 0
    artifacts = json.loads(hardware)["capture_artifacts"]
    assert (artifacts["run_id"], artifacts["expected_frames"], artifacts["sample_rate"], artifacts["channels"]) == (
        status["run_id"], status["target_frames"], RATE_HZ, channels,
    ), artifacts
    path = Path(status["path"])
    assert path.resolve().parent == (base / "data" / "run_audio").resolve()
    assert path.samefile(artifacts["logical_wav_path"])
    encoding = artifact_encoding(artifacts)
    with path.open("rb") as wav:
        # The stopped prefix is finalized without the planned calibration trailer.
        seek_to_wav_payload(wav, frames=frames, channels=channels, rate=RATE_HZ, expected_encoding=encoding, trailer_bytes=0)
        for _ in payload_blocks(wav, encoding, frames, channels):
            pass
    return frames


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


def sample_lane(data: bytes, channels: int, lane: int, width: int) -> bytes:
    stride = width * channels
    assert len(data) % stride == 0 and 0 <= lane < channels
    lane_start = width * lane
    output = bytearray(len(data) // channels)
    for byte in range(width):
        output[byte::width] = data[lane_start + byte::stride]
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
    with open(first["path"], "rb") as left, open(second["path"], "rb") as right:
        left_channels, right_channels = len(first["channels"]), len(second["channels"])
        encoding = seek_to_wav_payload(left, frames=first["frames"], channels=left_channels, rate=first["sample_rate_hz"])
        seek_to_wav_payload(right, frames=second["frames"], channels=right_channels, rate=second["sample_rate_hz"],
                            expected_encoding=encoding)
        width = encoding.sample_bytes
        left.seek((start - first_start) * left_channels * width, os.SEEK_CUR)
        right.seek((start - second_start) * right_channels * width, os.SEEK_CUR)
        for offset in range(start, end, 4096):
            frames = min(4096, end - offset)
            left_data = read_sample_bytes(left, encoding, frames * left_channels * width)
            right_data = read_sample_bytes(right, encoding, frames * right_channels * width)
            for column, lidx, ridx in lanes:
                original = sample_lane(left_data, left_channels, lidx, width)
                compared = sample_lane(right_data, right_channels, ridx, width)
                assert original == compared, (
                    f"重叠 WAV 样本不一致：物理通道 {column}，绝对源帧块 {offset}–{offset + frames}",
                    first["run_id"], second["run_id"],
                )
                digests[column].update(original)
                if not has_nonzero_sample:
                    has_nonzero_sample = (any(value != 0.0 for value, in struct.iter_unpack("<f", original))
                                          if encoding == FLOAT32 else any(original))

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


def verify_recovered_wav(path: Path, copy: Path, artifacts: dict, frames: int, expected_sha256: str) -> None:
    encoding = artifact_encoding(artifacts)
    channels = artifacts["channels"]
    digest = hashlib.sha256()
    with path.open("rb") as original, copy.open("rb") as wav:
        # The interrupted header may be torn or ahead of the confirmed prefix.
        original.seek(encoding.header_bytes)
        seek_to_wav_payload(wav, frames=frames, channels=channels, rate=artifacts["sample_rate"],
                            expected_encoding=encoding, trailer_bytes=exact_count(artifacts.get("trailer_bytes", 0)))
        for source, restored in zip(payload_blocks(original, encoding, frames, channels),
                                    payload_blocks(wav, encoding, frames, channels), strict=True):
            assert restored == source, "恢复 WAV 样本与原文件前缀不一致"
            digest.update(source)
    assert digest.hexdigest() == expected_sha256, "恢复 WAV 前缀与日志摘要不一致"


def verify_interruption(
    executable: Path, settings: Path, root: Path, run_path: Path, config: str, host: str, frame_origin: str,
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
        with closing(sqlite3.connect(run_path)) as db:
            hardware, = db.execute("SELECT hardware_snapshot_json FROM run WHERE run_id=?", (started["run_id"],)).fetchone()
        artifacts = json.loads(hardware)["capture_artifacts"]
        assert (artifacts["run_id"], artifacts["audio_id"]) == (started["run_id"], recovered["audio_id"]), artifacts
        assert path.samefile(artifacts["logical_wav_path"])
        assert (artifacts["channels"], artifacts["sample_rate"], artifacts["expected_frames"]) == (
            recovered["channels"], recovered["sample_rate"], checkpoint["target_frames"],
        ), artifacts
        original_digest = hashlib.sha256(path.read_bytes()).hexdigest()
        exported = reopened.call("runs.capture_export_recovery", {"run_id": started["run_id"]})
        assert exported["run_id"] == started["run_id"] and int(exported["frames"]) == frames, exported
        assert exported["pcm16_sha256"] == verified["pcm16_sha256"] and not exported["business_completion_proved"]
        copy = Path(exported["path"])
        assert copy.parent.samefile(root / "data" / "run_audio" / "recovered")
        verify_recovered_wav(path, copy, artifacts, frames, verified["pcm16_sha256"])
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


def self_test() -> None:
    import unittest

    def chunk(tag, contents):
        return struct.pack("<4sI", tag, len(contents)) + contents

    def wav(tag, width, frames, trailer):
        payload = b"".join(frames)
        fmt = struct.pack("<HHIIHH", tag, 2, RATE_HZ, RATE_HZ * 2 * width, 2 * width, 8 * width)
        fact = b""
        if tag == 3:
            fmt += b"\0\0"
            fact = chunk(b"fact", struct.pack("<I", len(frames)))
        return chunk(b"RIFF", b"WAVE" + chunk(b"fmt ", fmt) + fact + chunk(b"data", payload) + trailer)

    class NativeWavTest(unittest.TestCase):
        def test_saved_stopped_and_overlap(self):
            for tag, width, sample_format, container, header, trailer in (
                (1, 2, "PCM_S16LE", "WAV_PCM", 44, b""),
                (3, 4, "IEEE_FLOAT32LE", "WAV_IEEE_FLOAT", 58, chunk(b"LIST", b"INFO")),
                (3, 4, "FLOAT32", "WAV_IEEE_FLOAT", 58, b""),
            ):
                with self.subTest(sample_format=sample_format), tempfile.TemporaryDirectory() as directory:
                    root = Path(directory)
                    audio_root = root / "data" / "run_audio"
                    audio_root.mkdir(parents=True)
                    db_path = audio_root.parent / "run_v2.db"
                    samples = [struct.pack("<f", value) for value in (3.25, -0.0, 0.0001, -2.5, 0.5, 2.0)] if tag == 3 else [
                        struct.pack("<h", value) for value in (32767, 0, 1, -32768, 500, 2000)]
                    left = [samples[i] + samples[i + 1] for i in (0, 2, 4)]
                    right = [samples[i + 1] + samples[i] for i in (2, 4)]
                    statuses = []
                    with closing(sqlite3.connect(db_path)) as db, db:
                        db.executescript("""
                            CREATE TABLE run (run_id TEXT, config_id INTEGER, trigger_source TEXT, state TEXT,
                                terminal_code TEXT, config_snapshot_json TEXT, hardware_snapshot_json TEXT);
                            CREATE TABLE audio (run_id TEXT, audio_id TEXT, container_format TEXT, sample_rate_hz INTEGER,
                                frame_count INTEGER, duration_ms INTEGER, channel_count INTEGER, final_path TEXT, byte_size INTEGER);
                        """)
                        run_ids = (
                            "RUN-0_20261203_083010_A3F9K0",
                            "c00d1400-7c99-42d6-8cf3-7ee579d9377e",
                            "NOSN_20261203_083012_A3F9K2",
                        )
                        for index, (block, columns, offset, stopped) in enumerate((
                            (left, [1, 0], 100, False), (right, [0, 1], 101, False), (left[:1], [1, 0], 100, True),
                        )):
                            run_id, audio_id = run_ids[index], f"audio-{index}"
                            path = audio_root / f"{index}.wav"
                            journal = path.with_suffix(".JCR")
                            journal.touch()
                            content = wav(tag, width, block, b"" if stopped else trailer)
                            path.write_bytes(content)
                            frames = len(block)
                            target = 3 if stopped else frames
                            artifacts = {"run_id":run_id, "audio_id":audio_id, "source_channels":columns,
                                         "container":"RIFF", "sample_format":sample_format, "header_bytes":header,
                                         "channels":2, "sample_rate":RATE_HZ, "expected_frames":target,
                                         "logical_wav_path":str(path), "journal_guid_path":str(journal),
                                         "source_generation":"7"}
                            if trailer:
                                artifacts["trailer_bytes"] = len(trailer)
                            snapshot = {"schema":"analysis-input/v1", "channel_mapping":{"channel_order":columns},
                                        "workorder":{"manual_ingress":{"schema":"develop-manual-ingress/v1"}}}
                            db.execute("INSERT INTO run VALUES (?,?,'MANUAL',?,?,?,?)", (
                                run_id, index, "CANCELED" if stopped else "SUCCEEDED", "MANUAL_STOP" if stopped else None,
                                json.dumps(snapshot), json.dumps({"capture_artifacts":artifacts})))
                            if not stopped:
                                db.execute("INSERT INTO audio VALUES (?,?,?,?,?,1,2,?,?)",
                                           (run_id, audio_id, container, RATE_HZ, frames, str(path), len(content)))
                            statuses.append({"run_id":run_id, "audio_id":audio_id, "path":str(path),
                                             "phase":"canceled" if stopped else "saved", "durable_frames":frames,
                                             "target_frames":target, "native_accepted_frames":frames,
                                             "volatile_recovery_blocks":0, "frame_origin":"resident_cursor",
                                             "source_start_frame":str(offset), "source_generation":"7"})
                    saved = [validate_saved(root, db_path, status, config_id=str(index), frames=status["durable_frames"],
                                            columns=columns, frame_origin="resident_cursor")
                             for index, (status, columns) in enumerate(zip(statuses[:2], ([1, 0], [0, 1]), strict=True))]
                    self.assertEqual(saved[0]["pcm16_sha256"], hashlib.sha256(b"".join(left)).hexdigest())
                    self.assertEqual(saved[1]["pcm16_sha256"], hashlib.sha256(b"".join(right)).hexdigest())
                    self.assertEqual(validate_stopped(root, db_path, statuses[2], channels=2), 1)
                    overlap = compare_overlap(*saved)
                    self.assertEqual(overlap["frames"], 2)
                    self.assertEqual(overlap["pcm16_sha256_by_physical_channel"], {
                        "0": hashlib.sha256(samples[3] + samples[5]).hexdigest(),
                        "1": hashlib.sha256(samples[2] + samples[4]).hexdigest(),
                    })
                    zero = struct.pack("<f", -0.0) if tag == 3 else b"\0\0"
                    for recording in saved:
                        Path(recording["path"]).write_bytes(wav(tag, width, [zero * 2] * recording["frames"], trailer))
                    self.assertFalse(compare_overlap(*saved)["has_nonzero_sample"])

        def test_recovered_copy_matches_authenticated_prefix_even_if_original_header_is_torn(self):
            for tag, width, name, header in ((1, 2, "PCM_S16LE", 44), (3, 4, "IEEE_FLOAT32LE", 58)):
                with self.subTest(sample_format=name), tempfile.TemporaryDirectory() as directory:
                    original = Path(directory) / "original.wav"
                    copy = Path(directory) / "copy.wav"
                    frames = [struct.pack("<ff", -0.0, 3.25)] if tag == 3 else [struct.pack("<hh", -32768, 32767)]
                    trailer = chunk(b"LIST", b"INFO")
                    artifacts = {"container":"RIFF", "sample_format":name, "header_bytes":header,
                                 "channels":2, "sample_rate":RATE_HZ, "trailer_bytes":len(trailer)}
                    original.write_bytes(b"?" * header + frames[0] + b"unconfirmed tail")
                    content = wav(tag, width, frames, trailer)
                    copy.write_bytes(content)
                    digest = hashlib.sha256(frames[0]).hexdigest()
                    verify_recovered_wav(original, copy, artifacts, 1, digest)
                    with self.assertRaises(AssertionError):
                        verify_recovered_wav(original, copy, artifacts, 1, "0" * 64)
                    damaged = bytearray(content)
                    damaged[header] ^= 1
                    copy.write_bytes(damaged)
                    with self.assertRaises(AssertionError):
                        verify_recovered_wav(original, copy, artifacts, 1, digest)

        def test_float_rejects_wrong_fact_nonfinite_samples_and_truncated_trailer(self):
            from io import BytesIO

            content = wav(3, 4, [struct.pack("<ff", 3.25, 0.0001)], chunk(b"LIST", b"INFO"))
            for offset, replacement, message in (
                (46, struct.pack("<I", 2), "fact"),
                (58, struct.pack("<f", float("nan")), "非有限"),
                (58, struct.pack("<f", float("inf")), "非有限"),
                (58, struct.pack("<f", float("-inf")), "非有限"),
                (70, struct.pack("<I", 12), "LIST"),
            ):
                with self.subTest(message=message, offset=offset), self.assertRaisesRegex(AssertionError, message):
                    data = BytesIO(content[:offset] + replacement + content[offset + len(replacement):])
                    encoding = seek_to_wav_payload(data, frames=1, channels=2, rate=RATE_HZ, trailer_bytes=12)
                    list(payload_blocks(data, encoding, 1, 2))

        def test_develop_run_id_dual_validation(self):
            self.assertTrue(is_develop_run_id("c00d1400-7c99-42d6-8cf3-7ee579d9377e"))
            self.assertTrue(is_develop_run_id("MD3726120204558_20261203_083015_A3F9K2"))
            self.assertTrue(is_develop_run_id("NOSN_20240229_235960_000000"))
            self.assertFalse(is_develop_run_id("NOSN_20260229_120000_A3F9K2"))
            self.assertFalse(is_develop_run_id("NOSN_20261203_240000_A3F9K2"))
            self.assertFalse(is_develop_run_id("NOSN_20261203_083015_a3f9k2"))
            self.assertFalse(is_develop_run_id("_BAD_20261203_083015_A3F9K2"))
            self.assertFalse(is_develop_run_id("A" * 49 + "_20261203_083015_A3F9K2"))

    suite = unittest.defaultTestLoader.loadTestsFromTestCase(NativeWavTest)
    if not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful():
        raise SystemExit(1)


def main() -> None:
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("--backend", type=Path, default=ROOT / "rust-backend" / "target" / "debug" / "jingchen-backend.exe")
    parser.add_argument("--host", choices=HOST_NAMES, action="append")
    parser.add_argument("--self-test", action="store_true", help="无需声卡，验证合成的 PCM16 和 Float32 录音")
    parser.add_argument("--verify-interruption", action="store_true")
    parser.add_argument("--verify-analysis", action="store_true")
    parser.add_argument("--verify-overlap", action="store_true", help="验证董源 WASAPI 同源双配置重叠录音")
    parser.add_argument("--verify-scan", action="store_true", help="验证扫码录音、扫描标识去重及声学分析")
    parser.add_argument("--verify-volatile-eof", action="store_true", help="验证 SQLite 写入受阻后的断连保全")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return
    if not args.host:
        parser.error("--host is required unless --self-test is used")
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
            results[host]["interruption_recovery"] = verify_interruption(executable, settings, root, run_path, config, host, frame_origin)
            print(json.dumps({host: results[host]["interruption_recovery"]}, ensure_ascii=False), flush=True)
    if args.verify_volatile_eof:
        results["Wasapi"]["volatile_eof"] = verify_volatile_eof(executable, settings, root, run_path, partial_configs["Wasapi"][0])
        print(json.dumps({"Wasapi": results["Wasapi"]["volatile_eof"]}, ensure_ascii=False), flush=True)
    (root / "verification.json").write_text(json.dumps(results, ensure_ascii=False, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
