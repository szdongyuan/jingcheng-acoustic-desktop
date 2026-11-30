//! Reusable backend components. Hardware capture is kept separate from the
//! deterministic sample-window state machine in [`audio`].

#[cfg(windows)]
pub mod anchored_wav;
pub mod audio;
pub mod audio_generation;
pub mod audio_output;
#[cfg(windows)]
pub mod audio_process_lease;
pub(crate) mod audio_resample;
pub mod candidate_coverage;
#[cfg(windows)]
pub mod candidate_evidence_adapter;
#[cfg(windows)]
pub mod candidate_evidence_store;
pub mod candidate_manifest;
pub mod capture_actor;
pub mod capture_id;
pub mod capture_manifest;
#[cfg(windows)]
pub mod capture_pcm_archive;
pub mod capture_recovery_stream;
pub mod capture_registry;
#[cfg(windows)]
pub mod capture_registry_v2;
pub mod capture_worker;
pub mod config_channel_write;
pub mod config_create;
pub mod config_id_history;
pub mod config_package_export;
pub mod config_package_import;
pub mod config_package_io;
pub mod config_read;
pub mod config_timing;
#[cfg(windows)]
pub mod cpal_input;
pub mod dashboard_layout;
pub mod develop_analysis_inputs;
#[cfg(windows)]
pub mod develop_capture_audio;
#[cfg(windows)]
pub mod develop_capture_source;
#[cfg(windows)]
pub mod develop_goldens;
#[cfg(windows)]
pub mod develop_resident_input;
pub mod dsp;
#[cfg(windows)]
mod dyblue_input;
pub mod dyblue_protocol;
pub mod export;
pub mod fault_type_codec;
#[cfg(windows)]
pub mod golden_assets;
pub mod journaled_wav;
pub mod legacy_channel;
pub mod legacy_config;
mod legacy_json;
pub mod limit_judgment;
#[cfg(windows)]
pub mod live_monitor_output;
pub mod live_spl;
pub mod loudness;
pub mod loudness_units;
#[cfg(windows)]
pub mod mic_calibration;
pub mod playback_buffer;
#[cfg(windows)]
pub mod playback_output;
#[cfg(windows)]
pub use capture_pcm_archive as live_pcm_archive;
pub mod offline_dsp;
pub mod playback_wav;
pub mod plc_trigger;
pub mod pretrigger_alignment;
pub mod pretrigger_ring;
pub mod qpc_alignment;
#[cfg(windows)]
pub mod raw_recovery_verify;
pub mod record_analysis;
pub mod record_delete;
pub mod record_identity;
#[cfg(windows)]
pub mod recovery_spool;
#[cfg(windows)]
pub mod reserved_capture_session;
pub mod steady_segment;
pub mod stream_generation_registry;
pub mod vibration;
pub mod vibration_payload;
pub mod vibration_trend;
pub mod wall_clock;
pub mod wav_calibration_metadata;
pub mod wav_store;
pub mod wav_validation;
