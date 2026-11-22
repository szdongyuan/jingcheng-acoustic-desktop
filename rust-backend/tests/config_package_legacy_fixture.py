"""Build and consume real legacy `.dy` files for the Rust compatibility test.

Every database and WAV is created under the supplied temporary directory.
No user database or production files are opened.
"""
from __future__ import annotations

import json
from pathlib import Path
import sys
import zipfile

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

# Load Qt before importing services, as in the legacy test environment.
from PyQt6 import QtCore, QtGui, QtWidgets  # noqa: F401,E402
import numpy as np  # noqa: E402
from peewee import SqliteDatabase  # noqa: E402
from scipy.io import wavfile  # noqa: E402

from app.service.ai_service import AiService  # noqa: E402
from app.service.config_package_service import (  # noqa: E402
    ConfigPackageExportOptions,
    ConfigPackageImportDecision,
    ConfigPackageService,
)
from app.service.config_service import ConfigService  # noqa: E402
from app.service.golden_sample_service import GoldenSampleService  # noqa: E402
from model.ai_execution_table import AiExecutionTable  # noqa: E402
from model.ai_toolchain_table import AiToolchainTable  # noqa: E402
from model.channel_config_table import ChannelConfigTable  # noqa: E402
from model.device_table import DeviceTable  # noqa: E402
from model.input_hardware_table import InputHardwareTable  # noqa: E402
from model.plc_table import PlcTable  # noqa: E402
from model.test_config_ai_binding_table import TestConfigAiBindingTable  # noqa: E402
from model.test_config_table import TestConfigTable  # noqa: E402


MODELS = [
    PlcTable, DeviceTable, InputHardwareTable, TestConfigTable,
    ChannelConfigTable, AiToolchainTable, TestConfigAiBindingTable,
    AiExecutionTable,
]


class Signal:
    def emit(self, *args):
        pass


class Bus:
    config_changed = Signal()
    ai_toolchains_changed = Signal()


def services(path: Path, golden_root: Path):
    db = SqliteDatabase(str(path), pragmas={"foreign_keys": 1})
    db.bind(MODELS, bind_refs=False, bind_backrefs=False)
    db.connect()
    db.create_tables(MODELS)
    config = ConfigService(Bus(), golden_sample_service=GoldenSampleService(root_dir=str(golden_root)))
    ai = AiService()
    return db, config, ai, ConfigPackageService(config_service=config, ai_service=ai)


def generate(root: Path) -> None:
    root.mkdir(parents=True, exist_ok=True)
    golden_root = root / "source-golden"
    db, config, ai, packages = services(root / "source.db", golden_root)
    try:
        row = TestConfigTable.create(
            config_name="Rust 互通配置", record_duration=0.2, analysis_duration=0.1,
            selected_channels="[0,1]", input_device_name="Fixture Input",
            input_device_hostapi="Windows WASAPI", input_device_samplerate=48_000.0,
            fault_types_json='["振动频率异常","转子碰擦"]',
            manual_judgment_buttons_visible=True,
        )
        sources = []
        for channel in range(2):
            path = golden_root / f"config_{row.config_id}" / f"channel_{channel}.wav"
            path.parent.mkdir(parents=True, exist_ok=True)
            signal = (np.arange(4800, dtype=np.float32) + channel) / np.float32(4800)
            wavfile.write(path, 48_000, signal)
            sources.append(str(path))
            ChannelConfigTable.create(
                config=row, channel_index=channel, golden_sample_path=str(path),
                golden_sample_label=f"golden-{channel}", golden_sample_source_channel=channel,
                golden_sample_start_sample=0, golden_sample_num_samples=4800,
                golden_sample_start_ms=0, golden_sample_duration_ms=100,
                golden_sample_sample_rate=48_000.0,
                fft_golden_mode="absolute" if channel == 0 else "off",
            )
        toolchain = AiToolchainTable.create(
            toolchain_id="fixture-ai", display_name="Fixture AI", version="1",
            entrypoint="main.py", package_dir=str(root / "not-exported"),
        )
        TestConfigAiBindingTable.create(config=row, enabled=True, toolchain=toolchain, timeout_ms=12_345)
        snapshot = config.load_config(row.config_id)
        resolved = ai.resolve_binding(row.config_id)
        binding = {"enabled": bool(resolved["enabled"]), "toolchain_id": resolved["toolchain_id"], "timeout_ms": resolved["timeout_ms"]}
        (root / "normalized.json").write_text(json.dumps({"config": snapshot, "ai_binding": binding, "sources": sources}, ensure_ascii=False), encoding="utf-8")
        packages.export_package(config_id=row.config_id, target_path=str(root / "python.dy"),
            options=ConfigPackageExportOptions(include_golden_samples=True))
        assert packages.inspect_package(str(root / "python.dy")).contents["golden_samples"]
        packages.export_package(config_id=row.config_id, target_path=str(root / "python-default.dy"),
            options=ConfigPackageExportOptions())
        assert not packages.inspect_package(str(root / "python-default.dy")).contents["golden_samples"]
        package_dir = Path(toolchain.package_dir)
        package_dir.mkdir()
        (package_dir / "main.py").write_text("# Legacy package fixture\n", encoding="utf-8")
        packages.export_package(config_id=row.config_id, target_path=str(root / "python-with-ai.dy"),
            options=ConfigPackageExportOptions(include_golden_samples=True, include_ai_toolchain=True, include_ai_package=True))
        assert packages.inspect_package(str(root / "python-with-ai.dy")).contents["ai_package"]
    finally:
        ai.shutdown()
        db.close()


def verify(root: Path) -> None:
    rust_path = root / "rust.dy"
    with zipfile.ZipFile(root / "python.dy") as old, zipfile.ZipFile(rust_path) as new:
        assert old.testzip() is None and new.testzip() is None
        assert set(old.namelist()) == set(new.namelist())
        old_manifest = json.loads(old.read("manifest.json"))
        new_manifest = json.loads(new.read("manifest.json"))
        for key in ("format", "format_version", "app", "contents"):
            assert old_manifest[key] == new_manifest[key]
        assert json.loads(old.read("config/config.json")) == json.loads(new.read("config/config.json"))
        for index in range(2):
            name = f"golden_samples/channel_{index}.wav"
            assert old.read(name) == new.read(name)

    with zipfile.ZipFile(root / "python-default.dy") as old, zipfile.ZipFile(root / "rust-default.dy") as new:
        assert old.testzip() is None and new.testzip() is None
        assert set(old.namelist()) == set(new.namelist()) == {"manifest.json", "config/config.json"}
        old_manifest = json.loads(old.read("manifest.json"))
        new_manifest = json.loads(new.read("manifest.json"))
        for key in ("format", "format_version", "app", "contents"):
            assert old_manifest[key] == new_manifest[key]
        assert old_manifest["contents"] == {"config": True, "golden_samples": False, "ai_toolchain": False, "ai_package": False}
        old_payload = json.loads(old.read("config/config.json"))
        new_payload = json.loads(new.read("config/config.json"))
        reference = json.loads((root / "normalized.json").read_text(encoding="utf-8"))
        assert old_payload == new_payload
        assert new_payload["config"] == reference["config"]
        assert new_payload["ai_binding"] == reference["ai_binding"]
        assert new_payload["golden_sample_assets"] == {}
        assert new_payload["config"]["channels"][0]["golden_sample_path"]
        assert new_payload["config"]["channels"][0]["fft_golden_mode"] == "absolute"
        assert new_payload["ai_binding"]["enabled"] is True

    db, config, ai, packages = services(root / "target.db", root / "target-golden")
    try:
        preview = packages.inspect_package(str(rust_path))
        assert preview.contents == {"config": True, "golden_samples": True, "ai_toolchain": False, "ai_package": False}
        assert any("AI" in warning for warning in preview.warnings)
        result = packages.import_package(str(rust_path), ConfigPackageImportDecision())
        assert result.status == "created" and result.ai_binding_status == "no_ai_metadata"
        saved = config.load_config(result.config_id)
        reference = json.loads((root / "normalized.json").read_text(encoding="utf-8"))["config"]
        assert saved["fault_types"] == ["振动频率异常", "转子碰擦"]
        assert saved["manual_judgment_buttons_visible"] is True
        assert saved["selected_channels"] == [0, 1]
        assert len(saved["channels"]) == 2
        assert saved["record_duration"] == reference["record_duration"]
        assert saved["analysis_duration"] == reference["analysis_duration"]
        assert saved["result_dashboard_layout"] == reference["result_dashboard_layout"]
        for original, restored in zip(reference["channels"], saved["channels"]):
            assert Path(restored["golden_sample_path"]).read_bytes() == Path(original["golden_sample_path"]).read_bytes()
            for field in ("channel_index", "golden_sample_num_samples", "golden_sample_sample_rate", "fft_golden_mode"):
                assert restored[field] == original[field]
        assert ai.resolve_binding(result.config_id)["enabled"] is False
    finally:
        ai.shutdown()
        db.close()

    # The old importer behaves identically for both default packages: it
    # clears the absent golden bindings and modes and clears the AI binding.
    fields = (
        "golden_sample_path", "golden_sample_label", "golden_sample_source_channel",
        "golden_sample_start_sample", "golden_sample_num_samples", "golden_sample_start_ms",
        "golden_sample_duration_ms", "golden_sample_sample_rate",
    )
    for package in ("python-default.dy", "rust-default.dy"):
        name = package.removesuffix(".dy")
        db, config, ai, packages = services(root / f"{name}-target.db", root / f"{name}-golden")
        try:
            preview = packages.inspect_package(str(root / package))
            assert preview.contents == {"config": True, "golden_samples": False, "ai_toolchain": False, "ai_package": False}
            assert any("AI" in warning for warning in preview.warnings)
            result = packages.import_package(str(root / package), ConfigPackageImportDecision())
            assert result.status == "created" and result.ai_binding_status == "no_ai_metadata"
            saved = config.load_config(result.config_id)
            assert saved["fault_types"] == ["振动频率异常", "转子碰擦"]
            assert saved["manual_judgment_buttons_visible"] is True
            assert saved["selected_channels"] == [0, 1]
            for channel in saved["channels"]:
                assert all(channel[field] is None for field in fields)
                assert channel["fft_golden_mode"] == "off"
                assert channel["oct_golden_mode"] == "off"
                assert channel["fft_show_golden_overlay"] is False
                assert channel["oct_show_golden_overlay"] is False
            binding = ai.resolve_binding(result.config_id)
            assert binding["enabled"] is False and binding["toolchain_id"] is None
            assert binding["timeout_ms"] == 12_345
            assert not list((root / f"{name}-golden").rglob("*.wav"))
        finally:
            ai.shutdown()
            db.close()


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] not in {"generate", "verify"}:
        raise SystemExit("usage: config_package_legacy_fixture.py generate|verify TEMP_DIR")
    (generate if sys.argv[1] == "generate" else verify)(Path(sys.argv[2]))
