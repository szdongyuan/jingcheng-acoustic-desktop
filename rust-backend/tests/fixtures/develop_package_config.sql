-- Develop configuration schema subset used by .dy packages. No legacy
-- singleton/input tables or recording archive live in this database.
PRAGMA foreign_keys=ON;
CREATE TABLE managed_audio_input_table (
    hardware_id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    alias TEXT NOT NULL UNIQUE,
    hardware_revision INTEGER NOT NULL CHECK (hardware_revision >= 1),
    stable_backend_uid TEXT UNIQUE,
    descriptor_device_name TEXT NOT NULL,
    descriptor_hostapi_name TEXT NOT NULL,
    descriptor_sample_rate_hz REAL NOT NULL CHECK (descriptor_sample_rate_hz > 0),
    descriptor_input_channels INTEGER NOT NULL CHECK (descriptor_input_channels BETWEEN 1 AND 508),
    calibration_revision INTEGER NOT NULL CHECK (calibration_revision >= 0),
    calibration_json TEXT NOT NULL,
    created_time TEXT NOT NULL,
    updated_time TEXT NOT NULL
);
CREATE TABLE test_config_table (
    config_id INTEGER NOT NULL PRIMARY KEY,
    config_name TEXT NOT NULL UNIQUE,
    record_duration REAL NOT NULL,
    analysis_duration REAL NOT NULL,
    analysis_window_offset_ms INTEGER NOT NULL,
    selected_channels TEXT NOT NULL,
    input_hardware_device_id INTEGER,
    input_device_name TEXT,
    input_device_hostapi TEXT,
    input_device_samplerate REAL,
    monitor_channel_index INTEGER,
    fault_types_json TEXT NOT NULL DEFAULT '[]',
    manual_judgment_buttons_visible INTEGER NOT NULL DEFAULT 0,
    result_dashboard_layout TEXT,
    created_time TEXT NOT NULL,
    updated_time TEXT NOT NULL
);
CREATE TABLE channel_config_table (
    channel_config_id INTEGER NOT NULL PRIMARY KEY,
    config_id INTEGER NOT NULL REFERENCES test_config_table ON DELETE CASCADE,
    channel_index INTEGER NOT NULL,
    spl_weighting TEXT NOT NULL,
    golden_sample_path TEXT,
    UNIQUE(config_id, channel_index)
);
CREATE TABLE ai_toolchain_table (
    toolchain_id TEXT NOT NULL PRIMARY KEY, display_name TEXT NOT NULL, version TEXT NOT NULL,
    entrypoint TEXT NOT NULL, package_dir TEXT NOT NULL, protocol_version INTEGER NOT NULL,
    execution_mode TEXT NOT NULL, default_timeout_ms INTEGER NOT NULL, params_json TEXT NOT NULL,
    enabled INTEGER NOT NULL, description TEXT, created_time TEXT NOT NULL, updated_time TEXT NOT NULL
);
CREATE TABLE test_config_ai_binding_table (
    binding_id INTEGER NOT NULL PRIMARY KEY,
    config_id INTEGER NOT NULL UNIQUE REFERENCES test_config_table ON DELETE CASCADE,
    enabled INTEGER NOT NULL,
    toolchain_id TEXT REFERENCES ai_toolchain_table ON DELETE SET NULL,
    timeout_ms INTEGER,
    params_json TEXT NOT NULL,
    updated_time TEXT NOT NULL
);
INSERT INTO managed_audio_input_table VALUES
    (8, 'Managed fixture', 1, NULL, 'Fixture Input', 'ASIO', 48000, 4, 0, '[]', '', '');
INSERT INTO test_config_table VALUES
    (1, 'Develop package', 0.2, 0.1, 0, '[2]', 8, 'Fixture Input', 'ASIO', 48000, 2, '[]', 0, NULL, '', '');
INSERT INTO channel_config_table VALUES (1, 1, 2, 'C', NULL);
