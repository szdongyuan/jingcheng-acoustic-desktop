"""Create an isolated legacy-shaped database for the optional Electron UI test."""
from __future__ import annotations

import hashlib
import json
from math import sin, tau
from pathlib import Path
import struct
import sys
import wave

root = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(root))

from peewee import SqliteDatabase
from base.utils import get_mac_address
from model.test_config_table import TestConfigTable
from model.users_table import UsersTable
from model.ai_toolchain_table import AiToolchainTable
from model.input_hardware_table import InputHardwareTable
from model.audio_data_table import AudioDataTable
from model.channel_config_table import ChannelConfigTable
from model.test_config_ai_binding_table import TestConfigAiBindingTable
from scripts.verify_rust_legacy_compat import MODELS


def main() -> None:
    mode = sys.argv[2] if len(sys.argv) == 3 else None
    golden = mode == "--golden"
    imported = mode == "--imported-audio"
    plc_limits = mode == "--plc-limits"
    if len(sys.argv) != 2 and not (golden or imported or plc_limits):
        raise SystemExit("需要一个不存在的测试数据库路径")
    path = Path(sys.argv[1]).resolve()
    if path.exists() or not path.parent.is_dir():
        raise SystemExit("测试数据库已存在或目标目录不存在")
    db = SqliteDatabase(str(path), pragmas={"foreign_keys": 1})
    db.bind(MODELS)
    db.connect()
    db.create_tables(MODELS)
    user = "fixture_admin"
    password = "fixture-password"
    digest = hashlib.sha1((get_mac_address() + user + password).encode()).hexdigest()
    UsersTable.create(user_name=user, password=digest, access_level="Admin")
    operator = "fixture_operator"
    operator_digest = hashlib.sha1((get_mac_address() + operator + password).encode()).hexdigest()
    UsersTable.create(user_name=operator, password=operator_digest, access_level="Operator")
    name = "MODEL-A" if plc_limits else "离线判定配置" if imported else "测试配置"
    config = TestConfigTable.create(config_name=name)
    toolchain = AiToolchainTable.create(toolchain_id="smoke-tool", display_name="烟测工具链", entrypoint="private-fixture-entry", package_dir="private-fixture-path", params_json='{"password":"private-fixture-value"}')
    fixture_rate = {"--golden": 44100, "--imported-audio": 16000}.get(mode, 48000)
    calibration = {
        "In1": {"binding_index": 0, "is_selected": 1, "deviation_value": "0.5"},
        "In2": {"binding_index": 1, "is_selected": 1, "deviation_value": "0"},
    }
    if imported:
        calibration["In6"] = {"binding_index": 5, "is_selected": 1, "deviation_value": "1.0"}
    hardware = InputHardwareTable.create(alias="烟测输入", device_name="Fixture input", hostapi="ASIO", samplerate=fixture_rate,
                                        channel_count=6 if imported else 2, mic_cal=json.dumps(calibration))
    if golden:
        config.input_hardware_device_id = hardware.hardware_id
        config.input_device_name = hardware.device_name
        config.input_device_hostapi = hardware.hostapi
        config.input_device_samplerate = fixture_rate
        config.record_duration = 1.0
        config.analysis_duration = 0.106
        config.analysis_window_offset_ms = 1
        config.selected_channels = "[0,1]"
        config.save()
        with wave.open(str(path.parent / "reference-source.wav"), "wb") as source:
            source.setparams((2, 2, fixture_rate, 0, "NONE", "not compressed"))
            source.writeframes(b"".join(struct.pack("<hh", -1000, 1000 + frame % 4000)
                                        for frame in range(12000)))
    if imported:
        configure_import_fixture(path.parent, config, hardware, toolchain)
    if plc_limits:
        config.selected_channels = "[5,3,0]"
        config.vibration_view_channel_index = 5
        config.save()
        for index, upper in [(5, 199.0), (0, 44.0), (3, 86.5)]:
            ChannelConfigTable.create(
                config=config, channel_index=index, spl_upper_enabled=True, spl_upper_limit=upper,
                spl_lower_enabled=index == 3, spl_lower_limit=0.0, loudness_unit="phon",
                loudness_upper_enabled=index == 3, loudness_upper_limit=60.0,
            )
    for identifier, label, barcode in (("fixture-ok", " OK ", "SN-%91"), ("fixture-ng", "NG", "SN-_92"), ("fixture-empty", None, None)):
        AudioDataTable.create(audio_data_id=identifier, file_path=str(path.parent / f"{identifier}.wav"),
                              product_model="烟测型号", sample_rate=48000,
                              record_date="2026-01-01T00:00:00+08:00", labels=label, barcode=barcode)
    db.close()


def configure_import_fixture(
    directory: Path,
    config: TestConfigTable,
    hardware: InputHardwareTable,
    toolchain: AiToolchainTable,
) -> None:
    config.input_hardware_device_id = hardware.hardware_id
    config.input_device_name = hardware.device_name
    config.input_device_hostapi = hardware.hostapi
    config.input_device_samplerate = hardware.samplerate
    config.selected_channels = "[5]"
    config.record_duration = 1.5
    config.analysis_duration = 0.4
    config.analysis_window_offset_ms = 750
    config.save()
    TestConfigTable.create(config_name="备用离线配置")
    TestConfigAiBindingTable.create(config=config, toolchain=toolchain, enabled=True)

    with wave.open(str(directory / "import-analysis.wav"), "wb") as source:
        source.setparams((3, 2, 8000, 0, "NONE", "not compressed"))
        source.writeframes(b"".join(
            struct.pack("<hhh", *(round(2000 * sin(tau * frequency * frame / 8000))
                                   for frequency in (2000 if frame < 4000 else 1000, 500, 250)))
            for frame in range(8000)
        ))
    golden_rate = int(hardware.samplerate)
    golden_samples = round(config.analysis_duration * golden_rate)
    golden_path = directory / "installation" / "data" / "golden_samples" / f"config_{config.config_id}" / "offline-reference.wav"
    golden_path.parent.mkdir(parents=True)
    with wave.open(str(golden_path), "wb") as reference:
        reference.setparams((1, 2, golden_rate, 0, "NONE", "not compressed"))
        reference.writeframes(b"".join(
            struct.pack("<h", round(2000 * sin(tau * 1000 * frame / golden_rate)))
            for frame in range(golden_samples)
        ))
    ChannelConfigTable.create(
        config=config, channel_index=5, fft_nfft=256, fft_golden_mode="delta",
        stft_nfft=512, stft_overlap=0.75, stft_color_scale_enabled=True,
        stft_color_scale_min_db=-105, stft_color_scale_max_db=-5,
        stft_score_summary_mode="percentile", stft_score_percentile=25,
        loudness_unit="sone", loudness_upper_enabled=True, loudness_upper_limit=200,
        loudness_average_upper_enabled=True, loudness_average_upper_limit=200,
        fft_band_limits=json.dumps([{"kind": "upper", "points": [
            {"freq": frequency, "limit": 100} for frequency in (900, 1100, 6000)
        ]}]),
        oct_band_limits=json.dumps([{"kind": "upper", "points": [
            {"freq": frequency, "limit": 90} for frequency in (5000, 7000)
        ]}]),
        golden_sample_path=str(golden_path), golden_sample_label="离线校验参考",
        golden_sample_source_channel=5, golden_sample_start_sample=0, golden_sample_start_ms=0,
        golden_sample_num_samples=golden_samples, golden_sample_duration_ms=400, golden_sample_sample_rate=golden_rate,
    )


if __name__ == "__main__":
    main()
