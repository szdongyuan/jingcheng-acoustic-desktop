PRAGMA foreign_keys = ON;
BEGIN;
PRAGMA application_id = 1245924688;
PRAGMA user_version = 3;

CREATE TABLE run (
    run_id TEXT NOT NULL PRIMARY KEY,
    ingress_kind TEXT NOT NULL,
    trigger_source TEXT NOT NULL,
    config_id INTEGER NOT NULL,
    hardware_id INTEGER,
    imported_source_identity TEXT,
    imported_source_path TEXT,
    imported_expected_frame_count INTEGER,
    causal_revision INTEGER NOT NULL,
    config_snapshot_json TEXT NOT NULL,
    hardware_snapshot_json TEXT NOT NULL,
    calibration_snapshot_json TEXT NOT NULL,
    current_trace_json TEXT,
    state TEXT NOT NULL,
    judgment TEXT,
    judgment_source TEXT NOT NULL,
    fault_type TEXT,
    manual_judgment_revision INTEGER,
    judged_at TEXT,
    terminal_code TEXT,
    terminal_summary TEXT,
    accepted_at TEXT NOT NULL,
    terminal_at TEXT,
    updated_at TEXT NOT NULL,
    CHECK (ingress_kind IN ('CAPTURED', 'IMPORTED')),
    CHECK (trigger_source IN ('PLC', 'MANUAL', 'SCANNER', 'IMPORT')),
    CHECK (state IN ('ACTIVE', 'SUCCEEDED', 'NO_RESULT', 'FAILED', 'CANCELED', 'INTERRUPTED')),
    CHECK (judgment IS NULL OR judgment IN ('PASS', 'FAIL')),
    CHECK (judgment_source IN ('NONE', 'AUTOMATIC', 'MANUAL')),
    CHECK (ingress_kind <> 'CAPTURED' OR hardware_id IS NOT NULL),
    CHECK ((ingress_kind = 'IMPORTED' AND trigger_source = 'IMPORT')
        OR (ingress_kind <> 'IMPORTED' AND trigger_source <> 'IMPORT')),
    CHECK (json_valid(config_snapshot_json) AND json_type(config_snapshot_json) = 'object'),
    CHECK (json_valid(hardware_snapshot_json) AND json_type(hardware_snapshot_json) = 'object'),
    CHECK (json_valid(calibration_snapshot_json) AND json_type(calibration_snapshot_json) = 'object'),
    CHECK ((state = 'ACTIVE' AND terminal_at IS NULL AND terminal_code IS NULL
        AND terminal_summary IS NULL AND judgment_source = 'NONE')
        OR (state <> 'ACTIVE' AND terminal_at IS NOT NULL AND terminal_code IS NOT NULL)),
    CHECK ((judgment_source = 'NONE' AND judgment IS NULL AND judged_at IS NULL)
        OR (judgment_source <> 'NONE' AND judgment IS NOT NULL AND judged_at IS NOT NULL)),
    CHECK ((judgment_source = 'MANUAL' AND manual_judgment_revision IS NOT NULL
        AND typeof(manual_judgment_revision) = 'integer' AND manual_judgment_revision > 0)
        OR (judgment_source <> 'MANUAL' AND manual_judgment_revision IS NULL AND fault_type IS NULL)),
    CHECK (fault_type IS NULL OR (judgment_source = 'MANUAL' AND judgment = 'FAIL')),
    CHECK (current_trace_json IS NULL OR (json_valid(current_trace_json) AND json_type(current_trace_json) = 'object')),
    CHECK ((ingress_kind = 'CAPTURED' AND imported_source_identity IS NULL AND imported_source_path IS NULL
        AND imported_expected_frame_count IS NULL)
        OR (ingress_kind = 'IMPORTED' AND imported_source_identity IS NOT NULL AND imported_source_path IS NOT NULL
        AND length(trim(imported_source_identity)) > 0 AND length(trim(imported_source_path)) > 0
        AND typeof(imported_expected_frame_count) = 'integer' AND imported_expected_frame_count > 0)),
    CHECK (typeof(causal_revision) = 'integer' AND causal_revision >= 0)
);

CREATE TABLE audio (
    audio_id TEXT NOT NULL PRIMARY KEY,
    save_job_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    source_kind TEXT NOT NULL,
    source_identity TEXT NOT NULL,
    content_revision INTEGER NOT NULL,
    final_path TEXT NOT NULL COLLATE NOCASE,
    container_format TEXT NOT NULL,
    sample_rate_hz INTEGER NOT NULL,
    channel_count INTEGER NOT NULL,
    frame_count INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    byte_size INTEGER NOT NULL,
    closed_verified_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    FOREIGN KEY (run_id) REFERENCES run(run_id) ON DELETE RESTRICT,
    CHECK (source_kind IN ('CAPTURED_AUDIO', 'IMPORTED_SOURCE')),
    CHECK (length(trim(source_identity)) > 0),
    CHECK (typeof(content_revision) = 'integer' AND content_revision > 0),
    CHECK (container_format IN ('WAV_PCM', 'WAV_IEEE_FLOAT')),
    CHECK (sample_rate_hz > 0),
    CHECK (channel_count > 0),
    CHECK (frame_count > 0),
    CHECK (duration_ms > 0),
    CHECK (byte_size > 0)
);
CREATE UNIQUE INDEX audiotable_save_job_id ON audio (save_job_id);
CREATE UNIQUE INDEX audiotable_run_id ON audio (run_id);
CREATE UNIQUE INDEX audiotable_final_path ON audio (final_path);
CREATE UNIQUE INDEX audiotable_audio_id_run_id ON audio (audio_id, run_id);

CREATE TABLE analysis_attempt (
    attempt_id TEXT NOT NULL PRIMARY KEY,
    run_id TEXT NOT NULL,
    audio_id TEXT NOT NULL,
    attempt_kind TEXT NOT NULL,
    state TEXT NOT NULL,
    judgment TEXT,
    result_payload_json TEXT,
    error_code TEXT,
    error_summary TEXT,
    queued_at TEXT NOT NULL,
    started_at TEXT,
    terminal_at TEXT,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (run_id) REFERENCES run(run_id) ON DELETE RESTRICT,
    FOREIGN KEY (audio_id, run_id) REFERENCES audio(audio_id, run_id) ON DELETE RESTRICT,
    CHECK (attempt_kind IN ('INITIAL', 'REANALYSIS')),
    CHECK (state IN ('QUEUED', 'RUNNING', 'SUCCEEDED', 'NO_RESULT', 'FAILED', 'CANCELED', 'INTERRUPTED')),
    CHECK (judgment IS NULL OR judgment IN ('PASS', 'FAIL')),
    CHECK (result_payload_json IS NULL OR json_valid(result_payload_json)),
    CHECK ((state = 'QUEUED' AND started_at IS NULL AND terminal_at IS NULL AND judgment IS NULL
        AND result_payload_json IS NULL AND error_code IS NULL)
        OR (state = 'RUNNING' AND started_at IS NOT NULL AND terminal_at IS NULL AND judgment IS NULL
        AND result_payload_json IS NULL AND error_code IS NULL)
        OR (state = 'SUCCEEDED' AND started_at IS NOT NULL AND terminal_at IS NOT NULL AND judgment IS NOT NULL
        AND result_payload_json IS NOT NULL AND error_code IS NULL)
        OR (state = 'NO_RESULT' AND started_at IS NOT NULL AND terminal_at IS NOT NULL AND judgment IS NULL
        AND error_code IS NOT NULL)
        OR (state IN ('FAILED', 'CANCELED', 'INTERRUPTED') AND terminal_at IS NOT NULL
        AND judgment IS NULL AND error_code IS NOT NULL))
);
CREATE UNIQUE INDEX uq_attempt_initial_per_run ON analysis_attempt (run_id) WHERE attempt_kind = 'INITIAL';
COMMIT;
