"""Exercise the normal Windows manual capture RPC with the Dongyuan input.

This never uses an existing database or recording directory. It retains the
temporary artifacts and does not force a backend to exit during recovery.
"""

from __future__ import annotations

import argparse
from array import array
from contextlib import closing
from datetime import datetime, timedelta
import hashlib
import json
import math
import os
from pathlib import Path
from queue import Empty, Queue
import sqlite3
import struct
import subprocess
import sys
import tempfile
from threading import Thread
from time import perf_counter, sleep
from uuid import uuid4

ROOT = Path(__file__).resolve().parents[1]
BACKEND = ROOT / "rust-backend" / "target" / "debug" / "jingchen-backend.exe"
RATE = 48_000
INPUT_CHANNELS = 6
SELECTED_CHANNELS = [0, 5]
SECONDS = 3
EXPECTED_FRAMES = RATE * SECONDS
PASSWORD = "disposable-dongyuan-password"
CONFIG_NAME = "董源手动录音验收"
ACTIVE_PHASES = {"preparing", "starting", "capturing", "stopping", "finalizing"}


def create_database(path: Path) -> None:
    tests_dir = ROOT / "desktop" / "tests"
    if str(tests_dir) not in sys.path:
        sys.path.insert(0, str(tests_dir))
    from fixture_schema import LEGACY_TABLES, create_settings_tables, get_mac_address, insert_row

    db = sqlite3.connect(str(path))
    try:
        db.execute("PRAGMA foreign_keys=ON")
        create_settings_tables(db, LEGACY_TABLES)
        mac = get_mac_address()
        with db:
            for name, role in (("fixture_admin", "Admin"), ("fixture_operator", "Operator")):
                digest = hashlib.sha1((mac + name + PASSWORD).encode()).hexdigest()
                insert_row(db, "users_table", user_name=name, password=digest, access_level=role)
    finally:
        db.close()


class Rpc:
    def __init__(self, executable: Path, database: Path, base: Path, stderr: Path):
        env = dict(os.environ, APP_DB_PATH=str(database), JINGCHEN_BASE_DIR=str(base))
        env.pop("JINGCHEN_CAPTURE_DIAGNOSTICS", None)
        with stderr.open("w", encoding="utf-8") as errors:
            self.process = subprocess.Popen(
                [str(executable)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=errors, text=True, encoding="utf-8", env=env,
                creationflags=subprocess.CREATE_NO_WINDOW,
            )
        self.replies: Queue[str | None] = Queue()
        self.sequence = 0
        Thread(target=self._read, daemon=True).start()

    def _read(self) -> None:
        assert self.process.stdout is not None
        try:
            for line in self.process.stdout:
                self.replies.put(line)
        finally:
            self.replies.put(None)

    def call(self, method: str, params: dict | None = None, *, error: str | None = None):
        assert self.process.stdin is not None
        self.sequence += 1
        sequence = self.sequence
        self.process.stdin.write(json.dumps({
            "id": sequence, "method": method, "params": params or {},
        }, ensure_ascii=False) + "\n")
        self.process.stdin.flush()
        deadline = perf_counter() + 15
        while perf_counter() < deadline:
            try:
                line = self.replies.get(timeout=max(0, deadline - perf_counter()))
            except Empty as exc:
                raise TimeoutError(f"等待 {method} 响应超时") from exc
            if line is None:
                raise RuntimeError(f"Rust 后端在 {method} 请求时已退出")
            message = json.loads(line)
            if "event" in message or message["id"] < sequence:
                continue
            assert message["id"] == sequence, message
            if error is not None:
                assert message.get("error", {}).get("code") == error, message
                return None
            assert "result" in message, (method, message)
            return message["result"]
        raise TimeoutError(f"等待 {method} 响应超时")

    def login(self, admin: bool) -> None:
        self.call("auth.login", {
            "username": "fixture_admin" if admin else "fixture_operator",
            "password": PASSWORD, "role": "管理员" if admin else "操作员",
        })

    def close_safely(self) -> None:
        assert self.process.stdin is not None
        try:
            assert self.call("system.shutdown") == {"ok": True}
            self.process.stdin.close()
            assert self.process.wait(timeout=10) == 0
        except Exception:
            self.process.stdin.close()
            print(f"后端安全退出未确认，保留进程 PID {self.process.pid} 与现场资料。", flush=True)
            raise


def write_golden_fixture(base: Path, config_id: str) -> Path:
    directory = base / "data" / "golden_samples" / f"config_{config_id}"
    directory.mkdir(parents=True)
    output = directory / f"channel_{SELECTED_CHANNELS[0]}_{uuid4().hex}.wav"
    samples = array("f", (0.05 * math.sin(math.tau * 1000.0 * frame / RATE)
                          for frame in range(EXPECTED_FRAMES)))
    if sys.byteorder != "little":
        samples.byteswap()
    payload = samples.tobytes()
    chunks = (b"WAVEfmt " + struct.pack("<IHHIIHH", 16, 3, 1, RATE, RATE * 4, 4, 32)
              + b"fact" + struct.pack("<II", 4, EXPECTED_FRAMES)
              + b"data" + struct.pack("<I", len(payload)) + payload)
    output.write_bytes(b"RIFF" + struct.pack("<I", len(chunks)) + chunks)
    return output


def configure_device(
    rpc: Rpc, database: Path, base: Path, test_limit: bool = False, test_preview: bool = False,
) -> str:
    inputs = [
        device for device in rpc.call("devices.enumerate", {"host": "Wasapi"})
        if "dongyuan" in device["name"].casefold()
    ]
    assert len(inputs) == 1, f"需要一个唯一的董源 WASAPI 输入，实际匹配 {len(inputs)} 个"
    device = inputs[0]
    assert any(
        fmt["channels"] == INPUT_CHANNELS and fmt["min_sample_rate"] <= RATE <= fmt["max_sample_rate"]
        for fmt in device["formats"]
    ), f"董源未提供 {RATE} Hz / {INPUT_CHANNELS} 通道"
    hardware = rpc.call("devices.add", {
        "host": "Wasapi", "device_id": device["id"], "alias": CONFIG_NAME,
        "sample_rate": RATE, "channels": INPUT_CHANNELS,
    })
    config_id = rpc.call("config.create", {"config_name": CONFIG_NAME})["config_id"]
    config_key = str(config_id)
    hardware_key = str(hardware["hardware_id"])
    input_status = rpc.call("config.input_status", {"config_id": config_key})
    profile = next(item for item in input_status["devices"] if item["hardware_id"] == hardware_key)
    assert profile["bound"] and profile["sample_rate"] == RATE, profile
    saved_input = rpc.call("config.update_input", {
        "config_id": config_key,
        "revision": input_status["revision"],
        "input": {
            "hardware_id": hardware_key,
            "selected_channels": SELECTED_CHANNELS,
            "vibration_view_channel_index": None,
            "monitor_channel_index": SELECTED_CHANNELS[0],
            "monitor_gain_db": 0,
            "clear_incompatible_golden": False,
        },
    })
    assert saved_input["config_id"] == config_key and saved_input["changed"], saved_input

    saved_config = rpc.call("config.get", {"config_id": config_id})["config"]
    expected_timing = {
        field: saved_config[field] for field in (
            "config_name", "record_duration", "analysis_duration", "analysis_window_offset_ms",
            "allow_incomplete_recording_analysis", "updated_time",
        )
    }
    saved_timing = rpc.call("config.update_timing", {
        "config_id": config_id,
        "expected": expected_timing,
        "timing": {
            "record_seconds": str(SECONDS), "analysis_seconds": str(SECONDS),
            "analysis_window_offset_ms": 0, "allow_incomplete_recording_analysis": False,
        },
    })
    assert saved_timing["config_id"] == config_id and saved_timing["changed"], saved_timing

    if test_limit or test_preview:
        # A synthetic scale exercises calibrated preview in the disposable DB.
        with closing(sqlite3.connect(database)) as conn, conn:
            entry = conn.execute("SELECT mic_cal FROM input_hardware_table WHERE hardware_id=?",
                                 (hardware["hardware_id"],)).fetchone()
            assert entry is not None
            calibration = json.loads(entry[0])
            key = f"In{SELECTED_CHANNELS[0] + 1}"
            calibration[key]["deviation_value"] = "1.0"
            conn.execute("UPDATE input_hardware_table SET mic_cal=? WHERE hardware_id=?",
                         (json.dumps(calibration), hardware["hardware_id"]))

    if test_limit:
        tests_dir = ROOT / "desktop" / "tests"
        if str(tests_dir) not in sys.path:
            sys.path.insert(0, str(tests_dir))
        from fixture_schema import insert_row

        golden = write_golden_fixture(base, config_key)
        fft_limits = [{"kind": "upper", "points": [{"freq": 970, "limit": 120},
                                                    {"freq": 1030, "limit": 120}]}]
        db = sqlite3.connect(str(database))
        try:
            db.execute("PRAGMA foreign_keys=ON")
            with db:
                insert_row(
                    db, "channel_config_table",
                    config_id=int(config_id), channel_index=SELECTED_CHANNELS[0],
                    spl_average_upper_enabled=True, spl_average_upper_limit=200.0, spl_weighting="Z",
                    fft_band_limits=json.dumps(fft_limits), fft_golden_mode="delta",
                    oct_show_golden_overlay=True, golden_sample_path=str(golden),
                    golden_sample_label="Playwright 1 kHz", golden_sample_source_channel=0,
                    golden_sample_start_sample=0, golden_sample_num_samples=EXPECTED_FRAMES,
                    golden_sample_start_ms=0, golden_sample_duration_ms=SECONDS * 1000,
                    golden_sample_sample_rate=RATE,
                )
                insert_row(db, "channel_config_table", config_id=int(config_id), channel_index=SELECTED_CHANNELS[1])
        finally:
            db.close()
    summary = rpc.call("test.check_config", {"config_id": config_key})
    assert summary["sample_rate"] == RATE and summary["record_seconds"] == SECONDS, summary
    assert summary["channel_count"] == len(SELECTED_CHANNELS), summary
    print(f"输入 {device['name']}，WASAPI {RATE} Hz，硬件 {INPUT_CHANNELS} 通道，保留通道 {SELECTED_CHANNELS}")
    return config_key


def capture(rpc: Rpc, config_id: str, stop_early: bool, test_preview: bool = False) -> dict:
    started = perf_counter()
    barcode = " SN/主动停止 " if stop_early else " SN/完整 "
    workorder = {"barcode": barcode, "product_model": " 测试型号 "}
    job = rpc.call("test.start_manual", {"config_id": config_id, "workorder": workorder})["job_id"]
    elapsed_ms = lambda: round((perf_counter() - started) * 1000, 1)
    milestones = {"ack_ms": elapsed_ms()}
    stop_at = None
    next_preview = started
    revision = None
    loudness_end_frame = 0
    loudness_updates = 0
    deadline = started + 25
    while perf_counter() < deadline:
        state = rpc.call("test.capture_status")
        assert state["job_id"] == job, state
        phase = state["phase"]
        if phase == "capturing" and "capturing_observed_ms" not in milestones:
            milestones["capturing_observed_ms"] = elapsed_ms()
            rpc.call("auth.logout", error="CAPTURE_SESSION_ACTIVE")
            if stop_early:
                stop_at = perf_counter() + 0.45
        if test_preview and phase == "capturing" and perf_counter() >= next_preview:
            preview = rpc.call("test.live_preview", {"job_id": job, **({"after": revision} if revision else {})})
            assert preview["job_id"] == job and preview["config_id"] == config_id, preview
            if preview["snapshot"] is not None:
                assert preview["phase"] == "capturing" and preview["revision"] != revision
                assert [channel["source_channel"] for channel in preview["snapshot"]["channels"]] == SELECTED_CHANNELS
                revision = preview["revision"]
                milestones.setdefault("preview_observed_ms", elapsed_ms())
            channels = {reading["source_channel"]: reading for reading in preview.get("loudness", [])}
            reading = channels.get(SELECTED_CHANNELS[0])
            if reading and reading["status"] == "measured":
                assert reading["unit"] == "sone" and math.isfinite(reading["value"]) and reading["value"] >= 0, reading
                end_frame = int(reading["end_frame"])
                assert max(8192, loudness_end_frame) <= end_frame <= EXPECTED_FRAMES, reading
                assert channels.get(SELECTED_CHANNELS[1], {}).get("reason") == "uncalibrated", channels
                if end_frame > loudness_end_frame:
                    loudness_updates += 1
                    loudness_end_frame = end_frame
                milestones.setdefault("loudness_observed_ms", elapsed_ms())
            next_preview = perf_counter() + 0.125
        if int(state["received_frames"]) or int(state["durable_frames"]):
            milestones.setdefault("nonzero_progress_observed_ms", elapsed_ms())
        if phase not in ACTIVE_PHASES:
            expected = "partial" if stop_early else "record_committed"
            assert phase == expected and state.get("request_id"), state
            assert state["input_error"] is None and state["writing_error"] is None, state
            assert "capturing_observed_ms" in milestones, milestones
            if test_preview:
                assert "preview_observed_ms" in milestones, milestones
                milestones["loudness_updates"] = loudness_updates
                if not stop_early:
                    assert loudness_updates >= 3, milestones
                preview = rpc.call("test.live_preview", {"job_id": job})
                assert preview["phase"] == "ended" and preview["snapshot"] is None and not preview.get("loudness"), preview
            milestones["terminal_observed_ms"] = elapsed_ms()
            print(json.dumps({"scenario": expected, "software_observations_not_adc_timing": milestones,
                              "state": state}, ensure_ascii=False), flush=True)
            return state
        if stop_at is not None and perf_counter() >= stop_at:
            rpc.call("test.stop_manual", {"job_id": job})
            stop_at = None
        sleep(0.025)
    raise TimeoutError(f"录音 {job} 状态超时")


def verify_files(receipt: dict, output: Path, complete: bool) -> dict:
    assert receipt["wav_verified"] and receipt["header_durable"], receipt
    assert receipt["audio_complete"] == complete, receipt
    assert receipt["phase"] == ("metadata_committed" if complete else "partial"), receipt
    assert receipt["metadata_state"] == ("committed_present" if complete else "no_row"), receipt
    wav_path, manifest_path = Path(receipt["wav_path"]), Path(receipt["manifest_path"])
    assert wav_path.parent.samefile(output) and manifest_path.parent.samefile(output), receipt
    body = json.loads(manifest_path.read_text(encoding="utf-8"))["bound_capture"]
    manifest = body["manifest"]
    assert body["binding"]["request_id"] == receipt["request_id"], receipt
    assert manifest["source_channels"] == SELECTED_CHANNELS, manifest
    assert manifest["expected_frames"] == int(receipt["expected_frames"]) == EXPECTED_FRAMES, manifest
    frames = int(receipt["durable_frames"])
    assert frames == int(receipt["received_frames"]) == int(receipt["written_frames"]), receipt
    assert frames == EXPECTED_FRAMES if complete else 0 < frames < EXPECTED_FRAMES, receipt
    timing = manifest["timing"]
    bounds = timing["bounds"]
    assert bounds["timing_quality"] == "fresh_source_start" and bounds["attach_sample"] == 0, bounds
    assert bounds["warmup_frames"] == bounds["retained_start"] == RATE // 20, bounds
    assert bounds["target_frames"] == EXPECTED_FRAMES, bounds
    assert bounds["retained_end"] == RATE // 20 + EXPECTED_FRAMES, bounds
    assert timing["approved"] == complete, timing
    if complete:
        assert timing["fresh_source_generation"] > 0, timing
    wav = wav_path.read_bytes()
    assert wav[:4] == b"RIFF" and wav[8:12] == b"WAVE" and wav[12:16] == b"fmt ", wav[:16]
    assert struct.unpack_from("<I", wav, 4)[0] + 8 == len(wav)
    channels = len(SELECTED_CHANNELS)
    assert struct.unpack_from("<HHIIHH", wav, 20) == (3, channels, RATE, RATE * channels * 4, channels * 4, 32)
    assert wav[38:42] == b"fact" and struct.unpack_from("<I", wav, 46)[0] == frames
    assert wav[50:54] == b"data" and struct.unpack_from("<I", wav, 54)[0] == frames * channels * 4
    payload = wav[58:]
    assert len(payload) == frames * channels * 4, receipt
    assert manifest["payload_digest"] == {"frames": frames, "sha256": list(hashlib.sha256(payload).digest())}
    return manifest


def verify_database(database: Path, complete: dict, partial: dict) -> None:
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as conn:
        conn.row_factory = sqlite3.Row
        rows = conn.execute("SELECT * FROM audio_data_table").fetchall()
    assert len(rows) == 1, rows
    row = dict(rows[0])
    assert row["audio_data_id"] == complete["audio_data_id"] != partial["audio_data_id"], row
    assert Path(row["file_path"]).samefile(complete["wav_path"]), row
    assert (row["product_model"], row["barcode"]) == ("测试型号", "SN/完整"), row
    assert row["labels"] is None and row["label_source"] is None, row
    assert row["sample_rate"] == RATE and row["analyse_config"] == CONFIG_NAME, row
    assert json.loads(row["config_content"]) == complete["config_snapshot"], row
    assert row["record_date"] == complete["bound_record_date"], row
    assert datetime.fromisoformat(row["record_date"]).utcoffset() == timedelta(hours=8), row


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    operation = parser.add_mutually_exclusive_group(required=True)
    operation.add_argument("--record", action="store_true", help="运行完整录音及主动停止验收")
    operation.add_argument("--prepare", type=Path, help="为 Playwright 新建隔离夹具并绑定董源，不启流")
    parser.add_argument("--test-limit", action="store_true", help="在 Playwright 隔离库中配置测试限值")
    parser.add_argument("--test-preview", action="store_true", help="实录和早停时同时轮询实时图与响度")
    parser.add_argument("--backend", type=Path, default=BACKEND)
    args = parser.parse_args()
    if sys.platform != "win32":
        parser.error("董源 WASAPI 验收需要 Windows")
    if args.test_limit and not args.prepare:
        parser.error("测试限值仅用于 Playwright 夹具")
    if args.test_preview and not args.record:
        parser.error("实时预览验证需要 --record")
    executable = args.backend.resolve(strict=True)
    if args.prepare:
        fixture = args.prepare.resolve()
        fixture.mkdir()
    else:
        fixture = Path(tempfile.mkdtemp(prefix="jingchen-dongyuan-manual-")).resolve()
    (fixture / "sqlite").mkdir()
    base = fixture / "application"
    base.mkdir()
    database = fixture / "sqlite" / "fixture.db"
    output = base / "data" / "audio"
    print(f"隔离验收资料在 {fixture}", flush=True)
    create_database(database)
    rpc = Rpc(executable, database, base, fixture / "capture-stderr.log")
    try:
        status = rpc.call("system.status")
        assert status["database"]["ready"] and status["capabilities"]["manual_capture"], status
        if args.test_preview:
            assert status["capabilities"]["live_preview"], status
        rpc.call("test.start_manual", {"config_id": "1", "workorder": {}}, error="UNAUTHENTICATED")
        assert not output.exists()
        rpc.login(admin=True)
        config_id = configure_device(rpc, database, base, args.test_limit, args.test_preview)
        if args.prepare:
            return
        rpc.login(admin=False)
        complete = capture(rpc, config_id, stop_early=False, test_preview=args.test_preview)
        partial = capture(rpc, config_id, stop_early=True, test_preview=args.test_preview)
        rpc.call("capture.recovery_lookup", {"request_id": complete["request_id"]}, error="FORBIDDEN")
    finally:
        rpc.close_safely()
    rpc = Rpc(executable, database, base, fixture / "reopened-stderr.log")
    try:
        rpc.login(admin=True)
        manifests = []
        for state, finished in ((complete, True), (partial, False)):
            receipt = rpc.call("capture.recovery_lookup", {"request_id": state["request_id"], "verify_wav": True})
            assert receipt["found"] and receipt["durable_frames"] == state["durable_frames"], receipt
            if state.get("audio_data_id"):
                assert receipt["audio_data_id"] == state["audio_data_id"], receipt
            manifests.append(verify_files(receipt, output, finished))
        verify_database(database, *manifests)
    finally:
        rpc.close_safely()
    assert not (database.parent / "recording-diagnostics").exists()
    assert not (database.parent / "audio").exists()
    print("董源正常手动录音、主动停止、旧库入库、权限及重启核验均通过。", flush=True)


if __name__ == "__main__":
    main()
