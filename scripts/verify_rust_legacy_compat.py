"""Exercise the Rust JSON protocol against a disposable legacy-shaped database.

Run after ``cargo build --manifest-path rust-backend/Cargo.toml`` on Windows.
This uses the existing Python model and MAC-selection code as an independent
compatibility oracle. It never opens or modifies a production database.
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import zipfile
from contextlib import closing
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

from PyQt6 import QtCore, QtGui, QtWidgets  # Load Qt before legacy scientific dependencies.
from peewee import SqliteDatabase
from app.service.config_service import ConfigService
from app.service.historical_metric_report_service import _label_counts
from base.utils import get_mac_address
from model.audio_data_table import AudioDataTable
from model.channel_config_table import ChannelConfigTable
from model.ai_execution_table import AiExecutionTable
from model.ai_toolchain_table import AiToolchainTable
from model.test_config_ai_binding_table import TestConfigAiBindingTable
from model.device_table import DeviceTable
from model.historical_metric_cache_table import HistoricalMetricCacheTable
from model.input_hardware_table import InputHardwareTable
from model.plc_field_offset_table import PlcFieldOffsetTable
from model.plc_table import PlcTable
from model.system_info_table import SystemInfoTable
from model.test_config_table import TestConfigTable
from model.training_model_table import TrainingModelTable
from model.users_table import UsersTable

MODELS = [
    PlcTable, TestConfigTable, ChannelConfigTable, AiToolchainTable,
    TestConfigAiBindingTable, AiExecutionTable, DeviceTable, InputHardwareTable,
    AudioDataTable, HistoricalMetricCacheTable, PlcFieldOffsetTable, UsersTable,
    SystemInfoTable, TrainingModelTable,
]


def _volume_guid_path(path: Path) -> str:
    import ctypes
    import msvcrt
    from ctypes import wintypes

    get_path = ctypes.WinDLL("kernel32", use_last_error=True).GetFinalPathNameByHandleW
    get_path.argtypes = (wintypes.HANDLE, wintypes.LPWSTR, wintypes.DWORD, wintypes.DWORD)
    get_path.restype = wintypes.DWORD
    with path.open("rb") as source:
        buffer = ctypes.create_unicode_buffer(32768)
        size = get_path(msvcrt.get_osfhandle(source.fileno()), buffer, len(buffer), 1)
        if not 0 < size < len(buffer):
            raise ctypes.WinError(ctypes.get_last_error())
        return buffer.value


def main() -> None:
    if sys.platform != "win32":
        raise SystemExit("此兼容性检查需要 Windows 和旧版依赖。")
    executable = ROOT / "rust-backend" / "target" / "debug" / "jingchen-backend.exe"
    if not executable.is_file():
        raise SystemExit("请先执行 cargo build --manifest-path rust-backend/Cargo.toml")

    with tempfile.TemporaryDirectory(prefix="jingchen-compat-") as folder:
        path = Path(folder) / "jingchen.db"
        db = SqliteDatabase(str(path), pragmas={"foreign_keys": 1})
        db.bind(MODELS)
        db.connect()
        db.create_tables(MODELS)
        password = "compatibility-test-password"
        for username, role in (("admin-fixture", "Admin"), ("engineer-fixture", "Engineer"), ("operator-fixture", "Operator")):
            hashed = hashlib.sha1((get_mac_address() + username + password).encode()).hexdigest()
            UsersTable.create(user_name=username, password=hashed, access_level=role)
        config = TestConfigTable.create(config_name="兼容配置")
        ChannelConfigTable.create(config=config, channel_index=1, fft_band_limits='[{"start_hz":100}]')
        TestConfigAiBindingTable.create(config=config, enabled=False, params_json='{"fixture":true}')
        AiToolchainTable.create(toolchain_id="tool-fixture", display_name="工具链", entrypoint="private-fixture-command", package_dir="private-fixture-path", params_json='{"password":"private-fixture-value"}')
        InputHardwareTable.create(alias="测试设备", device_name="Input", hostapi="ASIO", samplerate=48000, channel_count=2)
        for identifier, label in (("one", "OK"), ("two", None)):
            source = Path(folder) / f"{identifier}.wav"
            source.write_bytes(f"audio fixture {identifier}".encode())
            stored_path = _volume_guid_path(source) if identifier == "one" else str(source)
            AudioDataTable.create(audio_data_id=identifier, file_path=stored_path, product_model="型号A", sample_rate=48000, record_date="2026-01-01T00:00:00+08:00", labels=label)
        db.close()
        before = hashlib.sha256(path.read_bytes()).digest()
        env = dict(os.environ, APP_DB_PATH=str(path))
        if os.environ.get("JINGCHEN_VERIFY_STORAGE_LEASE") == "1":
            env["JINGCHEN_CAPTURE_DIAGNOSTICS"] = "1"
        process = subprocess.Popen([str(executable)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8", env=env)
        assert process.stdin and process.stdout
        sequence = 0

        def call(method: str, params: dict | None = None) -> dict:
            nonlocal sequence
            sequence += 1
            process.stdin.write(json.dumps({"id": sequence, "method": method, "params": params or {}}, ensure_ascii=False) + "\n")
            process.stdin.flush()
            line = process.stdout.readline()
            if not line:
                raise RuntimeError(f"Rust 后端提前退出：{process.stderr.read() if process.stderr else ''}")
            response = json.loads(line)
            assert response["id"] == sequence, response
            return response

        try:
            assert call("system.status")["result"]["database"]["ready"] is True
            assert call("records.list")["error"]["code"] == "UNAUTHENTICATED"
            assert call("config.create", {"config_name": "未登录"})["error"]["code"] == "UNAUTHENTICATED"
            login = call("auth.login", {"username": "engineer-fixture", "password": password, "role": "工程师"})
            assert login["result"]["username"] == "engineer-fixture"
            names = call("test.config_choices", {"search": "兼容", "page_size": 20})["result"]
            assert names["choices"] == [{"config_id": str(config.config_id), "config_name": "兼容配置"}]
            assert names["next_cursor"] is None
            assert len(call("config.list")["result"]["configs"]) == 1
            config_details = call("config.get", {"config_id": config.config_id})["result"]
            assert config_details["config"]["config_name"] == "兼容配置"
            assert config_details["channels"][0]["fft_band_limits"] == '[{"start_hz":100}]'
            assert config_details["ai_binding"]["params_json"] == '{"fixture":true}'
            toolchains = call("ai.list_toolchains")["result"]
            assert toolchains["total"] == 1 and toolchains["toolchains"][0]["toolchain_id"] == "tool-fixture"
            assert "private-fixture" not in json.dumps(toolchains)
            assert call("devices.list")["result"][0]["hostapi"] == "ASIO"
            if os.environ.get("JINGCHEN_VERIFY_AUDIO_LEASE") == "1":
                from base.audio_driver_lease import audio_driver_lease

                # Keep the exact production token while the Rust sidecar is
                # asked to enumerate. It must fail before opening WASAPI.
                with audio_driver_lease(exclusive=True):
                    occupied = call("devices.enumerate", {"host": "Wasapi"})
                assert occupied["error"]["code"] == "DEVICE_ERROR", occupied
                assert "音频设备正被其他任务或程序占用" in occupied["error"]["message"], occupied
            if os.environ.get("JINGCHEN_VERIFY_STORAGE_LEASE") == "1":
                from base.recording_storage_lease import maintenance_lease

                conflict_archive = Path(folder) / "storage-conflict.zip"
                with maintenance_lease():
                    occupied = call("records.export", {"ids": ["one"], "target_path": str(conflict_archive)})
                    capture = call("capture.prepare", {"config_id": str(config.config_id), "workorder": {}})
                assert occupied["error"]["code"] == "STORAGE_BUSY", occupied
                assert capture["error"]["code"] == "STORAGE_BUSY", capture
                assert not conflict_archive.exists()
                assert not (Path(folder) / "recording-diagnostics").exists()
            # A config/DB smoke test can avoid touching an active audio driver.
            system_inputs = [] if os.environ.get("JINGCHEN_SKIP_DEVICE_ENUMERATION") == "1" else call("devices.enumerate", {"host": "Wasapi"})["result"]
            assert isinstance(system_inputs, list)
            expected_device = os.environ.get("JINGCHEN_EXPECT_DEVICE")
            if expected_device:
                assert any(expected_device.lower() in device["name"].lower() for device in system_inputs)
            assert call("records.list", {"filters": {"labels": []}})["result"]["total"] == 0
            assert call("records.list", {"filters": {"labels": ["not_labeled"]}})["result"]["total"] == 1
            listed = call("records.list")["result"]
            assert listed["total"] == 2
            legacy_counts = _label_counts([SimpleNamespace(labels=row["labels"]) for row in listed["records"]])
            assert listed["page_label_counts"] == {"count": 2, "ok": legacy_counts["OK"], "ng": legacy_counts["NG"], "not_labeled": legacy_counts["not_labeled"]}
            first_page = call("records.list", {"page": 1, "page_size": 1})["result"]
            assert first_page["total"] == 2
            assert first_page["page_label_counts"] == {"count": 1, "ok": 0, "ng": 0, "not_labeled": 1}
            archive_path = Path(folder) / "report.zip"
            exported = call("records.export", {"ids": ["one", "two"], "target_path": str(archive_path)})
            assert exported["result"]["record_count"] == 2, exported
            with zipfile.ZipFile(archive_path) as archive:
                assert set(archive.namelist()) == {"report.db", "OK/one.wav", "not_labeled/two.wav"}
                assert archive.read("OK/one.wav") == b"audio fixture one"
                assert archive.read("not_labeled/two.wav") == b"audio fixture two"
                extracted = Path(folder) / "exported.db"
                extracted.write_bytes(archive.read("report.db"))
            exported_db = SqliteDatabase(str(extracted))
            exported_db.connect()
            paths = dict(exported_db.execute_sql("SELECT audio_data_id, file_path FROM audio_data_table").fetchall())
            exported_db.close()
            assert paths == {"one": "OK/one.wav", "two": "not_labeled/two.wav"}
            protected_path = Path(folder) / "one.wav"
            assert call("records.export", {"ids": ["one"], "target_path": str(protected_path)})["error"]["code"] == "EXPORT_ERROR"
            assert protected_path.read_bytes() == b"audio fixture one"
            call("auth.logout")
            assert call("records.list")["error"]["code"] == "UNAUTHENTICATED"
            # All preceding browsing and export must leave the source DB intact.
            assert hashlib.sha256(path.read_bytes()).digest() == before
            assert "result" in call("auth.login", {"username": "operator-fixture", "password": password, "role": "操作员"})
            operator_names = call("test.config_choices")["result"]
            assert operator_names["choices"] == [{"config_id": str(config.config_id), "config_name": "兼容配置"}]
            assert call("config.list")["error"]["code"] == "FORBIDDEN"
            assert call("config.get", {"config_id": config.config_id})["error"]["code"] == "FORBIDDEN"
            assert call("records.list")["error"]["code"] == "FORBIDDEN"
            assert call("config.create", {"config_name": "禁止创建"})["error"]["code"] == "FORBIDDEN"
            assert call("config.rename", {"config_id": config.config_id, "config_name": "禁止重命名"})["error"]["code"] == "FORBIDDEN"
            assert call("devices.enumerate", {"host": "Wasapi"})["error"]["code"] == "FORBIDDEN"
            assert call("devices.rename", {"hardware_id": 1, "alias": "denied"})["error"]["code"] == "FORBIDDEN"
            assert call("devices.set_channel_enabled", {"hardware_id": 1, "channel_index": 0, "enabled": False})["error"]["code"] == "FORBIDDEN"
            assert call("devices.set_calibration", {"hardware_id": 1, "channel_index": 0, "deviation": "1"})["error"]["code"] == "FORBIDDEN"
            assert call("devices.binding_status", {"hardware_id": 1})["error"]["code"] == "FORBIDDEN"
            assert call("ai.list_toolchains")["error"]["code"] == "FORBIDDEN"
            assert set(call("test.today_statistics")["result"]) == {"total", "ok", "ng"}
            assert call("users.list")["error"]["code"] == "FORBIDDEN"
            call("auth.logout")
            # Compare live Rust writes against ConfigService on the same
            # disposable, actual Peewee-created database.
            class _Signal:
                def emit(self):
                    pass

            class _Bus:
                config_changed = _Signal()

            db.connect()
            python_config_id = ConfigService(_Bus()).create_config("Python 默认")
            db.close()
            assert "result" in call("auth.login", {"username": "engineer-fixture", "password": password, "role": "工程师"})
            created = call("config.create", {"config_name": "  Rust 默认  "})["result"]
            rust_config_id = created["config_id"]
            assert call("config.create", {"config_name": "Rust 默认"})["error"]["code"] == "DUPLICATE_NAME"
            with closing(sqlite3.connect(path)) as sql:
                sql.row_factory = sqlite3.Row
                python_row = dict(sql.execute("SELECT * FROM test_config_table WHERE config_id=?", (python_config_id,)).fetchone())
                rust_row = dict(sql.execute("SELECT * FROM test_config_table WHERE config_id=?", (rust_config_id,)).fetchone())
                original_config = dict(sql.execute("SELECT * FROM test_config_table WHERE config_id=?", (config.config_id,)).fetchone())
                for key in ("config_id", "config_name", "created_time", "updated_time"):
                    python_row.pop(key)
                    rust_row.pop(key)
                assert python_row == rust_row
            renamed = call("config.rename", {"config_id": config.config_id, "config_name": "  已重命名  "})["result"]
            assert renamed == {"config_id": config.config_id, "changed": True}
            assert call("config.rename", {"config_id": config.config_id, "config_name": "Rust 默认"})["error"]["code"] == "DUPLICATE_NAME"
            with closing(sqlite3.connect(path)) as sql:
                sql.row_factory = sqlite3.Row
                changed_config = dict(sql.execute("SELECT * FROM test_config_table WHERE config_id=?", (config.config_id,)).fetchone())
                assert changed_config.pop("config_name") == "已重命名"
                original_config.pop("config_name")
                changed_config.pop("updated_time")
                original_config.pop("updated_time")
                assert changed_config == original_config
                assert sql.execute("SELECT count(*) FROM channel_config_table WHERE config_id=?", (config.config_id,)).fetchone()[0] == 1
                assert sql.execute("SELECT count(*) FROM test_config_ai_binding_table WHERE config_id=?", (config.config_id,)).fetchone()[0] == 1
            call("auth.logout")
            assert "result" in call("auth.login", {"username": "admin-fixture", "password": password, "role": "管理员"})
            assert "config_id" in call("config.create", {"config_name": "管理员配置"})["result"]
            if expected_device:
                device = next(device for device in system_inputs if expected_device.lower() in device["name"].lower())
                supported = next(item for item in device["formats"] if item["channels"] == 6 and item["min_sample_rate"] <= 48000 <= item["max_sample_rate"])
                assert supported
                added = call("devices.add", {"host": "Wasapi", "device_id": device["id"], "alias": "新设备", "sample_rate": 48000, "channels": 6})["result"]
                hardware_id = added["hardware_id"]
                assert added["mic_cal"]["In6"]["binding_index"] == 5
                enabled = call("devices.set_channel_enabled", {"hardware_id": hardware_id, "channel_index": 5, "enabled": False})["result"]
                assert enabled["mic_cal"]["In6"]["is_selected"] == 0
                calibration = call("devices.set_calibration", {"hardware_id": hardware_id, "channel_index": 0, "deviation": " 1.25 Pa/V "})["result"]
                assert calibration["mic_cal"]["In1"]["deviation_value"] == "1.25"
                assert calibration["mic_cal"]["In6"]["is_selected"] == 0
                assert call("devices.set_calibration", {"hardware_id": hardware_id, "channel_index": 0, "deviation": "NaN"})["error"]["code"] == "INVALID_ARGUMENT"
                persisted = next(row for row in call("devices.list")["result"] if row["hardware_id"] == hardware_id)
                assert json.loads(persisted["mic_cal"]) == calibration["mic_cal"]
                binding = call("devices.binding_status", {"hardware_id": hardware_id})["result"]
                assert binding["bound"] is True and binding["device_id"] == device["id"] and binding["calibration_valid"] is True
                revision = binding["revision"]
                assert call("devices.bind", {"host":"Wasapi", "device_id":device["id"], "hardware_id":hardware_id, "revision":revision, "confirm_calibration":False})["error"]["code"] == "CALIBRATION_CONFIRMATION_REQUIRED"
                assert "result" in call("devices.set_calibration", {"hardware_id": hardware_id, "channel_index": 0, "deviation": "1.5"})
                assert call("devices.bind", {"host":"Wasapi", "device_id":device["id"], "hardware_id":hardware_id, "revision":revision, "confirm_calibration":True})["error"]["code"] == "STALE_BINDING_CONFIRMATION"
                latest = call("devices.binding_status", {"hardware_id": hardware_id})["result"]
                assert latest["mic_cal"]["In1"]["deviation_value"] == "1.5"
                request = {"host":"Wasapi", "device_id":device["id"], "hardware_id":hardware_id, "revision":latest["revision"], "confirm_calibration":True}
                assert "result" in call("devices.bind", request)
                assert call("devices.bind", request)["error"]["code"] == "STALE_BINDING_CONFIRMATION"
                assert "result" in call("devices.rename", {"hardware_id": hardware_id, "alias": "更新别名"})
                assert "result" in call("devices.delete", {"hardware_id": hardware_id})
            assert "result" in call("users.add", {"username": "new-fixture", "password": password, "role": "工程师"})
            assert any(user["username"] == "new-fixture" for user in call("users.list")["result"])
            assert call("users.delete", {"username": "admin-fixture", "role": "管理员"})["error"]["code"] in {"FORBIDDEN", "INVALID_ARGUMENT"}
            call("auth.logout")
            assert "result" in call("auth.login", {"username": "new-fixture", "password": password, "role": "工程师"})
            assert "result" in call("auth.change_password", {"old_password": password, "new_password": "new-compatibility-password"})
            call("auth.logout")
            assert call("auth.login", {"username": "new-fixture", "password": password, "role": "工程师"})["error"]["code"] == "AUTH_FAILED"
            assert "result" in call("auth.login", {"username": "new-fixture", "password": "new-compatibility-password", "role": "工程师"})
            call("auth.logout")
            assert "result" in call("auth.login", {"username": "admin-fixture", "password": password, "role": "管理员"})
            assert "result" in call("users.delete", {"username": "new-fixture", "role": "工程师"})
            assert call("system.shutdown")["result"]["ok"] is True
            assert process.wait(timeout=10) == 0
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            process.stdin.close()
            process.stdout.close()
            if process.stderr:
                process.stderr.close()
    device_result = "设备枚举已跳过" if os.environ.get("JINGCHEN_SKIP_DEVICE_ENUMERATION") == "1" else "设备枚举已检查"
    lease_result = "Python 与 Rust 跨进程音频仲裁通过。" if os.environ.get("JINGCHEN_VERIFY_AUDIO_LEASE") == "1" else ""
    storage_result = "Python 与 Rust 跨进程录音存储仲裁通过。" if os.environ.get("JINGCHEN_VERIFY_STORAGE_LEASE") == "1" else ""
    print(f"Rust 后端的旧库登录、权限、配置新建/重命名、查询、AI 元数据、归档导出与安全退出兼容检查通过。{device_result}。{lease_result}{storage_result}")


if __name__ == "__main__":
    main()
