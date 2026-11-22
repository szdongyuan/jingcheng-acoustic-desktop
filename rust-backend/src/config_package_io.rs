//! Database-backed publishing for legacy configuration packages.

#[cfg(windows)]
use std::io::{Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

use rusqlite::Connection;
use serde_json::{Map, Value};

#[cfg(windows)]
use crate::anchored_wav::{AnchoredDirectory, AnchoredReadWav};
use crate::config_package_export::{write_config_only_package, AiBinding, PackageSummary};
#[cfg(windows)]
use crate::config_package_export::{
    write_config_package, write_package_with_ai, AiExport, GoldenSampleSource,
};
#[cfg(windows)]
use crate::config_package_import::{validate_golden_wav, MAX_GOLDEN_ASSET_BYTES, MAX_GOLDEN_BYTES};
#[cfg(windows)]
use crate::export::export_generated_with_lease;
use crate::export::{export_generated, ExportControl};
use crate::legacy_channel::{field, json_storage_field, peewee_integer, python_truth};

/// Export one transactionally consistent saved configuration in legacy `.dy`
/// format. Call from a background worker, not an audio callback or UI thread.
/// The shared publisher checks protected targets, cancellation and atomic
/// replacement. Its final check and replacement do not establish cross-process
/// arbitration; recording/configuration writers need a common storage owner.
pub fn export_config_only(
    conn: &Connection,
    config_id: i64,
    target_path: &Path,
    control: &ExportControl,
) -> Result<PackageSummary, String> {
    export_from_snapshot(
        conn,
        config_id,
        target_path,
        control,
        |file, config, binding, exported_at, cancelled| {
            write_config_only_package(file, config, binding, exported_at, cancelled)
                .map_err(|error| format!("配置包导出失败：{error}"))
        },
    )
}

/// Export all bound golden files from the managed committed directory. The
/// caller owns the storage lease against configuration edits and capture.
#[cfg(windows)]
pub fn export_config_with_golden(
    conn: &Connection,
    config_id: i64,
    target_path: &Path,
    managed_root: &Path,
    control: &ExportControl,
) -> Result<PackageSummary, String> {
    export_from_snapshot(
        conn,
        config_id,
        target_path,
        control,
        |file, config, binding, exported_at, cancelled| {
            let mut opened = open_golden_files(config, managed_root, cancelled)?;
            let mut samples = golden_sources(&mut opened);
            write_config_package(file, config, binding, &mut samples, exported_at, cancelled)
                .map_err(|error| format!("配置包导出失败：{error}"))
        },
    )
}

#[cfg(windows)]
fn open_golden_files(
    config: &Value,
    managed_root: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<(u64, u64, AnchoredReadWav)>, String> {
    let channels = config["channels"].as_array().ok_or("配置缺少通道列表")?;
    let mut opened = Vec::new();
    let mut total_bytes = 0u64;
    for channel in channels {
        if cancelled() {
            return Err("导出已取消".into());
        }
        let Some(path) = channel["golden_sample_path"]
            .as_str()
            .filter(|path| !path.trim().is_empty())
        else {
            continue;
        };
        let index = channel["channel_index"]
            .as_u64()
            .filter(|&index| index <= u64::from(u16::MAX))
            .ok_or("黄金样本的物理通道编号无效")?;
        check_legacy_golden_window(config, channel, index)?;
        let mut wav = AnchoredDirectory::open_managed_golden_wav(managed_root, Path::new(path))
            .map_err(|error| format!("无法打开物理通道 {index} 的黄金样本：{error}"))?;
        let size = wav
            .seek(SeekFrom::End(0))
            .map_err(|error| format!("无法读取物理通道 {index} 的黄金样本大小：{error}"))?;
        if size > MAX_GOLDEN_ASSET_BYTES || total_bytes + size > MAX_GOLDEN_BYTES {
            return Err(format!("物理通道 {index} 的黄金样本超过配置包大小限制"));
        }
        total_bytes += size;
        validate_golden_wav(&mut wav, channel, index)?;
        wav.rewind()
            .map_err(|error| format!("无法读取物理通道 {index} 的黄金样本：{error}"))?;
        opened.push((index, size, wav));
    }
    Ok(opened)
}

#[cfg(windows)]
fn golden_sources(opened: &mut [(u64, u64, AnchoredReadWav)]) -> Vec<GoldenSampleSource<'_>> {
    opened
        .iter_mut()
        .map(|(index, length, wav)| GoldenSampleSource {
            channel_index: *index,
            length: *length,
            reader: wav,
        })
        .collect()
}

#[cfg(windows)]
fn check_legacy_golden_window(config: &Value, channel: &Value, index: u64) -> Result<(), String> {
    let rate = config["input_device_samplerate"]
        .as_f64()
        .filter(|rate| rate.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(rate))
        .ok_or("导出黄金样本需要有效的输入采样率")?;
    if channel["golden_sample_sample_rate"].as_f64() != Some(rate) {
        return Err(format!(
            "物理通道 {index} 的黄金样本采样率与输入配置不符，请按当前采样率重新裁切。"
        ));
    }
    // Earlier Rust versions cropped to the measured analysis window. The
    // legacy importer accepts only the rounded duration, so do not publish
    // a package it cannot restore or alter the source WAV to fit.
    let frames = crate::record_analysis::golden_frame_options(config, rate as u32)
        .map_err(|error| format!("无法核对黄金样本的分析窗口。{error}"))?
        .preferred();
    if channel["golden_sample_num_samples"].as_u64() != Some(frames) {
        return Err(format!(
            "物理通道 {index} 的黄金样本需有 {frames} 帧才能导出为旧版配置包，请按当前分析时长重新裁切。"
        ));
    }
    Ok(())
}

fn export_from_snapshot(
    conn: &Connection,
    config_id: i64,
    target_path: &Path,
    control: &ExportControl,
    write: impl FnOnce(
        &mut std::fs::File,
        &Value,
        &AiBinding,
        &str,
        &dyn Fn() -> bool,
    ) -> Result<PackageSummary, String>,
) -> Result<PackageSummary, String> {
    export_generated(conn, target_path, control, |file, cancelled| {
        if cancelled() {
            return Err("导出已取消".into());
        }
        let (snapshot, ()) = read_config_export(conn, config_id, |_, _| Ok(()))?;
        if cancelled() {
            return Err("导出已取消".into());
        }
        write(
            file,
            &snapshot.config,
            &snapshot.binding,
            &snapshot.exported_at,
            cancelled,
        )
    })
}

pub struct ConfigExportSnapshot {
    config: Value,
    binding: AiBinding,
    exported_at: String,
}

/// Capture the configuration, binding and optional linked AI metadata from
/// the same SQLite snapshot before doing any file work.
pub fn read_config_export<T>(
    conn: &Connection,
    config_id: i64,
    read_ai: impl FnOnce(&Connection, &AiBinding) -> Result<T, String>,
) -> Result<(ConfigExportSnapshot, T), String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    let rows = crate::config_read::read_package_config_in_transaction(&tx, config_id)?;
    let binding = binding_from_row(rows.ai_binding())?;
    let ai = read_ai(&tx, &binding)?;
    tx.commit().map_err(|error| error.to_string())?;
    let config = rows.normalize_package()?;
    let exported_at = utc_timestamp(conn, SystemTime::now())?;
    Ok((
        ConfigExportSnapshot {
            config,
            binding,
            exported_at,
        },
        ai,
    ))
}

#[cfg(windows)]
pub struct PackageExport<'a> {
    pub target: &'a Path,
    pub snapshot: &'a ConfigExportSnapshot,
    pub golden_root: Option<&'a Path>,
    pub ai: Option<AiExport<'a>>,
}

/// Stage and sync the archive before requesting the short publication lease.
#[cfg(windows)]
pub fn publish_config_export<L>(
    conn: &Connection,
    export: PackageExport<'_>,
    control: &ExportControl,
    stop: &dyn Fn() -> bool,
    acquire: impl FnOnce() -> Result<L, String>,
) -> Result<PackageSummary, String> {
    let PackageExport {
        target,
        snapshot,
        golden_root,
        ai,
    } = export;
    let ConfigExportSnapshot {
        config,
        binding,
        exported_at,
    } = snapshot;
    export_generated_with_lease(conn, target, control, stop, acquire, |file, cancelled| {
        let mut opened = match golden_root {
            Some(root) => Some(open_golden_files(config, root, cancelled)?),
            None => None,
        };
        let mut samples = opened.as_deref_mut().map(golden_sources);
        match (ai, samples.as_deref_mut()) {
            (Some(ai), samples) => {
                write_package_with_ai(file, config, binding, samples, ai, exported_at, cancelled)
            }
            (None, Some(samples)) => {
                write_config_package(file, config, binding, samples, exported_at, cancelled)
            }
            (None, None) => {
                write_config_only_package(file, config, binding, exported_at, cancelled)
            }
        }
        .map_err(|error| format!("配置包导出失败：{error}"))
    })
}

fn required(row: &Map<String, Value>, key: &str) -> Result<(), String> {
    if row.contains_key(key) {
        Ok(())
    } else {
        Err(format!("AI 绑定缺少字段：{key}"))
    }
}

/// Equivalent to the three fields serialized from the old resolve_binding;
/// in particular timeout_ms is the saved override, not effective_timeout_ms.
fn binding_from_row(value: &Value) -> Result<AiBinding, String> {
    if value.is_null() {
        return Ok(AiBinding {
            enabled: false,
            toolchain_id: None,
            timeout_ms: None,
        });
    }
    let row = value.as_object().ok_or("AI 绑定快照无效")?;
    for key in ["enabled", "toolchain_id", "timeout_ms"] {
        required(row, key)?;
    }
    let enabled = field(row, "enabled", Value::Null)
        .map(|value| python_truth(&value))
        .map_err(|error| format!("AI 绑定启用状态无效：{error}"))?;
    // Peewee's foreign key targets a TextField and decodes UTF-8 BLOBs.
    // Unsupported storage classes are rejected, never silently rewritten.
    let toolchain = json_storage_field(row, "toolchain_id", Value::Null)
        .map_err(|error| format!("AI 工具链标识无效：{error}"))?;
    let toolchain_id = match toolchain {
        Value::Null => None,
        Value::String(value) => Some(value),
        _ => return Err("AI 工具链标识不是有效文本".into()),
    };
    let timeout = peewee_integer(
        field(row, "timeout_ms", Value::Null)
            .map_err(|error| format!("AI 绑定超时时间无效：{error}"))?,
    )
    .map_err(|error| format!("AI 绑定超时时间无效：{error}"))?;
    let timeout_ms = if timeout.is_null() {
        None
    } else {
        Some(timeout.as_i64().ok_or("AI 绑定超时时间不是受支持的整数")?)
    };
    Ok(AiBinding {
        enabled,
        toolchain_id,
        timeout_ms,
    })
}

/// Construct UTC ISO-8601 from one SystemTime reading. SQLite supplies only
/// calendar conversion; its query does not read a table or start a snapshot.
fn utc_timestamp(conn: &Connection, time: SystemTime) -> Result<String, String> {
    let (date, micros) = crate::wall_clock::timestamp_parts(conn, time, 0)?;
    Ok(format!("{date}.{micros:06}Z"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::CancelOutcome;
    use serde_json::json;
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};
    use zip::ZipArchive;

    fn fixture(directory: &Path) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, config_name TEXT, selected_channels TEXT, result_dashboard_layout TEXT, input_hardware_device_id INTEGER); \
             CREATE TABLE channel_config_table (channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER, golden_sample_path TEXT, golden_sample_label TEXT, fft_golden_mode TEXT); \
             CREATE TABLE test_config_ai_binding_table (binding_id INTEGER PRIMARY KEY, config_id INTEGER, enabled BOOLEAN, toolchain_id TEXT, timeout_ms INTEGER); \
             CREATE TABLE ai_toolchain_table (toolchain_id TEXT PRIMARY KEY, default_timeout_ms INTEGER); \
             CREATE TABLE audio_data_table (file_path TEXT); \
             CREATE TABLE device_table (id INTEGER PRIMARY KEY, input_channel_count TEXT); \
             INSERT INTO test_config_table VALUES (1,'示例','[0]',NULL,NULL); \
             INSERT INTO device_table VALUES (1,'1'); \
             INSERT INTO ai_toolchain_table VALUES ('old-ai',7777);",
        )
        .unwrap();
        let missing_golden = directory.join("not-needed-golden.wav");
        conn.execute(
            "INSERT INTO channel_config_table VALUES (1,1,0,?1,'保留的黄金绑定','absolute')",
            [missing_golden.to_str().unwrap()],
        )
        .unwrap();
        conn
    }

    fn package(path: &Path) -> (Value, Value, Vec<String>) {
        let file = fs::File::open(path).unwrap();
        let mut zip = ZipArchive::new(file).unwrap();
        let names = (0..zip.len())
            .map(|index| zip.by_index(index).unwrap().name().to_owned())
            .collect();
        let manifest = serde_json::from_reader(zip.by_name("manifest.json").unwrap()).unwrap();
        let payload = serde_json::from_reader(zip.by_name("config/config.json").unwrap()).unwrap();
        (manifest, payload, names)
    }

    #[test]
    fn no_binding_exports_original_config_without_assets() {
        let temp = tempfile::tempdir().unwrap();
        let conn = fixture(temp.path());
        let path = temp.path().join("default.dy");
        let summary = export_config_only(&conn, 1, &path, &ExportControl::new()).unwrap();
        assert_eq!(summary.golden_samples, 0);
        let (manifest, payload, names) = package(&path);
        assert_eq!(names, ["manifest.json", "config/config.json"]);
        assert_eq!(
            manifest["contents"],
            json!({"config":true,"golden_samples":false,"ai_toolchain":false,"ai_package":false})
        );
        assert!(manifest["exported_at"].as_str().unwrap().ends_with('Z'));
        assert_eq!(
            payload["ai_binding"],
            json!({"enabled":false,"toolchain_id":null,"timeout_ms":null})
        );
        assert_eq!(payload["config"]["config_name"], "示例");
        assert_eq!(
            payload["config"]["channels"][0]["golden_sample_label"],
            "保留的黄金绑定"
        );
        assert_eq!(
            payload["config"]["channels"][0]["fft_golden_mode"],
            "absolute"
        );
        assert_eq!(payload["golden_sample_assets"], json!({}));
        assert!(!temp.path().join("not-needed-golden.wav").exists());
    }

    #[test]
    fn saved_binding_uses_override_and_never_toolchain_default() {
        let temp = tempfile::tempdir().unwrap();
        let conn = fixture(temp.path());
        conn.execute(
            "INSERT INTO test_config_ai_binding_table VALUES (1,1,1,'old-ai',NULL)",
            [],
        )
        .unwrap();
        let path = temp.path().join("first.dy");
        export_config_only(&conn, 1, &path, &ExportControl::new()).unwrap();
        assert_eq!(
            package(&path).1["ai_binding"],
            json!({"enabled":true,"toolchain_id":"old-ai","timeout_ms":null})
        );
        conn.execute(
            "UPDATE test_config_ai_binding_table SET timeout_ms=1234, enabled=0",
            [],
        )
        .unwrap();
        let second = temp.path().join("second.dy");
        export_config_only(&conn, 1, &second, &ExportControl::new()).unwrap();
        assert_eq!(
            package(&second).1["ai_binding"],
            json!({"enabled":false,"toolchain_id":"old-ai","timeout_ms":1234})
        );
        // Peewee TextField accepts UTF-8 BLOB storage and does not trim IDs.
        conn.execute(
            "UPDATE test_config_ai_binding_table SET toolchain_id=X'206F6C642D616920'",
            [],
        )
        .unwrap();
        let third = temp.path().join("third.dy");
        export_config_only(&conn, 1, &third, &ExportControl::new()).unwrap();
        assert_eq!(package(&third).1["ai_binding"]["toolchain_id"], " old-ai ");
    }

    #[test]
    fn malformed_binding_and_missing_config_do_not_replace_target() {
        let temp = tempfile::tempdir().unwrap();
        let conn = fixture(temp.path());
        conn.execute(
            "INSERT INTO test_config_ai_binding_table VALUES (1,1,1,'old-ai','bad')",
            [],
        )
        .unwrap();
        let path = temp.path().join("existing.dy");
        fs::write(&path, b"old package").unwrap();
        assert!(export_config_only(&conn, 1, &path, &ExportControl::new()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old package");
        assert!(export_config_only(&conn, 99, &path, &ExportControl::new()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old package");
    }

    #[test]
    fn accepted_cancellation_keeps_existing_target() {
        let temp = tempfile::tempdir().unwrap();
        let conn = fixture(temp.path());
        let path = temp.path().join("existing.dy");
        fs::write(&path, b"old package").unwrap();
        let control = ExportControl::new();
        assert_eq!(control.cancel(), CancelOutcome::Accepted);
        assert!(export_config_only(&conn, 1, &path, &control).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old package");
    }

    #[test]
    fn publisher_rejects_golden_target_and_hardlink_even_when_not_packaged() {
        let temp = tempfile::tempdir().unwrap();
        let conn = fixture(temp.path());
        let golden = temp.path().join("not-needed-golden.wav");
        let alias = temp.path().join("alias.dy");
        fs::write(&golden, b"important sample").unwrap();
        fs::hard_link(&golden, &alias).unwrap();
        for target in [&golden, &alias] {
            assert!(export_config_only(&conn, 1, target, &ExportControl::new())
                .unwrap_err()
                .contains("黄金样本"));
            assert_eq!(fs::read(&golden).unwrap(), b"important sample");
            assert_eq!(fs::read(&alias).unwrap(), b"important sample");
        }
    }

    #[cfg(windows)]
    #[test]
    fn legacy_golden_export_requires_the_rounded_configuration_window() {
        use crate::config_package_import::read_config_package;
        use crate::wav_store::{FinishMode, WavOutcome, WavSpec, WavStore};

        let temp = tempfile::tempdir().unwrap();
        let conn = fixture(temp.path());
        conn.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN record_duration REAL DEFAULT 0.2;
             ALTER TABLE test_config_table ADD COLUMN analysis_duration REAL DEFAULT 0.106;
             ALTER TABLE test_config_table ADD COLUMN analysis_window_offset_ms INTEGER DEFAULT 1;
             ALTER TABLE test_config_table ADD COLUMN input_device_samplerate REAL DEFAULT 44100;
             ALTER TABLE channel_config_table ADD COLUMN golden_sample_source_channel INTEGER DEFAULT 0;
             ALTER TABLE channel_config_table ADD COLUMN golden_sample_start_sample INTEGER DEFAULT 0;
             ALTER TABLE channel_config_table ADD COLUMN golden_sample_start_ms INTEGER DEFAULT 0;
             ALTER TABLE channel_config_table ADD COLUMN golden_sample_duration_ms INTEGER DEFAULT 106;
             ALTER TABLE channel_config_table ADD COLUMN golden_sample_num_samples INTEGER;
             ALTER TABLE channel_config_table ADD COLUMN golden_sample_sample_rate REAL;",
        )
        .unwrap();
        let root = temp.path().join("golden_samples");
        let managed = root.join("config_1");
        fs::create_dir_all(&managed).unwrap();
        let bind_clip = |name: &str, sample_rate: u32, frames: usize| {
            let path = managed.join(name);
            let spec = WavSpec {
                sample_rate,
                channels: 1,
                expected_frames: frames as u64,
            };
            let mut wav = WavStore::create_new(&path, spec).unwrap();
            wav.append(&vec![0.125; frames]).unwrap();
            assert_eq!(
                wav.finish(FinishMode::Complete).outcome,
                WavOutcome::Complete
            );
            conn.execute(
                "UPDATE channel_config_table SET golden_sample_path=?1, golden_sample_num_samples=?2,
                 golden_sample_sample_rate=?3 WHERE config_id=1",
                rusqlite::params![path.to_str().unwrap(), frames, sample_rate],
            )
            .unwrap();
            path
        };

        let target = temp.path().join("existing.dy");
        fs::write(&target, b"previous package").unwrap();
        for (name, rate, frames, expected_error) in [
            ("earlier.wav", 44_100, 4674, "4675 帧"),
            ("wrong-rate.wav", 48_000, 4675, "采样率与输入配置不符"),
        ] {
            let path = bind_clip(name, rate, frames);
            let original_wav = fs::read(&path).unwrap();
            let error = export_config_with_golden(&conn, 1, &target, &root, &ExportControl::new())
                .unwrap_err();
            assert!(
                error.contains(expected_error) && error.contains("重新裁切"),
                "{error}"
            );
            assert_eq!(fs::read(&target).unwrap(), b"previous package");
            assert_eq!(fs::read(path).unwrap(), original_wav);
        }

        let without_golden = temp.path().join("config-only.dy");
        assert_eq!(
            export_config_only(&conn, 1, &without_golden, &ExportControl::new())
                .unwrap()
                .golden_samples,
            0
        );

        let compatible_source = bind_clip("compatible.wav", 44_100, 4675);
        let summary =
            export_config_with_golden(&conn, 1, &target, &root, &ExportControl::new()).unwrap();
        assert_eq!(summary.golden_samples, 1);
        let imported = read_config_package(fs::File::open(target).unwrap(), &|| false).unwrap();
        assert_eq!(
            imported.golden_samples[&0],
            fs::read(compatible_source).unwrap()
        );
    }

    #[test]
    fn binding_parser_rejects_unrepresentable_timeout_and_missing_columns() {
        assert!(binding_from_row(&json!({"enabled":true,"toolchain_id":"x"})).is_err());
        assert!(
            binding_from_row(&json!({"enabled":true,"toolchain_id":"x","timeout_ms":"bad"}))
                .is_err()
        );
        assert!(binding_from_row(
            &json!({"enabled":true,"toolchain_id":{"$sqlite_blob_base64":"/w=="},"timeout_ms":null})
        )
        .is_err());
        assert_eq!(
            binding_from_row(&json!({"enabled":0,"toolchain_id":"", "timeout_ms":{"$sqlite_integer":"9007199254740993"}})).unwrap(),
            AiBinding { enabled:false, toolchain_id:Some(String::new()), timeout_ms:Some(9_007_199_254_740_993) }
        );
    }

    #[test]
    fn utc_timestamp_uses_one_clock_read_with_microseconds() {
        let conn = Connection::open_in_memory().unwrap();
        let time = UNIX_EPOCH + Duration::new(1_709_164_800, 123_456_789);
        assert_eq!(
            utc_timestamp(&conn, time).unwrap(),
            "2024-02-29T00:00:00.123456Z"
        );
        assert!(utc_timestamp(&conn, UNIX_EPOCH - Duration::from_secs(1)).is_err());
    }

    #[test]
    #[ignore = "requires legacy Python with PyQt6, Peewee, NumPy and SciPy"]
    fn actual_legacy_database_and_importer_round_trip_packages() {
        use crate::config_package_import::read_config_package;
        use std::process::Command;

        let project = std::env::var_os("JINGCHEN_TEST_PROJECT_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .to_owned()
            });
        let script = project.join("rust-backend/tests/config_package_legacy_fixture.py");
        let temp = tempfile::tempdir().unwrap();
        let python = |args: &[&std::ffi::OsStr]| {
            let result = Command::new("python")
                .current_dir(&project)
                .env("QT_QPA_PLATFORM", "offscreen")
                .env("OPENBLAS_NUM_THREADS", "1")
                .env("OMP_NUM_THREADS", "1")
                .env("MKL_NUM_THREADS", "1")
                .args(args)
                .output()
                .expect("Python is required");
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        python(&[
            script.as_os_str(),
            "generate".as_ref(),
            temp.path().as_os_str(),
        ]);
        let conn = Connection::open(temp.path().join("source.db")).unwrap();
        let output = temp.path().join("rust-from-database.dy");
        export_config_only(&conn, 1, &output, &ExportControl::new()).unwrap();
        let (old_manifest, old_payload, old_names) =
            package(&temp.path().join("python-default.dy"));
        let (new_manifest, new_payload, new_names) = package(&output);
        assert_eq!(old_names, new_names);
        for field in ["format", "format_version", "app", "contents"] {
            assert_eq!(old_manifest[field], new_manifest[field]);
        }
        assert_eq!(old_payload, new_payload);
        let old = read_config_package(
            fs::File::open(temp.path().join("python.dy")).unwrap(),
            &|| false,
        )
        .unwrap();
        assert_eq!(old.config, old_payload["config"]);
        assert_eq!(
            serde_json::to_value(&old.ai_binding).unwrap(),
            old_payload["ai_binding"]
        );
        assert!(old.contents.golden_samples);
        assert_eq!(
            old.golden_samples.keys().copied().collect::<Vec<_>>(),
            [0, 1]
        );
        for (index, asset) in &old.golden_samples {
            let source = old.config["channels"][*index as usize]["golden_sample_path"]
                .as_str()
                .unwrap();
            assert_eq!(*asset, fs::read(source).unwrap());
        }
        let default = read_config_package(fs::File::open(&output).unwrap(), &|| false).unwrap();
        assert!(!default.contents.golden_samples);
        assert!(default.golden_samples.is_empty());
        assert_eq!(default.config, old.config);
        let embedded = read_config_package(
            fs::File::open(temp.path().join("python-with-ai.dy")).unwrap(),
            &|| false,
        )
        .unwrap();
        assert!(embedded.contents.ai_package);
        assert_eq!(
            embedded.ai_toolchain_metadata.unwrap().toolchain_id,
            "fixture-ai"
        );
        assert_eq!(embedded.golden_samples, old.golden_samples);

        #[cfg(windows)]
        {
            let target = temp.path().join("rust.dy");
            let root = temp.path().join("source-golden");
            let summary =
                export_config_with_golden(&conn, 1, &target, &root, &ExportControl::new()).unwrap();
            assert_eq!(summary.golden_samples, 2);
            let new = read_config_package(fs::File::open(&target).unwrap(), &|| false).unwrap();
            assert_eq!(new.golden_samples, old.golden_samples);
            assert_eq!(new.config, old.config);
            assert_eq!(new.ai_binding, old.ai_binding);
            fs::copy(&output, temp.path().join("rust-default.dy")).unwrap();
            python(&[
                script.as_os_str(),
                "verify".as_ref(),
                temp.path().as_os_str(),
            ]);

            // Missing second sample leaves the previous good archive intact.
            conn.execute(
                "CREATE TABLE IF NOT EXISTS audio_data_table (file_path TEXT)",
                [],
            )
            .unwrap();
            let before = fs::read(&target).unwrap();
            let path = old.config["channels"][1]["golden_sample_path"]
                .as_str()
                .unwrap();
            fs::rename(path, root.join("saved-channel-1.wav")).unwrap();
            let error = export_config_with_golden(&conn, 1, &target, &root, &ExportControl::new())
                .unwrap_err();
            assert!(error.contains("物理通道 1"), "{error}");
            assert_eq!(fs::read(&target).unwrap(), before);
        }

        let import = r#"
import runpy, sys
from pathlib import Path
fixture = runpy.run_path(sys.argv[1])
root = Path(sys.argv[2])
db, config, ai, packages = fixture['services'](root / 'io-import.db', root / 'io-golden')
try:
    package = root / 'rust-from-database.dy'
    preview = packages.inspect_package(str(package))
    assert preview.contents == {'config': True, 'golden_samples': False, 'ai_toolchain': False, 'ai_package': False}
    result = packages.import_package(str(package), fixture['ConfigPackageImportDecision']())
    assert result.status == 'created' and result.ai_binding_status == 'no_ai_metadata'
    saved = config.load_config(result.config_id)
    assert saved['selected_channels'] == [0, 1]
    for channel in saved['channels']:
        assert channel['golden_sample_path'] is None
        assert channel['fft_golden_mode'] == 'off' and channel['oct_golden_mode'] == 'off'
    binding = ai.resolve_binding(result.config_id)
    assert not binding['enabled'] and binding['toolchain_id'] is None and binding['timeout_ms'] == 12345
finally:
    ai.shutdown()
    db.close()
"#;
        python(&[
            "-c".as_ref(),
            import.as_ref(),
            script.as_os_str(),
            temp.path().as_os_str(),
        ]);
    }
}
