"""Stdlib-only SQLite fixture schema, defaults, and Win32 MAC lookup."""

from __future__ import annotations

import ctypes
from ctypes import wintypes
from datetime import datetime, timedelta, timezone
import sqlite3
import socket
from typing import Iterable


RUN_PERSISTENCE_APPLICATION_ID = 1245924688
RUN_PERSISTENCE_USER_VERSION = 3
_NOW_SENTINEL = "__NOW_STR__"
_TZ8 = timezone(timedelta(hours=8))

CONFIG_TABLES = ('plc_table', 'plc_field_offset_table', 'plc_torque_config_table', 'torque_rule_table', 'test_config_table', 'channel_config_table', 'ai_toolchain_table', 'test_config_ai_binding_table', 'managed_audio_input_table', 'malfunction_type_table', 'users_table', 'system_info_table')
LEGACY_TABLES = ('plc_table', 'test_config_table', 'channel_config_table', 'ai_toolchain_table', 'test_config_ai_binding_table', 'ai_execution_table', 'device_table', 'input_hardware_table', 'audio_data_table', 'historical_metric_cache_table', 'plc_field_offset_table', 'users_table', 'system_info_table', 'training_model_table')
RUN_TABLES = ('run', 'audio', 'analysis_attempt')
AUTO_PKS = {'plc_table': 'id', 'torque_rule_table': 'id', 'test_config_table': 'config_id', 'channel_config_table': 'channel_config_id', 'test_config_ai_binding_table': 'binding_id', 'input_hardware_table': 'hardware_id', 'historical_metric_cache_table': 'cache_id', 'users_table': 'user_id', 'managed_audio_input_table': 'hardware_id', 'malfunction_type_table': 'id'}

SETTINGS_DDL = {
    "ai_execution_table": [
        "CREATE TABLE \"ai_execution_table\" (\"request_id\" TEXT NOT NULL PRIMARY KEY, \"test_run_id\" TEXT NOT NULL, \"config_id\" INTEGER NOT NULL, \"toolchain_id\" TEXT NOT NULL, \"module_status\" TEXT NOT NULL, \"started_time\" TEXT, \"finished_time\" TEXT, \"duration_ms\" INTEGER, \"exit_code\" INTEGER, \"error_summary\" TEXT, \"stdout_excerpt\" TEXT, \"stderr_excerpt\" TEXT, \"toolchain_name\" TEXT, \"toolchain_version\" TEXT, \"protocol_version\" INTEGER NOT NULL, \"window_overridden\" INTEGER NOT NULL, \"default_window_offset_ms\" INTEGER NOT NULL, \"default_window_duration_ms\" INTEGER NOT NULL, \"final_window_offset_ms\" INTEGER NOT NULL, \"final_window_duration_ms\" INTEGER NOT NULL, \"is_current_effective\" INTEGER NOT NULL, \"ai_label\" TEXT, \"score\" REAL, \"summary\" TEXT, \"confidence\" REAL, \"extra_json\" TEXT, \"artifacts_json\" TEXT, \"raw_response_json\" TEXT, \"request_json_path\" TEXT, \"response_json_path\" TEXT, \"artifacts_dir\" TEXT)",
        "CREATE INDEX \"aiexecutiontable_test_run_id\" ON \"ai_execution_table\" (\"test_run_id\")"
    ],
    "ai_toolchain_table": [
        "CREATE TABLE \"ai_toolchain_table\" (\"toolchain_id\" TEXT NOT NULL PRIMARY KEY, \"display_name\" TEXT NOT NULL, \"version\" TEXT NOT NULL, \"entrypoint\" TEXT NOT NULL, \"package_dir\" TEXT NOT NULL, \"protocol_version\" INTEGER NOT NULL, \"execution_mode\" TEXT NOT NULL DEFAULT 'resident_process', \"default_timeout_ms\" INTEGER NOT NULL, \"params_json\" TEXT NOT NULL DEFAULT '{}', \"enabled\" INTEGER NOT NULL, \"description\" TEXT NOT NULL, \"created_time\" TEXT NOT NULL, \"updated_time\" TEXT NOT NULL)"
    ],
    "audio_data_table": [
        "CREATE TABLE \"audio_data_table\" (\"audio_data_id\" TEXT NOT NULL PRIMARY KEY, \"file_path\" TEXT NOT NULL, \"product_model\" TEXT NOT NULL, \"sample_rate\" INTEGER NOT NULL, \"record_date\" TEXT NOT NULL, \"labels\" TEXT, \"label_source\" TEXT, \"barcode\" TEXT, \"analyse_config\" TEXT, \"config_content\" TEXT)",
        "CREATE UNIQUE INDEX \"audiodatatable_file_path\" ON \"audio_data_table\" (\"file_path\")"
    ],
    "plc_table": [
        "CREATE TABLE \"plc_table\" (\"id\" INTEGER NOT NULL PRIMARY KEY, \"plc_name\" TEXT, \"plc_ip\" TEXT, \"plc_rack\" INTEGER, \"plc_slot\" INTEGER, \"plc_db_number\" INTEGER, \"plc_poll_interval_ms\" INTEGER, \"plc_reconnect_interval_ms\" INTEGER, \"plc_open_state\" INTEGER)"
    ],
    "test_config_table": [
        "CREATE TABLE \"test_config_table\" (\"config_id\" INTEGER NOT NULL PRIMARY KEY, \"config_name\" TEXT NOT NULL, \"record_duration\" REAL NOT NULL, \"analysis_duration\" REAL NOT NULL, \"allow_incomplete_recording_analysis\" INTEGER NOT NULL, \"scan_triggers_test\" INTEGER NOT NULL, \"plc_id\" INTEGER, \"plc_device_key\" TEXT, \"plc_device_label\" TEXT, \"created_time\" TEXT NOT NULL, \"updated_time\" TEXT NOT NULL, \"input_hardware_device_id\" INTEGER, \"input_device_name\" TEXT, \"input_device_hostapi\" TEXT, \"input_device_samplerate\" REAL, \"output_device_name\" TEXT, \"output_device_hostapi\" TEXT, \"output_device_samplerate\" REAL, \"selected_channels\" TEXT NOT NULL, \"fault_types_json\" TEXT NOT NULL DEFAULT '[]', \"manual_judgment_buttons_visible\" INTEGER NOT NULL DEFAULT 0, \"vibration_view_channel_index\" INTEGER, \"result_dashboard_layout\" TEXT, \"analysis_window_offset_ms\" INTEGER NOT NULL, \"monitor_channel_index\" INTEGER, \"monitor_gain_db\" REAL, \"current_meter_enabled\" INTEGER NOT NULL, \"current_meter_source\" TEXT NOT NULL, \"current_meter_host\" TEXT, \"current_meter_port\" INTEGER NOT NULL, \"current_meter_unit_id\" INTEGER NOT NULL, \"current_meter_register_type\" TEXT NOT NULL, \"current_meter_register_address\" INTEGER NOT NULL, \"current_meter_register_count\" INTEGER NOT NULL, \"current_meter_data_type\" TEXT NOT NULL, \"current_meter_byte_order\" TEXT NOT NULL, \"current_meter_word_order\" TEXT NOT NULL, \"current_meter_scale\" REAL NOT NULL, \"current_meter_offset\" REAL NOT NULL, \"current_meter_poll_interval_ms\" INTEGER NOT NULL, \"current_meter_timeout_ms\" INTEGER NOT NULL, FOREIGN KEY (\"plc_id\") REFERENCES \"plc_table\" (\"id\") ON DELETE SET NULL)",
        "CREATE UNIQUE INDEX \"testconfigtable_config_name\" ON \"test_config_table\" (\"config_name\")",
        "CREATE INDEX \"testconfigtable_plc_id\" ON \"test_config_table\" (\"plc_id\")"
    ],
    "channel_config_table": [
        "CREATE TABLE \"channel_config_table\" (\"channel_config_id\" INTEGER NOT NULL PRIMARY KEY, \"config_id\" INTEGER NOT NULL, \"channel_index\" INTEGER NOT NULL, \"stft_nfft\" INTEGER NOT NULL, \"fft_nfft\" INTEGER NOT NULL, \"stft_overlap\" REAL NOT NULL, \"stft_color_scale_enabled\" INTEGER NOT NULL, \"stft_color_scale_min_db\" REAL NOT NULL, \"stft_color_scale_max_db\" REAL NOT NULL, \"stft_score_enabled\" INTEGER NOT NULL, \"stft_score_summary_mode\" TEXT NOT NULL, \"stft_score_percentile\" REAL NOT NULL, \"stft_score_loudness_reference_sone\" REAL NOT NULL, \"stft_score_modulation_reference\" REAL NOT NULL, \"stft_score_harmonic_ratio_reference\" REAL NOT NULL, \"stft_score_frequency_instability_reference\" REAL NOT NULL, \"stft_score_harmonic_start_order\" INTEGER NOT NULL, \"stft_score_harmonic_end_order\" INTEGER NOT NULL, \"spl_weighting\" TEXT NOT NULL, \"spl_time_constant\" REAL NOT NULL, \"spl_lower_enabled\" INTEGER NOT NULL, \"spl_upper_enabled\" INTEGER NOT NULL, \"spl_upper_limit\" REAL NOT NULL, \"spl_lower_limit\" REAL NOT NULL, \"spl_average_lower_enabled\" INTEGER NOT NULL, \"spl_average_lower_limit\" REAL NOT NULL, \"spl_average_upper_enabled\" INTEGER NOT NULL, \"spl_average_upper_limit\" REAL NOT NULL, \"loudness_unit\" TEXT NOT NULL, \"loudness_lower_enabled\" INTEGER NOT NULL, \"loudness_upper_enabled\" INTEGER NOT NULL, \"loudness_lower_limit\" REAL NOT NULL, \"loudness_upper_limit\" REAL NOT NULL, \"loudness_average_lower_enabled\" INTEGER NOT NULL, \"loudness_average_lower_limit\" REAL NOT NULL, \"loudness_average_upper_enabled\" INTEGER NOT NULL, \"loudness_average_upper_limit\" REAL NOT NULL, \"fft_x_axis_scale\" TEXT NOT NULL, \"fft_weighting\" TEXT NOT NULL, \"fft_band_limits\" TEXT NOT NULL, \"oct_weighting\" TEXT NOT NULL, \"oct_band_limits\" TEXT NOT NULL, \"ai_config\" TEXT NOT NULL, \"golden_sample_path\" TEXT, \"golden_sample_label\" TEXT, \"golden_sample_source_channel\" INTEGER, \"golden_sample_start_sample\" INTEGER, \"golden_sample_num_samples\" INTEGER, \"golden_sample_start_ms\" INTEGER, \"golden_sample_duration_ms\" INTEGER, \"golden_sample_sample_rate\" REAL, \"fft_golden_mode\" TEXT NOT NULL, \"fft_show_golden_overlay\" INTEGER NOT NULL, \"oct_golden_mode\" TEXT NOT NULL, \"oct_show_golden_overlay\" INTEGER NOT NULL, FOREIGN KEY (\"config_id\") REFERENCES \"test_config_table\" (\"config_id\") ON DELETE CASCADE)",
        "CREATE INDEX \"channelconfigtable_config_id\" ON \"channel_config_table\" (\"config_id\")",
        "CREATE UNIQUE INDEX \"channelconfigtable_config_id_channel_index\" ON \"channel_config_table\" (\"config_id\", \"channel_index\")"
    ],
    "device_table": [
        "CREATE TABLE \"device_table\" (\"id\" INTEGER NOT NULL PRIMARY KEY CHECK (id = 1), \"input_selected_device_id\" INTEGER, \"input_selected_device_name\" TEXT, \"input_selected_device_type\" TEXT, \"input_selected_device_samplerate\" TEXT, \"input_channel_count\" TEXT, \"output_selected_device_id\" INTEGER, \"output_selected_device_name\" TEXT, \"output_selected_device_type\" TEXT, \"output_selected_device_samplerate\" TEXT, \"output_channel_count\" TEXT, \"mic_cal\" TEXT)"
    ],
    "historical_metric_cache_table": [
        "CREATE TABLE \"historical_metric_cache_table\" (\"cache_id\" INTEGER NOT NULL PRIMARY KEY, \"audio_data_id\" TEXT NOT NULL, \"file_path\" TEXT NOT NULL, \"file_size\" INTEGER NOT NULL, \"file_mtime_ns\" INTEGER NOT NULL, \"record_date\" TEXT NOT NULL, \"product_model\" TEXT NOT NULL, \"barcode\" TEXT, \"label\" TEXT, \"label_source\" TEXT, \"analyse_config\" TEXT, \"config_hash\" TEXT NOT NULL, \"calibration_hash\" TEXT NOT NULL, \"algorithm_version\" TEXT NOT NULL, \"channel_index\" INTEGER NOT NULL, \"channel_label\" TEXT NOT NULL, \"metric_key\" TEXT NOT NULL, \"metric_label\" TEXT NOT NULL, \"metric_value\" REAL, \"metric_unit\" TEXT NOT NULL, \"status\" TEXT NOT NULL, \"error_message\" TEXT, \"computed_at\" TEXT NOT NULL)",
        "CREATE INDEX \"historicalmetriccachetable_audio_data_id\" ON \"historical_metric_cache_table\" (\"audio_data_id\")",
        "CREATE UNIQUE INDEX \"historicalmetriccachetable_audio_data_id_config_hash_alg_3396868\" ON \"historical_metric_cache_table\" (\"audio_data_id\", \"config_hash\", \"algorithm_version\", \"channel_index\", \"metric_key\")",
        "CREATE INDEX \"historicalmetriccachetable_product_model_record_date\" ON \"historical_metric_cache_table\" (\"product_model\", \"record_date\")",
        "CREATE INDEX \"historicalmetriccachetable_metric_key_status\" ON \"historical_metric_cache_table\" (\"metric_key\", \"status\")"
    ],
    "input_hardware_table": [
        "CREATE TABLE \"input_hardware_table\" (\"hardware_id\" INTEGER NOT NULL PRIMARY KEY, \"alias\" TEXT NOT NULL, \"device_name\" TEXT NOT NULL, \"hostapi\" TEXT NOT NULL, \"samplerate\" REAL NOT NULL, \"channel_count\" INTEGER NOT NULL, \"mic_cal\" TEXT NOT NULL, \"created_time\" TEXT NOT NULL, \"updated_time\" TEXT NOT NULL)",
        "CREATE UNIQUE INDEX \"inputhardwaretable_alias\" ON \"input_hardware_table\" (\"alias\")",
        "CREATE UNIQUE INDEX \"inputhardwaretable_device_name_hostapi_samplerate_channel_count\" ON \"input_hardware_table\" (\"device_name\", \"hostapi\", \"samplerate\", \"channel_count\")"
    ],
    "malfunction_type_table": [
        "CREATE TABLE \"malfunction_type_table\" (\"id\" INTEGER NOT NULL PRIMARY KEY, \"malfunction_number\" TEXT NOT NULL, \"malfunction_name\" TEXT NOT NULL, \"malfunction_notes\" TEXT)"
    ],
    "managed_audio_input_table": [
        "CREATE TABLE \"managed_audio_input_table\" (\"hardware_id\" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, \"alias\" TEXT NOT NULL, \"hardware_revision\" INTEGER NOT NULL CHECK (hardware_revision >= 1), \"stable_backend_uid\" TEXT, \"descriptor_device_name\" TEXT NOT NULL, \"descriptor_hostapi_name\" TEXT NOT NULL, \"descriptor_sample_rate_hz\" REAL NOT NULL CHECK (descriptor_sample_rate_hz > 0), \"descriptor_input_channels\" INTEGER NOT NULL CHECK (descriptor_input_channels >= 1 AND descriptor_input_channels <= 508), \"calibration_revision\" INTEGER NOT NULL CHECK (calibration_revision >= 0), \"calibration_json\" TEXT NOT NULL, \"created_time\" TEXT NOT NULL, \"updated_time\" TEXT NOT NULL)",
        "CREATE UNIQUE INDEX \"managedaudioinputtable_alias\" ON \"managed_audio_input_table\" (\"alias\")",
        "CREATE UNIQUE INDEX \"managedaudioinputtable_stable_backend_uid\" ON \"managed_audio_input_table\" (\"stable_backend_uid\")"
    ],
    "plc_field_offset_table": [
        "CREATE TABLE \"plc_field_offset_table\" (\"plc_id\" INTEGER NOT NULL PRIMARY KEY, \"start_signal_offset\" TEXT, \"current_value_offset\" TEXT, \"rotation_speed_offset\" TEXT, \"sn_code_offset\" TEXT, \"product_model_offset\" TEXT, \"res_testing_signal_offset\" TEXT, \"res_finish_signal_offset\" TEXT, \"res_error_code_offset\" TEXT, \"res_sn_code_offset\" TEXT, \"res_result_offset\" TEXT, \"res_score_offset\" TEXT, \"res_spl_offset\" TEXT, \"res_loudness_offset\" TEXT, \"res_vibrate_data_offset\" TEXT, \"res_ai_score_offset\" TEXT, \"res_product_model_offset\" TEXT, \"res_spl_limit_up_offset\" TEXT, \"res_spl_limit_down_offset\" TEXT, \"res_loudness_limit_up_offset\" TEXT, \"res_loudness_limit_down_offset\" TEXT, \"res_vibrate_limit_up_offset\" TEXT, \"res_vibrate_limit_down_offset\" TEXT, \"res_ai_score_limit_down_offset\" TEXT)"
    ],
    "plc_torque_config_table": [
        "CREATE TABLE \"plc_torque_config_table\" (\"plc_id\" INTEGER NOT NULL PRIMARY KEY, \"torque_offset\" TEXT, \"enabled\" INTEGER NOT NULL DEFAULT 0, \"updated_time\" TEXT NOT NULL DEFAULT '')"
    ],
    "torque_rule_table": [
        "CREATE TABLE \"torque_rule_table\" (\"id\" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, \"rule_type\" TEXT NOT NULL, \"match_value\" TEXT NOT NULL, \"torque_value\" REAL NOT NULL, \"updated_time\" TEXT NOT NULL DEFAULT '')",
        "CREATE UNIQUE INDEX \"torqueruletable_rule_type_match_value\" ON \"torque_rule_table\" (\"rule_type\", \"match_value\")"
    ],
    "system_info_table": [
        "CREATE TABLE \"system_info_table\" (\"name\" TEXT NOT NULL PRIMARY KEY, \"value\" TEXT)"
    ],
    "test_config_ai_binding_table": [
        "CREATE TABLE \"test_config_ai_binding_table\" (\"binding_id\" INTEGER NOT NULL PRIMARY KEY, \"config_id\" INTEGER NOT NULL, \"enabled\" INTEGER NOT NULL, \"toolchain_id\" TEXT, \"timeout_ms\" INTEGER, \"params_json\" TEXT NOT NULL, \"updated_time\" TEXT NOT NULL, FOREIGN KEY (\"config_id\") REFERENCES \"test_config_table\" (\"config_id\") ON DELETE CASCADE, FOREIGN KEY (\"toolchain_id\") REFERENCES \"ai_toolchain_table\" (\"toolchain_id\") ON DELETE SET NULL)",
        "CREATE UNIQUE INDEX \"testconfigaibindingtable_config_id\" ON \"test_config_ai_binding_table\" (\"config_id\")",
        "CREATE INDEX \"testconfigaibindingtable_toolchain_id\" ON \"test_config_ai_binding_table\" (\"toolchain_id\")"
    ],
    "training_model_table": [
        "CREATE TABLE \"training_model_table\" (\"model_id\" TEXT NOT NULL PRIMARY KEY, \"model_name\" TEXT NOT NULL, \"model_path\" TEXT NOT NULL, \"config_path\" TEXT NOT NULL, \"input_dim\" TEXT NOT NULL, \"output_dim\" INTEGER NOT NULL, \"accuracy\" REAL, \"update_date\" TEXT NOT NULL, \"model_description\" TEXT)",
        "CREATE UNIQUE INDEX \"trainingmodeltable_model_name\" ON \"training_model_table\" (\"model_name\")",
        "CREATE UNIQUE INDEX \"trainingmodeltable_model_path\" ON \"training_model_table\" (\"model_path\")"
    ],
    "users_table": [
        "CREATE TABLE \"users_table\" (\"user_id\" INTEGER NOT NULL PRIMARY KEY, \"user_name\" TEXT NOT NULL, \"password\" TEXT NOT NULL, \"access_level\" TEXT NOT NULL, \"user_created_time\" TEXT, \"user_updated_time\" TEXT)",
        "CREATE UNIQUE INDEX \"userstable_user_name\" ON \"users_table\" (\"user_name\")"
    ]
}

RUN_DDL = {
    "analysis_attempt": [
        "CREATE TABLE \"analysis_attempt\" (\"attempt_id\" TEXT NOT NULL PRIMARY KEY, \"run_id\" TEXT NOT NULL, \"audio_id\" TEXT NOT NULL, \"attempt_kind\" TEXT NOT NULL, \"state\" TEXT NOT NULL, \"judgment\" TEXT, \"result_payload_json\" TEXT, \"error_code\" TEXT, \"error_summary\" TEXT, \"queued_at\" TEXT NOT NULL, \"started_at\" TEXT, \"terminal_at\" TEXT, \"updated_at\" TEXT NOT NULL, FOREIGN KEY (run_id) REFERENCES run(run_id) ON DELETE RESTRICT, FOREIGN KEY (audio_id, run_id) REFERENCES audio(audio_id, run_id) ON DELETE RESTRICT, CHECK (attempt_kind IN ('INITIAL', 'REANALYSIS')), CHECK (state IN ('QUEUED', 'RUNNING', 'SUCCEEDED', 'NO_RESULT', 'FAILED', 'CANCELED', 'INTERRUPTED')), CHECK (judgment IS NULL OR judgment IN ('PASS', 'FAIL')), CHECK (result_payload_json IS NULL OR json_valid(result_payload_json)), CHECK ((state = 'QUEUED' AND started_at IS NULL AND terminal_at IS NULL AND judgment IS NULL AND result_payload_json IS NULL AND error_code IS NULL) OR (state = 'RUNNING' AND started_at IS NOT NULL AND terminal_at IS NULL AND judgment IS NULL AND result_payload_json IS NULL AND error_code IS NULL) OR (state = 'SUCCEEDED' AND started_at IS NOT NULL AND terminal_at IS NOT NULL AND judgment IS NOT NULL AND result_payload_json IS NOT NULL AND error_code IS NULL) OR (state = 'NO_RESULT' AND started_at IS NOT NULL AND terminal_at IS NOT NULL AND judgment IS NULL AND error_code IS NOT NULL) OR (state IN ('FAILED', 'CANCELED', 'INTERRUPTED') AND terminal_at IS NOT NULL AND judgment IS NULL AND error_code IS NOT NULL)))",
        "CREATE UNIQUE INDEX \"uq_attempt_initial_per_run\" ON \"analysis_attempt\" (\"run_id\") WHERE attempt_kind = 'INITIAL'"
    ],
    "audio": [
        "CREATE TABLE \"audio\" (\"audio_id\" TEXT NOT NULL PRIMARY KEY, \"save_job_id\" TEXT NOT NULL, \"run_id\" TEXT NOT NULL, \"source_kind\" TEXT NOT NULL, \"source_identity\" TEXT NOT NULL, \"content_revision\" INTEGER NOT NULL, \"final_path\" TEXT NOT NULL COLLATE NOCASE, \"container_format\" TEXT NOT NULL, \"sample_rate_hz\" INTEGER NOT NULL, \"channel_count\" INTEGER NOT NULL, \"frame_count\" INTEGER NOT NULL, \"duration_ms\" INTEGER NOT NULL, \"byte_size\" INTEGER NOT NULL, \"closed_verified_at\" TEXT NOT NULL, \"created_at\" TEXT NOT NULL, FOREIGN KEY (run_id) REFERENCES run(run_id) ON DELETE RESTRICT, CHECK (source_kind IN ('CAPTURED_AUDIO', 'IMPORTED_SOURCE')), CHECK (length(trim(source_identity)) > 0), CHECK (typeof(content_revision) = 'integer' AND content_revision > 0), CHECK (container_format IN ('WAV_PCM', 'WAV_IEEE_FLOAT')), CHECK (sample_rate_hz > 0), CHECK (channel_count > 0), CHECK (frame_count > 0), CHECK (duration_ms > 0), CHECK (byte_size > 0))",
        "CREATE UNIQUE INDEX \"audiotable_save_job_id\" ON \"audio\" (\"save_job_id\")",
        "CREATE UNIQUE INDEX \"audiotable_run_id\" ON \"audio\" (\"run_id\")",
        "CREATE UNIQUE INDEX \"audiotable_final_path\" ON \"audio\" (\"final_path\")",
        "CREATE UNIQUE INDEX \"audiotable_audio_id_run_id\" ON \"audio\" (\"audio_id\", \"run_id\")"
    ],
    "run": [
        "CREATE TABLE \"run\" (\"run_id\" TEXT NOT NULL PRIMARY KEY, \"ingress_kind\" TEXT NOT NULL, \"trigger_source\" TEXT NOT NULL, \"config_id\" INTEGER NOT NULL, \"hardware_id\" INTEGER, \"imported_source_identity\" TEXT, \"imported_source_path\" TEXT, \"imported_expected_frame_count\" INTEGER, \"causal_revision\" INTEGER NOT NULL, \"config_snapshot_json\" TEXT NOT NULL, \"hardware_snapshot_json\" TEXT NOT NULL, \"calibration_snapshot_json\" TEXT NOT NULL, \"current_trace_json\" TEXT, \"state\" TEXT NOT NULL, \"judgment\" TEXT, \"judgment_source\" TEXT NOT NULL, \"fault_type\" TEXT, \"manual_judgment_revision\" INTEGER, \"judged_at\" TEXT, \"terminal_code\" TEXT, \"terminal_summary\" TEXT, \"accepted_at\" TEXT NOT NULL, \"terminal_at\" TEXT, \"updated_at\" TEXT NOT NULL, CHECK (ingress_kind IN ('CAPTURED', 'IMPORTED')), CHECK (trigger_source IN ('PLC', 'MANUAL', 'SCANNER', 'IMPORT')), CHECK (state IN ('ACTIVE', 'SUCCEEDED', 'NO_RESULT', 'FAILED', 'CANCELED', 'INTERRUPTED')), CHECK (judgment IS NULL OR judgment IN ('PASS', 'FAIL')), CHECK (judgment_source IN ('NONE', 'AUTOMATIC', 'MANUAL')), CHECK (ingress_kind <> 'CAPTURED' OR hardware_id IS NOT NULL), CHECK ((ingress_kind = 'IMPORTED' AND trigger_source = 'IMPORT') OR (ingress_kind <> 'IMPORTED' AND trigger_source <> 'IMPORT')), CHECK (json_valid(config_snapshot_json) AND json_type(config_snapshot_json) = 'object'), CHECK (json_valid(hardware_snapshot_json) AND json_type(hardware_snapshot_json) = 'object'), CHECK (json_valid(calibration_snapshot_json) AND json_type(calibration_snapshot_json) = 'object'), CHECK ((state = 'ACTIVE' AND terminal_at IS NULL AND terminal_code IS NULL AND terminal_summary IS NULL AND judgment_source = 'NONE') OR (state <> 'ACTIVE' AND terminal_at IS NOT NULL AND terminal_code IS NOT NULL)), CHECK ((judgment_source = 'NONE' AND judgment IS NULL AND judged_at IS NULL) OR (judgment_source <> 'NONE' AND judgment IS NOT NULL AND judged_at IS NOT NULL)), CHECK ((judgment_source = 'MANUAL' AND manual_judgment_revision IS NOT NULL AND typeof(manual_judgment_revision) = 'integer' AND manual_judgment_revision > 0) OR (judgment_source <> 'MANUAL' AND manual_judgment_revision IS NULL AND fault_type IS NULL)), CHECK (fault_type IS NULL OR (judgment_source = 'MANUAL' AND judgment = 'FAIL')), CHECK (current_trace_json IS NULL OR (json_valid(current_trace_json) AND json_type(current_trace_json) = 'object')), CHECK ((ingress_kind = 'CAPTURED' AND imported_source_identity IS NULL AND imported_source_path IS NULL AND imported_expected_frame_count IS NULL) OR (ingress_kind = 'IMPORTED' AND imported_source_identity IS NOT NULL AND imported_source_path IS NOT NULL AND length(trim(imported_source_identity)) > 0 AND length(trim(imported_source_path)) > 0 AND typeof(imported_expected_frame_count) = 'integer' AND imported_expected_frame_count > 0)), CHECK (typeof(causal_revision) = 'integer' AND causal_revision >= 0))"
    ]
}

TABLE_DEFAULTS = {
    "plc_table": {
        "id": None,
        "plc_name": None,
        "plc_ip": None,
        "plc_rack": None,
        "plc_slot": None,
        "plc_db_number": None,
        "plc_poll_interval_ms": 50,
        "plc_reconnect_interval_ms": None,
        "plc_open_state": None
    },
    "test_config_table": {
        "config_id": None,
        "config_name": None,
        "record_duration": 5.0,
        "analysis_duration": 3.0,
        "allow_incomplete_recording_analysis": False,
        "scan_triggers_test": False,
        "plc_id": None,
        "plc_device_key": None,
        "plc_device_label": None,
        "created_time": "__NOW_STR__",
        "updated_time": "__NOW_STR__",
        "input_hardware_device_id": None,
        "input_device_name": None,
        "input_device_hostapi": None,
        "input_device_samplerate": None,
        "output_device_name": None,
        "output_device_hostapi": None,
        "output_device_samplerate": None,
        "selected_channels": "[]",
        "fault_types_json": "[]",
        "manual_judgment_buttons_visible": False,
        "vibration_view_channel_index": None,
        "result_dashboard_layout": None,
        "analysis_window_offset_ms": 0,
        "monitor_channel_index": None,
        "monitor_gain_db": None,
        "current_meter_enabled": False,
        "current_meter_source": "modbus_tcp",
        "current_meter_host": None,
        "current_meter_port": 502,
        "current_meter_unit_id": 1,
        "current_meter_register_type": "input",
        "current_meter_register_address": 0,
        "current_meter_register_count": 1,
        "current_meter_data_type": "uint16",
        "current_meter_byte_order": "big",
        "current_meter_word_order": "big",
        "current_meter_scale": 0.001,
        "current_meter_offset": 0.0,
        "current_meter_poll_interval_ms": 200,
        "current_meter_timeout_ms": 1000
    },
    "channel_config_table": {
        "channel_config_id": None,
        "config_id": None,
        "channel_index": None,
        "stft_nfft": 1024,
        "fft_nfft": 4096,
        "stft_overlap": 0.5,
        "stft_color_scale_enabled": False,
        "stft_color_scale_min_db": -120.0,
        "stft_color_scale_max_db": 0.0,
        "stft_score_enabled": True,
        "stft_score_summary_mode": "percentile",
        "stft_score_percentile": 10.0,
        "stft_score_loudness_reference_sone": 10.0,
        "stft_score_modulation_reference": 0.2,
        "stft_score_harmonic_ratio_reference": 0.25,
        "stft_score_frequency_instability_reference": 0.05,
        "stft_score_harmonic_start_order": 2,
        "stft_score_harmonic_end_order": 100,
        "spl_weighting": "A",
        "spl_time_constant": 0.125,
        "spl_lower_enabled": False,
        "spl_upper_enabled": False,
        "spl_upper_limit": 85.0,
        "spl_lower_limit": 40.0,
        "spl_average_lower_enabled": False,
        "spl_average_lower_limit": 40.0,
        "spl_average_upper_enabled": False,
        "spl_average_upper_limit": 85.0,
        "loudness_unit": "sone",
        "loudness_lower_enabled": False,
        "loudness_upper_enabled": False,
        "loudness_lower_limit": 0.0,
        "loudness_upper_limit": 60.0,
        "loudness_average_lower_enabled": False,
        "loudness_average_lower_limit": 0.0,
        "loudness_average_upper_enabled": False,
        "loudness_average_upper_limit": 60.0,
        "fft_x_axis_scale": "linear",
        "fft_weighting": "Z",
        "fft_band_limits": "[]",
        "oct_weighting": "A",
        "oct_band_limits": "[]",
        "ai_config": "{}",
        "golden_sample_path": None,
        "golden_sample_label": None,
        "golden_sample_source_channel": None,
        "golden_sample_start_sample": None,
        "golden_sample_num_samples": None,
        "golden_sample_start_ms": None,
        "golden_sample_duration_ms": None,
        "golden_sample_sample_rate": None,
        "fft_golden_mode": "off",
        "fft_show_golden_overlay": False,
        "oct_golden_mode": "off",
        "oct_show_golden_overlay": False
    },
    "ai_toolchain_table": {
        "toolchain_id": None,
        "display_name": None,
        "version": "",
        "entrypoint": None,
        "package_dir": None,
        "protocol_version": 1,
        "execution_mode": "resident_process",
        "default_timeout_ms": 30000,
        "params_json": "{}",
        "enabled": True,
        "description": "",
        "created_time": "__NOW_STR__",
        "updated_time": "__NOW_STR__"
    },
    "test_config_ai_binding_table": {
        "binding_id": None,
        "config_id": None,
        "enabled": False,
        "toolchain_id": None,
        "timeout_ms": None,
        "params_json": "{}",
        "updated_time": "__NOW_STR__"
    },
    "ai_execution_table": {
        "request_id": None,
        "test_run_id": None,
        "config_id": None,
        "toolchain_id": None,
        "module_status": None,
        "started_time": None,
        "finished_time": None,
        "duration_ms": None,
        "exit_code": None,
        "error_summary": None,
        "stdout_excerpt": None,
        "stderr_excerpt": None,
        "toolchain_name": None,
        "toolchain_version": None,
        "protocol_version": 1,
        "window_overridden": False,
        "default_window_offset_ms": 0,
        "default_window_duration_ms": 0,
        "final_window_offset_ms": 0,
        "final_window_duration_ms": 0,
        "is_current_effective": False,
        "ai_label": None,
        "score": None,
        "summary": None,
        "confidence": None,
        "extra_json": None,
        "artifacts_json": None,
        "raw_response_json": None,
        "request_json_path": None,
        "response_json_path": None,
        "artifacts_dir": None
    },
    "device_table": {
        "id": None,
        "input_selected_device_id": None,
        "input_selected_device_name": None,
        "input_selected_device_type": None,
        "input_selected_device_samplerate": None,
        "input_channel_count": None,
        "output_selected_device_id": None,
        "output_selected_device_name": None,
        "output_selected_device_type": None,
        "output_selected_device_samplerate": None,
        "output_channel_count": None,
        "mic_cal": None
    },
    "input_hardware_table": {
        "hardware_id": None,
        "alias": None,
        "device_name": None,
        "hostapi": None,
        "samplerate": None,
        "channel_count": None,
        "mic_cal": "{}",
        "created_time": "__NOW_STR__",
        "updated_time": "__NOW_STR__"
    },
    "audio_data_table": {
        "audio_data_id": None,
        "file_path": None,
        "product_model": None,
        "sample_rate": None,
        "record_date": None,
        "labels": None,
        "label_source": None,
        "barcode": None,
        "analyse_config": None,
        "config_content": None
    },
    "historical_metric_cache_table": {
        "cache_id": None,
        "audio_data_id": None,
        "file_path": None,
        "file_size": None,
        "file_mtime_ns": None,
        "record_date": None,
        "product_model": None,
        "barcode": None,
        "label": None,
        "label_source": None,
        "analyse_config": None,
        "config_hash": None,
        "calibration_hash": None,
        "algorithm_version": None,
        "channel_index": None,
        "channel_label": None,
        "metric_key": None,
        "metric_label": None,
        "metric_value": None,
        "metric_unit": None,
        "status": None,
        "error_message": None,
        "computed_at": None
    },
    "plc_field_offset_table": {
        "plc_id": None,
        "start_signal_offset": None,
        "current_value_offset": None,
        "rotation_speed_offset": None,
        "sn_code_offset": None,
        "product_model_offset": None,
        "res_testing_signal_offset": None,
        "res_finish_signal_offset": None,
        "res_error_code_offset": None,
        "res_sn_code_offset": None,
        "res_result_offset": None,
        "res_score_offset": None,
        "res_spl_offset": None,
        "res_loudness_offset": None,
        "res_vibrate_data_offset": None,
        "res_ai_score_offset": None,
        "res_product_model_offset": None,
        "res_spl_limit_up_offset": None,
        "res_spl_limit_down_offset": None,
        "res_loudness_limit_up_offset": None,
        "res_loudness_limit_down_offset": None,
        "res_vibrate_limit_up_offset": None,
        "res_vibrate_limit_down_offset": None,
        "res_ai_score_limit_down_offset": None
    },
    "users_table": {
        "user_id": None,
        "user_name": None,
        "password": None,
        "access_level": None,
        "user_created_time": "__NOW_STR__",
        "user_updated_time": "__NOW_STR__"
    },
    "system_info_table": {
        "name": None,
        "value": None
    },
    "training_model_table": {
        "model_id": None,
        "model_name": None,
        "model_path": None,
        "config_path": None,
        "input_dim": None,
        "output_dim": None,
        "accuracy": None,
        "update_date": None,
        "model_description": None
    },
    "managed_audio_input_table": {
        "hardware_id": None,
        "alias": None,
        "hardware_revision": 1,
        "stable_backend_uid": None,
        "descriptor_device_name": None,
        "descriptor_hostapi_name": None,
        "descriptor_sample_rate_hz": None,
        "descriptor_input_channels": None,
        "calibration_revision": 0,
        "calibration_json": None,
        "created_time": "__NOW_STR__",
        "updated_time": "__NOW_STR__"
    },
    "malfunction_type_table": {
        "id": None,
        "malfunction_number": None,
        "malfunction_name": None,
        "malfunction_notes": None
    },
    "run": {
        "run_id": None,
        "ingress_kind": None,
        "trigger_source": None,
        "config_id": None,
        "hardware_id": None,
        "imported_source_identity": None,
        "imported_source_path": None,
        "imported_expected_frame_count": None,
        "causal_revision": None,
        "config_snapshot_json": None,
        "hardware_snapshot_json": None,
        "calibration_snapshot_json": None,
        "current_trace_json": None,
        "state": None,
        "judgment": None,
        "judgment_source": None,
        "fault_type": None,
        "manual_judgment_revision": None,
        "judged_at": None,
        "terminal_code": None,
        "terminal_summary": None,
        "accepted_at": None,
        "terminal_at": None,
        "updated_at": None
    },
    "audio": {
        "audio_id": None,
        "save_job_id": None,
        "run_id": None,
        "source_kind": None,
        "source_identity": None,
        "content_revision": None,
        "final_path": None,
        "container_format": None,
        "sample_rate_hz": None,
        "channel_count": None,
        "frame_count": None,
        "duration_ms": None,
        "byte_size": None,
        "closed_verified_at": None,
        "created_at": None
    },
    "analysis_attempt": {
        "attempt_id": None,
        "run_id": None,
        "audio_id": None,
        "attempt_kind": None,
        "state": None,
        "judgment": None,
        "result_payload_json": None,
        "error_code": None,
        "error_summary": None,
        "queued_at": None,
        "started_at": None,
        "terminal_at": None,
        "updated_at": None
    }
}

def _now_str() -> str:
    return datetime.now(_TZ8).strftime("%Y-%m-%d %H:%M:%S")


def get_mac_address() -> str:
    """Return lowercase MAC address of the primary physical Ethernet/Wi-Fi adapter."""
    max_addr_len = 8
    gaa_flag_include_prefix = 0x0010
    if_type_ethernet = 6
    if_type_wifi = 71
    exclude_keywords = (
        "virtual", "hyper-v", "vmware", "virtualbox", "loopback",
        "teredo", "isatap", "bluetooth", "tap-windows", "microsoft kernel",
    )
    description_keywords = (
        "realtek", "intel", "broadcom", "amd", "ethernet",
        "gigabit", "lan", "network", "integrated", "pci", "pcie", "pci-e",
    )

    class SOCKADDR(ctypes.Structure):
        _fields_ = [("sa_family", wintypes.USHORT), ("sa_data", ctypes.c_char * 14)]

    class SOCKET_ADDRESS(ctypes.Structure):
        _fields_ = [("lpSockaddr", ctypes.POINTER(SOCKADDR)), ("iSockaddrLength", ctypes.c_int)]

    class IP_ADAPTER_ADDRESSES(ctypes.Structure):
        pass

    IP_ADAPTER_ADDRESSES._fields_ = [
        ("Length", wintypes.ULONG),
        ("IfIndex", wintypes.DWORD),
        ("Next", ctypes.POINTER(IP_ADAPTER_ADDRESSES)),
        ("AdapterName", ctypes.c_char_p),
        ("FirstUnicastAddress", ctypes.c_void_p),
        ("FirstAnycastAddress", ctypes.c_void_p),
        ("FirstMulticastAddress", ctypes.c_void_p),
        ("FirstDnsServerAddress", ctypes.c_void_p),
        ("DnsSuffix", ctypes.c_wchar_p),
        ("Description", ctypes.c_wchar_p),
        ("FriendlyName", ctypes.c_wchar_p),
        ("PhysicalAddress", wintypes.BYTE * max_addr_len),
        ("PhysicalAddressLength", wintypes.DWORD),
        ("Flags", wintypes.DWORD),
        ("Mtu", wintypes.DWORD),
        ("IfType", wintypes.DWORD),
        ("OperStatus", ctypes.c_int),
    ]

    iphlpapi = ctypes.WinDLL("iphlpapi.dll")
    buffer_size = wintypes.ULONG(0)
    result = iphlpapi.GetAdaptersAddresses(
        socket.AF_UNSPEC, gaa_flag_include_prefix, None, None, ctypes.byref(buffer_size)
    )
    if result != 111:
        raise ctypes.WinError(result)
    buffer = ctypes.create_string_buffer(buffer_size.value)
    adapter_addresses = ctypes.cast(buffer, ctypes.POINTER(IP_ADAPTER_ADDRESSES))
    result = iphlpapi.GetAdaptersAddresses(
        socket.AF_UNSPEC, gaa_flag_include_prefix, None, adapter_addresses, ctypes.byref(buffer_size)
    )
    if result != 0:
        raise ctypes.WinError(result)

    adapter = adapter_addresses
    while adapter:
        info = adapter.contents
        if info.PhysicalAddressLength > 0 and info.IfType in (if_type_ethernet, if_type_wifi):
            desc_lower = info.Description.lower()
            name_lower = info.FriendlyName.lower()
            excluded = any(k in desc_lower or k in name_lower for k in exclude_keywords)
            matched = any(k in desc_lower for k in description_keywords)
            if not excluded and matched:
                return ":".join(f"{b:02x}" for b in info.PhysicalAddress[: info.PhysicalAddressLength])
        adapter = info.Next
    raise RuntimeError("No MAC address found")


def create_settings_tables(conn: sqlite3.Connection, tables: Iterable[str] | None = None) -> None:
    """Create the requested settings tables and indexes in dependency order."""
    selected = tuple(SETTINGS_DDL if tables is None else tables)
    for table in selected:
        for statement in SETTINGS_DDL[table]:
            conn.execute(statement)


def create_run_tables(conn: sqlite3.Connection) -> None:
    """Create the run persistence v2 tables, constraints, indexes, and markers."""
    for table in RUN_TABLES:
        for statement in RUN_DDL[table]:
            conn.execute(statement)
    conn.execute(f"PRAGMA application_id={RUN_PERSISTENCE_APPLICATION_ID}")
    conn.execute(f"PRAGMA user_version={RUN_PERSISTENCE_USER_VERSION}")


def insert_row(conn: sqlite3.Connection, table: str, **overrides: object) -> int | str | None:
    """Insert a row applying exact table defaults and return its primary key or lastrowid."""
    defaults = TABLE_DEFAULTS[table]
    unknown = set(overrides) - set(defaults)
    if unknown:
        raise ValueError(f"unknown columns for {table}: {sorted(unknown)}")
    now = _now_str()
    auto_pk = AUTO_PKS.get(table)
    columns: list[str] = []
    values: list[object] = []
    for col, default_val in defaults.items():
        if col in overrides:
            val = overrides[col]
        elif col == auto_pk:
            continue
        elif default_val == _NOW_SENTINEL:
            val = now
        else:
            val = default_val
        if isinstance(val, bool):
            val = int(val)
        columns.append(col)
        values.append(val)
    cols_sql = ", ".join(f'"{c}"' for c in columns)
    placeholders = ", ".join("?" for _ in columns)
    cursor = conn.execute(f'INSERT INTO "{table}" ({cols_sql}) VALUES ({placeholders})', values)
    return cursor.lastrowid


def ensure_builtin_malfunction_type(conn: sqlite3.Connection) -> None:
    """Ensure the default immutable '不良' fault type exists at id=2."""
    rows = conn.execute(
        "SELECT id, malfunction_number, malfunction_name, malfunction_notes "
        "FROM malfunction_type_table ORDER BY id"
    ).fetchall()
    expected = [(2, "NG", "不良")]
    if (
        [(r[0], r[1], r[2]) for r in rows[:1]] == expected
        and all(r[0] != 2 and r[1] != "NG" and r[2] != "不良" for r in rows[1:])
    ):
        return
    normal_rows = [(r[1], r[2], r[3]) for r in rows if r[1] != "NG" and r[2] != "不良"]
    conn.execute("DELETE FROM malfunction_type_table")
    conn.execute(
        "INSERT INTO malfunction_type_table (id, malfunction_number, malfunction_name, malfunction_notes) "
        "VALUES (2, 'NG', '不良', '系统默认类型，不可删除')"
    )
    next_id = 3
    for number, name, notes in normal_rows:
        conn.execute(
            "INSERT INTO malfunction_type_table (id, malfunction_number, malfunction_name, malfunction_notes) "
            "VALUES (?, ?, ?, ?)",
            (next_id, number, name, notes),
        )
        next_id += 1
