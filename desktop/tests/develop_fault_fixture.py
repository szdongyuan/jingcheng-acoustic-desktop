"""Isolated develop-model fixture for the fault-dictionary Electron test.

No Qt application, audio device, PLC connection, or production data is opened.
Only paths under the caller's uniquely named temporary fixture are accepted.
An optional pair of loopback ports is saved in the isolated PLC model rows;
this fixture itself never opens those ports.
"""

from __future__ import annotations

import ast
from contextlib import closing
import hashlib
import json
import math
import os
from pathlib import Path
import sqlite3
import struct
import sys
import wave
import zlib

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

from peewee import SqliteDatabase
from base.utils import get_mac_address
from model.ai_toolchain_table import AiToolchainTable
from model.analysis_attempt_table import AnalysisAttemptTable
from model.audio_table import AudioTable
from model.channel_config_table import ChannelConfigTable
from model.malfunction_type_table import MalfunctionTypeTable, ensure_builtin_malfunction_type
from model.managed_audio_input_table import ManagedAudioInputTable
from model.plc_field_offset_table import PlcFieldOffsetTable
from model.plc_table import PlcTable
from model.run_table import RunTable
from model.system_info_table import SystemInfoTable
from model.test_config_ai_binding_table import TestConfigAiBindingTable
from model.test_config_table import TestConfigTable
from model.users_table import UsersTable


CONFIG_MODELS = (
    PlcTable, PlcFieldOffsetTable, TestConfigTable, ChannelConfigTable, AiToolchainTable,
    TestConfigAiBindingTable, ManagedAudioInputTable, MalfunctionTypeTable,
    UsersTable, SystemInfoTable,
)
RUN_MODELS = (RunTable, AudioTable, AnalysisAttemptTable)
PASSWORD = "fixture-only-password"
MANUAL_RUN_IDS = (
    "00000000-0000-4000-8000-000000000201",
    "00000000-0000-4000-8000-000000000202",
)
SAMPLE_RATE = 48_000
FRAMES = 14_400
REFERENCE = ROOT / "desktop" / "tests" / "fixtures" / "develop-historical-dashboard.json"


def fixture_paths(argument: str) -> dict[str, Path]:
    root = Path(argument).resolve(strict=True)
    if not root.name.startswith("jingchen-develop-faults-"):
        raise ValueError("fixture root is not a uniquely named test directory")
    paths = {
        "root": root,
        "database": root / "database" / "settings.db",
        "application": root / "application",
        "scratch": root / "scratch",
        "run_db": root / "application" / "data" / "run_v2.db",
        "audio": root / "application" / "data" / "fixture-history.wav",
    }
    for name, expected in (
        ("APP_DB_PATH", paths["database"]),
        ("JINGCHEN_BASE_DIR", paths["application"]),
        ("TEMP", paths["scratch"]),
        ("TMP", paths["scratch"]),
    ):
        if Path(os.environ[name]).resolve() != expected.resolve():
            raise ValueError(f"{name} must point inside this isolated fixture")
    return paths


def create_empty_file(path: Path) -> None:
    flags = os.O_RDWR | os.O_CREAT | os.O_EXCL | getattr(os, "O_BINARY", 0)
    descriptor = os.open(path, flags, 0o600)
    os.close(descriptor)


def create_synthetic_audio(path: Path, sound_hz: float, vibration_hz: float) -> None:
    """Exclusive test-only stereo WAV; it is not an analysis or a real recording."""
    with path.open("xb") as target:
        with wave.open(target, "wb") as output:
            output.setnchannels(2)
            output.setsampwidth(2)
            output.setframerate(SAMPLE_RATE)
            frames = bytearray()
            for index in range(FRAMES):
                time = index / SAMPLE_RATE
                frames.extend(struct.pack("<hh", round(12_000 * math.sin(2 * math.pi * sound_hz * time)),
                                          round(8_000 * math.sin(2 * math.pi * vibration_hz * time))))
            output.writeframes(frames)


def run_schema_markers() -> tuple[int, int]:
    # Read literal constants without importing the run-persistence package.
    # Its package initializer is not needed for creating the actual models.
    source = ROOT / "app" / "service" / "run_persistence" / "schema.py"
    tree = ast.parse(source.read_text(encoding="utf-8"), filename=str(source))
    wanted = {"RUN_PERSISTENCE_APPLICATION_ID", "RUN_PERSISTENCE_USER_VERSION"}
    result: dict[str, int] = {}
    for node in tree.body:
        if isinstance(node, ast.Assign):
            for target in node.targets:
                if isinstance(target, ast.Name) and target.id in wanted:
                    value = ast.literal_eval(node.value)
                    if type(value) is not int:
                        raise ValueError("invalid develop run database marker")
                    result[target.id] = value
    if result.keys() != wanted:
        raise ValueError("develop run database markers are missing")
    return result["RUN_PERSISTENCE_APPLICATION_ID"], result["RUN_PERSISTENCE_USER_VERSION"]


def create(paths: dict[str, Path]) -> None:
    for path in (paths["database"], paths["run_db"], paths["audio"]):
        if os.path.lexists(path):
            raise ValueError(f"fixture target already exists: {path.name}")
        if not path.parent.is_dir():
            raise ValueError("fixture parent was not prepared")

    loopback_ports = os.environ.get("JINGCHEN_TEST_S7_PORTS")
    if loopback_ports is None:
        plc_endpoints = ("127.0.0.1", "127.0.0.1")
        plc_open = 0
        plc_reconnect = None
    else:
        fields = loopback_ports.split(",")
        if len(fields) != 2 or any(not field.isascii() or not field.isdigit() for field in fields):
            raise ValueError("two numeric loopback ports are required")
        ports = tuple(int(field) for field in fields)
        if any(port < 1024 or port > 65535 for port in ports) or ports[0] == ports[1]:
            raise ValueError("loopback ports must be distinct unprivileged ports")
        plc_endpoints = tuple(f"127.0.0.1:{port}" for port in ports)
        plc_open = 1
        plc_reconnect = 1000

    create_empty_file(paths["database"])
    db = SqliteDatabase(str(paths["database"]), pragmas={"foreign_keys": 1})
    db.bind(CONFIG_MODELS)
    db.connect()
    try:
        db.create_tables(CONFIG_MODELS)
        with db.atomic():
            mac = get_mac_address()
            for name, role in (
                ("fixture_admin", "Admin"),
                ("fixture_engineer", "Engineer"),
                ("fixture_operator", "Operator"),
            ):
                digest = hashlib.sha1((mac + name + PASSWORD).encode()).hexdigest()
                UsersTable.create(user_name=name, password=digest, access_level=role)
            plcs = [
                PlcTable.create(
                    id=11, plc_name="隔离 PLC 甲", plc_ip=plc_endpoints[0],
                    plc_rack=0, plc_slot=1, plc_db_number=1, plc_open_state=plc_open,
                    plc_reconnect_interval_ms=plc_reconnect,
                ),
                PlcTable.create(
                    id=22, plc_name="隔离 PLC 乙", plc_ip=plc_endpoints[1],
                    plc_rack=0, plc_slot=2, plc_db_number=2, plc_open_state=plc_open,
                    plc_reconnect_interval_ms=plc_reconnect,
                ),
            ]
            hardware = ManagedAudioInputTable.create(
                hardware_id=5, alias="隔离音频设备", stable_backend_uid="fixture-only-input",
                descriptor_device_name="Fixture input", descriptor_hostapi_name="Windows WASAPI",
                descriptor_sample_rate_hz=48000, descriptor_input_channels=2,
                calibration_json=json.dumps({
                    "version": 1,
                    "channels": [
                        {"channel_index": index, "trusted": False,
                         "channel_calibration_revision": 0, "correction_db": None}
                        for index in range(2)
                    ],
                }, separators=(",", ":")),
            )
            tool = AiToolchainTable.create(
                toolchain_id="fixture-tool", display_name="隔离工具",
                entrypoint="not-executed", package_dir=str(paths["application"]),
                params_json='{"sentinel":"unchanged"}',
            )
            for index, plc in enumerate(plcs):
                config = TestConfigTable.create(
                    config_id=101 + index, config_name=("故障配置甲", "故障配置乙")[index],
                    plc=plc, input_hardware_device_id=hardware.hardware_id,
                    selected_channels="[0,1]", vibration_view_channel_index=1,
                    input_device_samplerate=SAMPLE_RATE, record_duration=5, analysis_duration=3,
                )
                for channel in (0, 1):
                    ChannelConfigTable.create(config=config, channel_index=channel, fft_nfft=2048 + index)
                TestConfigAiBindingTable.create(
                    config=config, toolchain=tool, enabled=False,
                    params_json='{"binding":"unchanged"}',
                )
            SystemInfoTable.create(name="fixture_guard", value="unchanged")
            ensure_builtin_malfunction_type()
    finally:
        db.close()

    # A separate run database and WAV are sentinels for the data boundary. They
    # are real develop model tables, never a fake Rust recording or PLC result.
    create_synthetic_audio(paths["audio"], 220.0, 80.0)
    create_empty_file(paths["run_db"])
    runs = SqliteDatabase(str(paths["run_db"]), pragmas={"foreign_keys": 1})
    runs.bind(RUN_MODELS)
    runs.connect()
    try:
        runs.create_tables(RUN_MODELS)
        app_id, version = run_schema_markers()
        runs.execute_sql(f"PRAGMA application_id={app_id}")
        runs.execute_sql(f"PRAGMA user_version={version}")
        with runs.atomic():
            # Preserve the same instant in develop's canonical six-microsecond UTC format.
            timestamp = "2025-12-31T16:00:00.000000Z"
            run_id = "00000000-0000-4000-8000-000000000101"
            audio_id = "00000000-0000-4000-8000-000000000102"
            RunTable.create(
                run_id=run_id, ingress_kind="CAPTURED", trigger_source="PLC",
                config_id=101, hardware_id=5, causal_revision=1,
                config_snapshot_json='{"sentinel":"history"}',
                hardware_snapshot_json="{}", calibration_snapshot_json="{}",
                state="SUCCEEDED", judgment="FAIL", judgment_source="MANUAL",
                fault_type="历史故障不得改", manual_judgment_revision=1,
                judged_at=timestamp, terminal_code="COMPLETED", accepted_at=timestamp,
                terminal_at=timestamp, updated_at=timestamp,
            )
            AudioTable.create(
                audio_id=audio_id, save_job_id="00000000-0000-4000-8000-000000000103",
                run_id=run_id, source_kind="CAPTURED_AUDIO", source_identity="fixture",
                content_revision=1, final_path=str(paths["audio"]), container_format="WAV_PCM",
                sample_rate_hz=SAMPLE_RATE, channel_count=2, frame_count=FRAMES, duration_ms=300,
                byte_size=paths["audio"].stat().st_size, closed_verified_at=timestamp,
                created_at=timestamp,
            )
            AnalysisAttemptTable.create(
                attempt_id="00000000-0000-4000-8000-000000000104",
                run_id=run_id, audio_id=audio_id, attempt_kind="INITIAL",
                state="SUCCEEDED", judgment="FAIL", result_payload_json='{"fixture":true}',
                queued_at=timestamp, started_at=timestamp, terminal_at=timestamp,
                updated_at=timestamp,
            )
    finally:
        runs.close()
    if any(name == "PyQt6" or name.startswith("PyQt6.") for name in sys.modules):
        raise RuntimeError("fixture unexpectedly loaded Qt")


def digest(value: object) -> str:
    data = json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(data.encode()).hexdigest()


def seed_judgments(paths: dict[str, Path]) -> None:
    """Persist synthetic review data in the original run/zlib/SHA contracts.

    Chart shapes are copied from the Python-generated reference, not asserted
    to be measurements or judgments produced from the synthetic WAV files.
    """
    with closing(sqlite3.connect(paths["database"].as_uri() + "?mode=ro", uri=True)) as settings:
        configs = settings.execute(
            "SELECT config_id, config_name, fault_types_json, manual_judgment_buttons_visible, "
            "selected_channels, vibration_view_channel_index, input_device_samplerate, result_dashboard_layout "
            "FROM test_config_table ORDER BY config_id"
        ).fetchall()
    if ([config[0] for config in configs] != [101, 102]
        or any(len(json.loads(config[2])) != 10 for config in configs)
        or [config[3] for config in configs] != [1, 0]):
        raise ValueError("the two fault settings must be saved before seeding their frozen runs")
    chart_reference = json.loads(REFERENCE.read_text(encoding="utf-8"))
    sample_charts = chart_reference["review"]["chart_payload"]
    if set(sample_charts) != {"4", "7"}:
        raise ValueError("unexpected source chart channels")
    artifact_root = paths["audio"].parent / "run_results"
    artifact_root.mkdir()
    runs = SqliteDatabase(paths["run_db"].as_uri() + "?mode=rw", uri=True, pragmas={"foreign_keys": 1})
    runs.bind(RUN_MODELS)
    runs.connect()
    try:
        with runs.atomic():
            for index, (config_id, name, faults, visible, selected, vibration_channel, sample_rate, layout) in enumerate(configs):
                selected_channels = json.loads(selected)
                if selected_channels != [0, 1] or vibration_channel != 1 or sample_rate != SAMPLE_RATE or layout is not None:
                    raise ValueError("fixture config geometry does not match the WAV and default develop layout")
                run_id = MANUAL_RUN_IDS[index]
                audio_id = f"00000000-0000-4000-8000-{211 + index:012d}"
                save_id = f"00000000-0000-4000-8000-{221 + index:012d}"
                attempt_id = f"00000000-0000-4000-8000-{231 + index:012d}"
                timestamp = f"2026-01-02T0{2 - index}:00:00.000000Z"
                audio = artifact_root.parent / f"judgment-fixture-{config_id}.wav"
                create_synthetic_audio(audio, 220.0 + index * 220.0, 80.0 + index * 40.0)
                frozen = {
                    "schema": "analysis-input/v1",
                    "config": {
                        "config_id": config_id, "config_name": name, "fault_types": json.loads(faults),
                        "manual_judgment_buttons_visible": bool(visible),
                        "selected_channels": selected_channels, "vibration_view_channel_index": vibration_channel,
                        "input_device_samplerate": sample_rate, "result_dashboard_layout": layout,
                    },
                    "workorder": {"sn": f"DEV-JUDGMENT-{config_id}", "product_model": name},
                    "channel_mapping": {},
                    "analysis": {},
                }
                RunTable.create(
                    run_id=run_id, ingress_kind="CAPTURED", trigger_source="PLC", hardware_id=5,
                    config_id=config_id, causal_revision=8, config_snapshot_json=json.dumps(frozen, ensure_ascii=False),
                    hardware_snapshot_json="{}", calibration_snapshot_json="{}",
                    state="SUCCEEDED", judgment="PASS", judgment_source="AUTOMATIC",
                    judged_at=timestamp, terminal_code="OK", accepted_at=timestamp,
                    terminal_at=timestamp, updated_at=timestamp,
                )
                AudioTable.create(
                    audio_id=audio_id, save_job_id=save_id, run_id=run_id, source_kind="CAPTURED_AUDIO",
                    source_identity=f"judgment-fixture-{config_id}", content_revision=1, final_path=str(audio),
                    container_format="WAV_PCM", sample_rate_hz=SAMPLE_RATE, channel_count=2, frame_count=FRAMES,
                    duration_ms=300, byte_size=audio.stat().st_size, closed_verified_at=timestamp, created_at=timestamp,
                )
                # The reference was produced for channels 4 and 7. Preserve
                # their saved chart structure while mapping them to the two
                # declared fixture source channels, without inventing a result.
                charts = json.loads(json.dumps({"0": sample_charts["4"], "1": sample_charts["7"]}))
                charts["1"]["vibration"]["channel_index"] = 1
                if index:
                    charts["0"]["fft"]["levels_db"] = [29.61922, 22.55424, 10.35327]
                summary_rows = [
                    {"item_key": "spl", "actual_display": f"{71.25 + index * 10:g} dB SPL",
                     "current_display": "1.4 A", "status": "PASS"},
                    {"item_key": "spl_average", "actual_display": "64.5 dB SPL"},
                    {"item_key": "loudness", "actual_value": 4.5, "channel_label": "CH1", "status": "OK"},
                    {"item_key": "loudness_average", "actual_display": "3.2 sone"},
                    {"item_key": "stft_score", "actual_value": 92.125, "status": "PASS"},
                    {"item_key": "ai", "actual_display": "--", "result_display": "待复核 · 合成样例", "status": "无结果"},
                ]
                result = {
                    "displayed_config_id": config_id,
                    "analysis_window": chart_reference["review"]["analysis_window"],
                    "summary_payload": {"overall_status": "no_result", "overall_label": "无结果",
                                        "error_message": "合成图表，仅用于界面测试", "rows": summary_rows},
                    "chart_payload": charts,
                }
                payload = json.dumps({"judgment": "PASS", "result": result}, ensure_ascii=False,
                                     separators=(",", ":"), allow_nan=False).encode("utf-8")
                payload_digest = hashlib.sha256(payload).hexdigest()
                filename = f"{attempt_id}.{payload_digest}.json.zlib"
                compressed = zlib.compress(payload)
                with (artifact_root / filename).open("xb") as target:
                    target.write(compressed)
                reference = {
                    "schema": "analysis-result-artifact/v1", "codec": "zlib", "artifact_file": filename,
                    "compressed_bytes": len(compressed), "uncompressed_bytes": len(payload),
                    "judgment": "PASS", "sha256": payload_digest,
                }
                AnalysisAttemptTable.create(
                    attempt_id=attempt_id, run_id=run_id, audio_id=audio_id, attempt_kind="INITIAL",
                    state="SUCCEEDED", judgment="PASS", result_payload_json=json.dumps(reference),
                    queued_at=timestamp, started_at=timestamp, terminal_at=timestamp, updated_at=timestamp,
                )
    finally:
        runs.close()


def judgment_snapshot(paths: dict[str, Path]) -> dict:
    with closing(sqlite3.connect(paths["run_db"].as_uri() + "?mode=ro", uri=True)) as db:
        db.row_factory = sqlite3.Row
        runs = [dict(row) for row in db.execute(
            "SELECT run_id,config_id,causal_revision,manual_judgment_revision,judgment,judgment_source,fault_type "
            "FROM run ORDER BY run_id"
        )]
        protected = digest([
            list(row) for row in db.execute(
                "SELECT attempt_id,state,judgment,result_payload_json FROM analysis_attempt ORDER BY attempt_id"
            )
        ])
    data = paths["audio"].parent
    files = {
        path.relative_to(data).as_posix(): hashlib.sha256(path.read_bytes()).hexdigest()
        for path in [*data.glob("*.wav"), *(data / "run_results").glob("*.json.zlib")]
    }
    return {"runs": runs, "attempts": protected, "files": files}


def snapshot(paths: dict[str, Path]) -> dict:
    with closing(sqlite3.connect(paths["database"].as_uri() + "?mode=ro", uri=True)) as db:
        db.row_factory = sqlite3.Row
        schema = [
            list(row)
            for row in db.execute(
                "SELECT type,name,tbl_name,sql FROM sqlite_schema "
                "WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name"
            )
        ]
        tables = [
            row[0] for row in db.execute(
                "SELECT name FROM sqlite_schema WHERE type='table' "
                "AND name NOT LIKE 'sqlite_%' ORDER BY name"
            )
        ]
        protected = {}
        for name in tables:
            if name == "malfunction_type_table":
                continue
            quoted = '"' + name.replace('"', '""') + '"'
            rows = [dict(row) for row in db.execute(f"SELECT * FROM {quoted} ORDER BY rowid")]
            if name == "test_config_table":
                for row in rows:
                    for key in ("fault_types_json", "manual_judgment_buttons_visible", "updated_time"):
                        row.pop(key, None)
            protected[name] = digest(rows)
        configs = [
            {
                "id": row["config_id"], "name": row["config_name"], "plc_id": row["plc_id"],
                "fault_types": json.loads(row["fault_types_json"]),
                "visible": bool(row["manual_judgment_buttons_visible"]),
            }
            for row in db.execute("SELECT * FROM test_config_table ORDER BY config_id")
        ]
        catalog = [dict(row) for row in db.execute(
            "SELECT id,malfunction_number,malfunction_name,malfunction_notes "
            "FROM malfunction_type_table ORDER BY id"
        )]
        errors = [list(row) for row in db.execute("PRAGMA foreign_key_check")]
    return {
        "schema": digest(schema), "protected": protected, "configs": configs,
        "catalog": catalog, "foreign_key_errors": errors,
        "run_db_sha256": hashlib.sha256(paths["run_db"].read_bytes()).hexdigest(),
        "audio_sha256": hashlib.sha256(paths["audio"].read_bytes()).hexdigest(),
    }


def main() -> None:
    if len(sys.argv) != 3 or sys.argv[1] not in ("create", "snapshot", "seed-judgments", "judgment-snapshot"):
        raise SystemExit("usage: develop_fault_fixture.py create|snapshot|seed-judgments|judgment-snapshot FIXTURE_ROOT")
    paths = fixture_paths(sys.argv[2])
    if sys.argv[1] == "create":
        create(paths)
        print(json.dumps({"created": True}))
    elif sys.argv[1] == "snapshot":
        print(json.dumps(snapshot(paths), ensure_ascii=False))
    elif sys.argv[1] == "seed-judgments":
        seed_judgments(paths)
        print(json.dumps({"run_ids": MANUAL_RUN_IDS}))
    else:
        print(json.dumps(judgment_snapshot(paths), ensure_ascii=False))


if __name__ == "__main__":
    main()
