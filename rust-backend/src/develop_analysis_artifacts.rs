//! Durable publication of develop's existing analysis-result-artifact format.
//! The returned proof pins the exact verified file through SQLite settlement.

#[cfg(feature = "production-audio")]
use crate::develop_analysis_store::{InitialAttempt, RegisteredAudio};
use crate::develop_run_judgment::{develop_uuid, read_saved_result, VerifiedSavedResult};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use jingchen_backend::anchored_wav::AnchoredDirectory;
use serde::de::IgnoredAny;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, (&'static str, String)>;
const MAX_NATIVE_RESULT_BYTES: u64 = 12 * 1024 * 1024;

pub(crate) struct PublishedAnalysisArtifact {
    database_path: PathBuf,
    attempt_id: String,
    config_id: i64,
    judgment: String,
    reference_json: String,
    #[cfg(feature = "production-audio")]
    verified_audio: Option<RegisteredAudio>,
    _artifact: VerifiedSavedResult<IgnoredAny>,
}

impl PublishedAnalysisArtifact {
    pub(crate) fn database_path(&self) -> &Path {
        &self.database_path
    }

    pub(crate) fn attempt_id(&self) -> &str {
        &self.attempt_id
    }

    pub(crate) fn config_id(&self) -> i64 {
        self.config_id
    }

    pub(crate) fn judgment(&self) -> &str {
        &self.judgment
    }

    pub(crate) fn reference_json(&self) -> &str {
        &self.reference_json
    }

    #[cfg(feature = "production-audio")]
    pub(crate) fn has_verified_ai(&self, attempt: &InitialAttempt) -> bool {
        self.attempt_id == attempt.attempt_id
            && self.verified_audio.as_ref() == Some(&attempt.audio)
    }
}

#[cfg(feature = "production-audio")]
pub(crate) fn publish_for_attempt(
    db_path: &Path,
    attempt: &InitialAttempt,
    judgment: &str,
    result: &Value,
    canceled: &impl Fn() -> bool,
) -> Result<PublishedAnalysisArtifact> {
    crate::develop_analysis_result::verify_published_ai(result, attempt, judgment)
        .map_err(error)?;
    let mut artifact = publish(db_path, &attempt.attempt_id, judgment, result, canceled)?;
    artifact.verified_audio = Some(attempt.audio.clone());
    Ok(artifact)
}

#[derive(Serialize)]
struct Payload<'a> {
    judgment: &'a str,
    result: &'a Value,
}

#[derive(Serialize)]
struct Reference<'a> {
    schema: &'static str,
    codec: &'static str,
    artifact_file: &'a str,
    uncompressed_bytes: u64,
    compressed_bytes: u64,
    judgment: &'a str,
    sha256: &'a str,
}

pub(crate) fn publish(
    db_path: &Path,
    attempt_id: &str,
    judgment: &str,
    result: &Value,
    canceled: &impl Fn() -> bool,
) -> Result<PublishedAnalysisArtifact> {
    if !develop_uuid(attempt_id) || !matches!(judgment, "PASS" | "FAIL") {
        return Err(error("分析结果的尝试身份、原判定或结构无效"));
    }
    let config_id = result["displayed_config_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| error("已完成分析缺少配置身份"))?;
    let status = if judgment == "PASS" { "pass" } else { "fail" };
    let valid_window = result["analysis_window"].as_array().is_some_and(|window| {
        if let [start, end] = window.as_slice() {
            return start
                .as_f64()
                .zip(end.as_f64())
                .is_some_and(|(start, end)| start >= 0.0 && end > start);
        }
        false
    });
    if result["summary_payload"]["overall_status"].as_str() != Some(status)
        || !result["chart_payload"].is_object()
        || !valid_window
    {
        return Err(error("已完成分析的结论、图表或分析窗口无效"));
    }
    if canceled() {
        return Err(cancelled());
    }
    let directory = db_path
        .parent()
        .ok_or_else(|| error("独立运行库目录缺失"))?
        .join("run_results");
    std::fs::create_dir_all(&directory).map_err(error)?;
    let anchor = AnchoredDirectory::open(&directory).map_err(error)?;
    let root = anchor.resolved_guid_directory();
    let mut staged = tempfile::Builder::new()
        .prefix(".develop-")
        .suffix(".part")
        .tempfile_in(root)
        .map_err(error)?;
    let (uncompressed_bytes, sha256) = {
        let mut output = BoundedEncoder {
            encoder: ZlibEncoder::new(staged.as_file_mut(), Compression::new(3)),
            count: 0,
            digest: Sha256::new(),
            canceled,
        };
        serde_json::to_writer(&mut output, &Payload { judgment, result }).map_err(|failure| {
            if canceled() {
                cancelled()
            } else {
                error(failure)
            }
        })?;
        let BoundedEncoder {
            encoder,
            count,
            digest,
            canceled: _,
        } = output;
        encoder.finish().map_err(error)?.sync_all().map_err(error)?;
        (count, format!("{:x}", digest.finalize()))
    };
    if canceled() {
        return Err(cancelled());
    }

    let artifact_file = format!("{attempt_id}.{sha256}.json.zlib");
    let path = root.join(&artifact_file);
    let compressed_bytes = match staged.persist_noclobber(&path) {
        Ok(new_file) => {
            new_file.sync_all().map_err(error)?;
            new_file.metadata().map_err(error)?.len()
        }
        Err(failure) if failure.error.kind() == io::ErrorKind::AlreadyExists => {
            // An exact retry can reuse an existing compressed representation.
            // The original path remains untouched even if verification fails.
            std::fs::symlink_metadata(&path).map_err(error)?.len()
        }
        Err(failure) => return Err(error(failure.error)),
    };
    let reference_json = serde_json::to_string(&Reference {
        schema: "analysis-result-artifact/v1",
        codec: "zlib",
        artifact_file: &artifact_file,
        uncompressed_bytes,
        compressed_bytes,
        judgment,
        sha256: &sha256,
    })
    .map_err(error)?;
    let artifact = read_saved_result::<IgnoredAny>(
        db_path,
        &reference_json,
        attempt_id,
        judgment,
        MAX_NATIVE_RESULT_BYTES,
        canceled,
    )?;
    Ok(PublishedAnalysisArtifact {
        database_path: db_path.to_path_buf(),
        attempt_id: attempt_id.to_owned(),
        config_id,
        judgment: judgment.to_owned(),
        reference_json,
        #[cfg(feature = "production-audio")]
        verified_audio: None,
        _artifact: artifact,
    })
}

struct BoundedEncoder<W: Write, F> {
    encoder: ZlibEncoder<W>,
    count: u64,
    digest: Sha256,
    canceled: F,
}

impl<W: Write, F: Fn() -> bool> Write for BoundedEncoder<W, F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if (self.canceled)() {
            return Err(io::Error::other("分析结果保存已取消"));
        }
        if bytes.len() as u64 > MAX_NATIVE_RESULT_BYTES - self.count {
            return Err(io::Error::other("分析结果超过历史图表的单次显示容量"));
        }
        let written = self.encoder.write(bytes)?;
        self.count += written as u64;
        self.digest.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.encoder.flush()
    }
}

fn error(detail: impl std::fmt::Display) -> (&'static str, String) {
    ("ANALYSIS_ARTIFACT_ERROR", detail.to_string())
}

fn cancelled() -> (&'static str, String) {
    ("ANALYSIS_ARTIFACT_CANCELED", "分析结果保存已取消".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ATTEMPT: &str = "c0ffee31-24fa-4bd9-81a0-422785356b08";

    #[test]
    fn saves_the_develop_reference_and_blocks_modification_while_the_proof_is_retained() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("run_v2.db");
        let content = json!({"displayed_config_id":7,"analysis_window":[0.0,1.0],
            "summary_payload":{"overall_status":"pass","label":"冻结"},"chart_payload":{"0":{"spl":{"values_db":[40.0]}}}});
        let saved = publish(&db, ATTEMPT, "PASS", &content, &|| false).unwrap();
        assert_eq!(saved.database_path(), db);
        assert_eq!(saved.config_id(), 7);
        assert_eq!((saved.attempt_id(), saved.judgment()), (ATTEMPT, "PASS"));
        let stored: Value = serde_json::from_str(saved.reference_json()).unwrap();
        let path = directory
            .path()
            .join("run_results")
            .join(stored["artifact_file"].as_str().unwrap());
        assert_eq!(stored["compressed_bytes"], path.metadata().unwrap().len());
        let read = read_saved_result::<Value>(
            &db,
            saved.reference_json(),
            ATTEMPT,
            "PASS",
            MAX_NATIVE_RESULT_BYTES,
            &|| false,
        )
        .unwrap();
        assert_eq!(read.result, content);
        assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
        let repeated = publish(&db, ATTEMPT, "PASS", &content, &|| false).unwrap();
        assert_eq!(repeated.reference_json(), saved.reference_json());
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn never_replaces_a_damaged_attachment_at_an_existing_identity() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("run_v2.db");
        let result = json!({"displayed_config_id":7,"analysis_window":[0.0,1.0],
            "summary_payload":{"overall_status":"fail"},"chart_payload":{}});
        let saved = publish(&db, ATTEMPT, "FAIL", &result, &|| false).unwrap();
        let reference: Value = serde_json::from_str(saved.reference_json()).unwrap();
        let path = directory
            .path()
            .join("run_results")
            .join(reference["artifact_file"].as_str().unwrap());
        drop(saved);
        std::fs::write(&path, b"damaged fixture").unwrap();
        assert!(publish(&db, ATTEMPT, "FAIL", &result, &|| false).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"damaged fixture");
    }
}
