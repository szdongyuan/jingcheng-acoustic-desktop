"""Create an isolated legacy-shaped database for the optional Electron UI test."""
from __future__ import annotations

import hashlib
import json
from math import sin, tau
from pathlib import Path
import sqlite3
import struct
import sys
import wave

tests_dir = Path(__file__).resolve().parent
if str(tests_dir) not in sys.path:
    sys.path.insert(0, str(tests_dir))

from fixture_schema import LEGACY_TABLES, create_settings_tables, get_mac_address, insert_row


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
    db = sqlite3.connect(str(path))
    try:
        db.execute("PRAGMA foreign_keys=ON")
        create_settings_tables(db, LEGACY_TABLES)
        with db:
            user = "fixture_admin"
            password = "fixture-password"
            digest = hashlib.sha1((get_mac_address() + user + password).encode()).hexdigest()
            insert_row(db, "users_table", user_name=user, password=digest, access_level="Admin")
            operator = "fixture_operator"
            operator_digest = hashlib.sha1((get_mac_address() + operator + password).encode()).hexdigest()
            insert_row(db, "users_table", user_name=operator, password=operator_digest, access_level="Operator")
            name = "MODEL-A" if plc_limits else "离线判定配置" if imported else "测试配置"
            config_id = insert_row(db, "test_config_table", config_name=name)
            toolchain_id = "smoke-tool"
            insert_row(
                db, "ai_toolchain_table",
                toolchain_id=toolchain_id, display_name="烟测工具链",
                entrypoint="private-fixture-entry", package_dir="private-fixture-path",
                params_json='{"password":"private-fixture-value"}',
            )
            fixture_rate = {"--golden": 44100, "--imported-audio": 16000}.get(mode, 48000)
            calibration = {
                "In1": {"binding_index": 0, "is_selected": 1, "deviation_value": "0.5"},
                "In2": {"binding_index": 1, "is_selected": 1, "deviation_value": "0"},
            }
            if imported:
                calibration["In6"] = {"binding_index": 5, "is_selected": 1, "deviation_value": "1.0"}
            hardware_id = insert_row(
                db, "input_hardware_table",
                alias="烟测输入", device_name="Fixture input", hostapi="ASIO", samplerate=fixture_rate,
                channel_count=6 if imported else 2, mic_cal=json.dumps(calibration),
            )
            if golden:
                db.execute(
                    "UPDATE test_config_table SET input_hardware_device_id=?, input_device_name=?, "
                    "input_device_hostapi=?, input_device_samplerate=?, record_duration=?, analysis_duration=?, "
                    "analysis_window_offset_ms=?, selected_channels=? WHERE config_id=?",
                    (hardware_id, "Fixture input", "ASIO", fixture_rate, 1.0, 0.106, 1, "[0,1]", config_id),
                )
                with wave.open(str(path.parent / "reference-source.wav"), "wb") as source:
                    source.setparams((2, 2, fixture_rate, 0, "NONE", "not compressed"))
                    source.writeframes(b"".join(struct.pack("<hh", -1000, 1000 + frame % 4000)
                                                for frame in range(12000)))
            if imported:
                configure_import_fixture(db, path.parent, int(config_id), fixture_rate, toolchain_id)
            if plc_limits:
                db.execute(
                    "UPDATE test_config_table SET selected_channels=?, vibration_view_channel_index=? WHERE config_id=?",
                    ("[5,3,0]", 5, config_id),
                )
                for index, upper in [(5, 199.0), (0, 44.0), (3, 86.5)]:
                    insert_row(
                        db, "channel_config_table",
                        config_id=config_id, channel_index=index, spl_upper_enabled=True, spl_upper_limit=upper,
                        spl_lower_enabled=index == 3, spl_lower_limit=0.0, loudness_unit="phon",
                        loudness_upper_enabled=index == 3, loudness_upper_limit=60.0,
                    )
            for identifier, label, barcode in (("fixture-ok", " OK ", "SN-%91"), ("fixture-ng", "NG", "SN-_92"), ("fixture-empty", None, None)):
                insert_row(
                    db, "audio_data_table",
                    audio_data_id=identifier, file_path=str(path.parent / f"{identifier}.wav"),
                    product_model="烟测型号", sample_rate=48000,
                    record_date="2026-01-01T00:00:00+08:00", labels=label, barcode=barcode,
                )
    finally:
        db.close()


def configure_import_fixture(
    db: sqlite3.Connection,
    directory: Path,
    config_id: int,
    hardware_samplerate: int,
    toolchain_id: str,
) -> None:
    analysis_duration = 0.4
    db.execute(
        "UPDATE test_config_table SET input_hardware_device_id=?, input_device_name=?, input_device_hostapi=?, "
        "input_device_samplerate=?, selected_channels=?, record_duration=?, analysis_duration=?, "
        "analysis_window_offset_ms=? WHERE config_id=?",
        (1, "Fixture input", "ASIO", hardware_samplerate, "[5]", 1.5, analysis_duration, 750, config_id),
    )
    insert_row(db, "test_config_table", config_name="备用离线配置")
    insert_row(db, "test_config_ai_binding_table", config_id=config_id, toolchain_id=toolchain_id, enabled=True)

    with wave.open(str(directory / "import-analysis.wav"), "wb") as source:
        source.setparams((3, 2, 8000, 0, "NONE", "not compressed"))
        source.writeframes(b"".join(
            struct.pack("<hhh", *(round(2000 * sin(tau * frequency * frame / 8000))
                                   for frequency in (2000 if frame < 4000 else 1000, 500, 250)))
            for frame in range(8000)
        ))
    golden_rate = int(hardware_samplerate)
    golden_samples = round(analysis_duration * golden_rate)
    golden_path = directory / "installation" / "data" / "golden_samples" / f"config_{config_id}" / "offline-reference.wav"
    golden_path.parent.mkdir(parents=True)
    with wave.open(str(golden_path), "wb") as reference:
        reference.setparams((1, 2, golden_rate, 0, "NONE", "not compressed"))
        reference.writeframes(b"".join(
            struct.pack("<h", round(2000 * sin(tau * 1000 * frame / golden_rate)))
            for frame in range(golden_samples)
        ))
    insert_row(
        db, "channel_config_table",
        config_id=config_id, channel_index=5, fft_nfft=256, fft_golden_mode="delta",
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
