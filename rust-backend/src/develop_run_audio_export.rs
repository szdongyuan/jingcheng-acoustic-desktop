//! Native runs' audio-only export in two-level collision-free ZIP format (`v3`).
//!
//! The portable format writes a root `manifest.json` and a complete mono WAV per
//! source channel at `audio/<ExportSlug>/<ExportSlug>_CH<N>.wav`. It retains every
//! original encoded sample without exporting a recovered prefix.

use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::SystemTime;

use jingchen_backend::anchored_wav::AnchoredDirectory;
use jingchen_backend::develop_capture_audio::DevelopArtifactIdentity;
use jingchen_backend::wall_clock::timestamp_parts;
use jingchen_backend::wav_calibration_metadata::build_single_channel_metadata;
use jingchen_backend::wav_store::{checked_riff_size, WavContainer, WavSpec};
use jingchen_backend::wav_validation::WavEncoding;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    FileDispositionInfo, FileIdInfo, FileRenameInfo, FileStandardInfo,
    GetFileInformationByHandleEx, SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_STANDARD_INFO,
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

use crate::develop_analysis_store::AnalysisStore;
use crate::develop_capture_recovery_rpc::{open_analysis_capture, AnalysisCaptureInput};
use crate::develop_excel_export::parse_utc_timestamp;
use crate::develop_run_history::{open_read_only, schema_version};
use crate::develop_run_judgment::{canonical_readable_run_id, develop_run_id, develop_uuid};

type Result<T> = std::result::Result<T, (&'static str, String)>;
const ROOT_MANIFEST: &str = "manifest.json";
const BLOCK_BYTES: usize = 64 * 1024;
pub(crate) const MAX_BATCH_RECORDS: usize = 100;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunAudioExportSelection {
    pub(crate) run_id: String,
    pub(crate) audio_id: String,
}

pub(crate) fn validate_selection(selections: &[RunAudioExportSelection]) -> Result<()> {
    if selections.is_empty() || selections.len() > MAX_BATCH_RECORDS {
        return Err(invalid(&format!(
            "请选择 1 至 {MAX_BATCH_RECORDS} 条已登记录音"
        )));
    }
    let mut runs = BTreeSet::new();
    let mut audio = BTreeSet::new();
    for (index, each) in selections.iter().enumerate() {
        if !develop_run_id(&each.run_id) || !develop_uuid(&each.audio_id) {
            if selections.len() == 1 {
                return Err(invalid("导出需要可核对的运行及音频编号"));
            }
            return Err(invalid(&format!(
                "第 {} 条录音的运行或音频编号无效",
                index + 1
            )));
        }
        if !runs.insert(each.run_id.as_str()) || !audio.insert(each.audio_id.as_str()) {
            return Err(invalid(&format!(
                "第 {} 条录音（运行 {}）重复选中了运行或音频",
                index + 1,
                each.run_id
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub(crate) struct ExportedRunAudio {
    pub(crate) path: PathBuf,
    pub(crate) run_id: String,
    pub(crate) audio_id: String,
    pub(crate) sample_rate_hz: u32,
    pub(crate) frame_count: u64,
    pub(crate) source_channels: Vec<u16>,
    pub(crate) pcm16_sha256: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct ExportedRunAudioBatch {
    pub(crate) path: PathBuf,
    pub(crate) records: Vec<ExportedRunAudioRecord>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ExportedRunAudioRecord {
    pub(crate) run_id: String,
    pub(crate) audio_id: String,
    pub(crate) sample_rate_hz: u32,
    pub(crate) frame_count: u64,
    pub(crate) source_channels: Vec<u16>,
    pub(crate) pcm16_sha256: String,
}

pub(crate) fn export_authorized<T>(
    db_path: &Path,
    run_id: &str,
    audio_id: &str,
    target_zip: &Path,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
    authorize_publish: impl FnOnce() -> Result<T>,
) -> Result<(ExportedRunAudio, T)> {
    let selection = RunAudioExportSelection {
        run_id: run_id.into(),
        audio_id: audio_id.into(),
    };
    let (exported, permission) = export_batch_authorized(
        db_path,
        &[selection],
        target_zip,
        cancelled,
        authorize_publish,
    )?;
    let record = exported
        .records
        .into_iter()
        .next()
        .expect("one authorized recording");
    Ok((
        ExportedRunAudio {
            path: exported.path,
            run_id: record.run_id,
            audio_id: record.audio_id,
            sample_rate_hz: record.sample_rate_hz,
            frame_count: record.frame_count,
            source_channels: record.source_channels,
            pcm16_sha256: record.pcm16_sha256,
        },
        permission,
    ))
}

/// Publish one archive only after every selected recording and the written
/// ZIP have been verified. The caller's authorization can hold all selected
/// run-result leases through the final registration readback and rename.
pub(crate) fn export_batch_authorized<T>(
    db_path: &Path,
    selections: &[RunAudioExportSelection],
    target_zip: &Path,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
    authorize_publish: impl FnOnce() -> Result<T>,
) -> Result<(ExportedRunAudioBatch, T)> {
    validate_selection(selections)?;
    check_cancel(&cancelled)?;
    let target = Destination::open(target_zip)?;
    let store = AnalysisStore::new(db_path);
    let mut slug_allocator = ExportSlugAllocator::new();
    let mut prepared = Vec::with_capacity(selections.len());
    for (index, selection) in selections.iter().enumerate() {
        check_cancel(&cancelled)?;
        prepared.push(
            PreparedRun::open(
                &store,
                db_path,
                selection,
                index + 1,
                &mut slug_allocator,
                &cancelled,
            )
            .map_err(|error| selection_error(selections, index, error))?,
        );
    }

    let root = package_manifest(db_path, &prepared)?;
    let mut staged = target.stage()?;
    let mut written = Vec::with_capacity(prepared.len());
    {
        let mut zip = ZipWriter::new(&mut staged.file);
        check_cancel(&cancelled)?;
        write_manifest(&mut zip, ROOT_MANIFEST, &root)?;
        for (index, run) in prepared.iter_mut().enumerate() {
            written.push(
                run.write_zip(&mut zip, &target, &cancelled)
                    .map_err(|error| selection_error(selections, index, error))?,
            );
        }
        zip.finish().map_err(failure)?;
    }
    staged.file.sync_all().map_err(failure)?;
    verify_package(
        &mut staged.file,
        &root,
        &prepared,
        &written,
        selections,
        &cancelled,
    )?;
    let records = prepared
        .iter()
        .zip(&written)
        .map(|(run, verified)| run.export_report(verified))
        .collect();
    check_cancel(&cancelled)?;
    let permission = authorize_publish()?;
    for (index, run) in prepared.iter().enumerate() {
        check_cancel(&cancelled)?;
        run.recheck(db_path, &store)
            .map_err(|error| selection_error(selections, index, error))?;
    }
    check_cancel(&cancelled)?;
    target.publish(staged)?;
    Ok((
        ExportedRunAudioBatch {
            path: target_zip.to_owned(),
            records,
        },
        permission,
    ))
}

fn selection_error(
    selections: &[RunAudioExportSelection],
    index: usize,
    error: (&'static str, String),
) -> (&'static str, String) {
    if selections.len() == 1 || error.0 == "RUN_AUDIO_EXPORT_CANCELLED" {
        return error;
    }
    let selection = &selections[index];
    (
        error.0,
        format!(
            "第 {} 条录音（运行 {}）：{}",
            index + 1,
            selection.run_id,
            error.1
        ),
    )
}

struct PreparedRun {
    source: AnalysisCaptureInput,
    facts: Terminal,
    channel_order: Vec<u16>,
    manifest: RecordManifest,
    mono: WavSpec,
    header_len: u64,
    trailer_bytes: u64,
}

struct WrittenAudio {
    source_digest: [u8; 32],
    channel_digests: Vec<[u8; 32]>,
}

impl PreparedRun {
    fn open(
        store: &AnalysisStore<'_>,
        db_path: &Path,
        selection: &RunAudioExportSelection,
        sequence: usize,
        slug_allocator: &mut ExportSlugAllocator,
        cancelled: &(impl Fn() -> bool + Clone + Send + 'static),
    ) -> Result<Self> {
        let RunAudioExportSelection { run_id, audio_id } = selection;
        let registered = store.registered_audio(run_id, audio_id)?;
        let facts = read_terminal(db_path, run_id)?;
        let source = open_analysis_capture(db_path, &registered, cancelled.clone())?;
        if source.run_state != facts.state || source.causal_revision != facts.causal_revision {
            return Err(invalid("运行状态在导出核验时发生变化"));
        }

        let frozen: Value = serde_json::from_str(source.config_json()).map_err(failure)?;
        let calibration: Value =
            serde_json::from_str(source.calibration_json()).map_err(failure)?;
        let (_, hardware, _) = registered.frozen_inputs();
        let hardware: Value = serde_json::from_str(hardware).map_err(failure)?;
        let identity = DevelopArtifactIdentity::deserialize(&hardware["capture_artifacts"])
            .map_err(failure)?;
        let channels = channel_order(&frozen, registered.channel_count)?;
        let mono = WavSpec {
            sample_rate: registered.sample_rate_hz,
            channels: 1,
            expected_frames: registered.frame_count,
        };
        let encoding = identity.encoding().map_err(failure)?;
        let header_len = identity.header_bytes;
        if identity.payload_bytes(registered.frame_count).map_err(failure)?
            .checked_add(header_len)
            .and_then(|bytes| bytes.checked_add(identity.trailer_bytes))
            != Some(registered.byte_size)
        {
            return Err(invalid("登记的 WAV 不是可导出的完整原生 RIFF"));
        }
        let manifest = RecordManifest::new(
            sequence,
            run_id,
            &facts,
            &frozen,
            &calibration,
            &channels,
            mono,
            encoding,
            slug_allocator,
        )?;
        Ok(Self {
            source,
            facts,
            channel_order: channels,
            manifest,
            mono,
            header_len,
            trailer_bytes: identity.trailer_bytes,
        })
    }

    fn write_zip(
        &mut self,
        zip: &mut ZipWriter<&mut File>,
        target: &Destination,
        cancelled: &impl Fn() -> bool,
    ) -> Result<WrittenAudio> {
        let source_digest = self.source.verified_pcm_digest(cancelled)?.sha256;
        let channel_count = self.source.registered_audio().channel_count;
        let mut spool =
            tempfile::tempfile_in(target.directory.resolved_guid_directory()).map_err(failure)?;
        let channel_digests = self.source.with_verified_pcm(cancelled, |input| {
            input
                .seek(SeekFrom::Start(self.header_len))
                .map_err(failure)?;
            split_samples(
                input,
                &mut spool,
                channel_count,
                self.manifest.sample_bytes,
                self.manifest.pcm_len,
                self.trailer_bytes,
                &source_digest,
                cancelled,
            )
        })??;
        self.manifest.write(zip, &mut spool, cancelled)?;
        Ok(WrittenAudio {
            source_digest,
            channel_digests,
        })
    }

    fn recheck(&self, db_path: &Path, store: &AnalysisStore<'_>) -> Result<()> {
        let registered = self.source.registered_audio();
        if read_terminal(db_path, &registered.run_id)? != self.facts
            || store.registered_audio(&registered.run_id, &registered.audio_id)? != *registered
        {
            return Err(invalid("运行或音频登记在导出期间发生变化"));
        }
        Ok(())
    }

    fn export_report(&self, written: &WrittenAudio) -> ExportedRunAudioRecord {
        let registered = self.source.registered_audio();
        ExportedRunAudioRecord {
            run_id: registered.run_id.clone(),
            audio_id: registered.audio_id.clone(),
            sample_rate_hz: self.mono.sample_rate,
            frame_count: self.mono.expected_frames,
            source_channels: self.channel_order.clone(),
            pcm16_sha256: hex(&written.source_digest),
        }
    }
}

#[cfg(test)]
fn export(
    db_path: &Path,
    run_id: &str,
    audio_id: &str,
    target_zip: &Path,
    cancel: Arc<AtomicBool>,
) -> Result<ExportedRunAudio> {
    export_authorized(
        db_path,
        run_id,
        audio_id,
        target_zip,
        move || cancel.load(Ordering::Acquire),
        || Ok(()),
    )
    .map(|(report, ())| report)
}

#[derive(Debug, PartialEq, Eq)]
struct Terminal {
    state: String,
    causal_revision: i64,
    accepted_at: String,
    terminal_at: Option<String>,
    terminal_code: Option<String>,
    judgment: Option<String>,
    judgment_source: String,
    judged_at: Option<String>,
    manual_revision: Option<i64>,
    fault_type: Option<String>,
}

fn read_terminal(db_path: &Path, run_id: &str) -> Result<Terminal> {
    let conn = open_read_only(db_path)?.ok_or_else(|| invalid("没有运行数据库"))?;
    schema_version(&conn)?;
    let facts = conn.query_row(
        "SELECT state,causal_revision,accepted_at,terminal_at,terminal_code,judgment,judgment_source,
                judged_at,manual_judgment_revision,fault_type
         FROM main.run WHERE run_id=?1 COLLATE BINARY AND ingress_kind='CAPTURED'",
        [run_id],
        |row| Ok(Terminal {
            state: row.get(0)?, causal_revision: row.get(1)?, accepted_at: row.get(2)?,
            terminal_at: row.get(3)?, terminal_code: row.get(4)?, judgment: row.get(5)?,
            judgment_source: row.get(6)?, judged_at: row.get(7)?, manual_revision: row.get(8)?,
            fault_type: row.get(9)?,
        }),
    ).optional().map_err(failure)?.ok_or_else(|| invalid("没有可核对的原生录音运行"))?;
    if facts.causal_revision <= 0
        || !utc(&facts.accepted_at)
        || !facts.terminal_at.as_deref().is_some_and(utc)
        || !facts
            .terminal_code
            .as_deref()
            .is_some_and(|text| !text.is_empty())
        || !matches!(
            facts.state.as_str(),
            "SUCCEEDED" | "NO_RESULT" | "FAILED" | "CANCELED" | "INTERRUPTED"
        )
        || facts.result().is_none()
    {
        return Err(invalid("仅可导出具有完整终态与判定凭据的运行"));
    }
    Ok(facts)
}

impl Terminal {
    fn result(&self) -> Option<&'static str> {
        let judgment = self.judgment.as_deref();
        let valid_judgment =
            matches!(judgment, Some("PASS" | "FAIL")) && self.judged_at.as_deref().is_some_and(utc);
        match self.judgment_source.as_str() {
            "AUTOMATIC"
                if valid_judgment
                    && self.state == "SUCCEEDED"
                    && self.manual_revision.is_none()
                    && self.fault_type.is_none() => {}
            "MANUAL"
                if valid_judgment
                    && self.manual_revision.is_some_and(|revision| revision > 0)
                    && self
                        .fault_type
                        .as_deref()
                        .is_none_or(|fault| !fault.is_empty() && judgment == Some("FAIL")) => {}
            "NONE"
                if judgment.is_none()
                    && self.judged_at.is_none()
                    && self.manual_revision.is_none()
                    && self.fault_type.is_none() => {}
            _ => return None,
        }
        match judgment {
            Some("PASS") => Some("OK"),
            Some("FAIL") => Some("NG"),
            None if self.state == "NO_RESULT" => Some("NO_RESULT"),
            None if matches!(self.state.as_str(), "FAILED" | "CANCELED" | "INTERRUPTED") => {
                Some("ERROR")
            }
            _ => None,
        }
    }
}

fn utc(text: &str) -> bool {
    if text.len() != 27
        || !text.bytes().enumerate().all(|(index, value)| match index {
            4 | 7 => value == b'-',
            10 => value == b'T',
            13 | 16 => value == b':',
            19 => value == b'.',
            26 => value == b'Z',
            _ => value.is_ascii_digit(),
        })
    {
        return false;
    }
    let year: u16 = text[..4].parse().unwrap();
    let month: usize = text[5..7].parse().unwrap();
    let day: u8 = text[8..10].parse().unwrap();
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = [
        0,
        31,
        28 + u8::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    year > 0
        && days.get(month).is_some_and(|max| (1..=*max).contains(&day))
        && &text[11..13] < "24"
        && &text[14..16] < "60"
        && &text[17..19] < "60"
}

fn channel_order(frozen: &Value, count: u16) -> Result<Vec<u16>> {
    let mapping = &frozen["channel_mapping"];
    let channels: Vec<u16> =
        serde_json::from_value(mapping["channel_order"].clone()).map_err(failure)?;
    if frozen["schema"] != "analysis-input/v1"
        || mapping["schema"] != "audio-channel-map/v1"
        || channels.len() != usize::from(count)
        || channels.is_empty()
        || channels.iter().collect::<BTreeSet<_>>().len() != channels.len()
    {
        return Err(invalid("冻结配置的原始通道顺序无效"));
    }
    Ok(channels)
}

fn split_samples(
    input: &mut (impl Read + ?Sized),
    output: &mut File,
    channel_count: u16,
    sample_bytes: usize,
    pcm_len: u64,
    trailer_bytes: u64,
    expected: &[u8; 32],
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<[u8; 32]>> {
    let channels = usize::from(channel_count);
    let frame_width = channels * sample_bytes;
    let block_frames = (BLOCK_BYTES / frame_width).max(1);
    let mut pcm = vec![0; block_frames * frame_width];
    let mut mono = vec![0; block_frames * sample_bytes];
    let mut digest = Sha256::new();
    let mut channel_digests = vec![Sha256::new(); channels];
    // The pinned source verifier matched this frame count to the WAV data chunk.
    let mut position = 0;
    while position != pcm_len {
        check_cancel(cancelled)?;
        let frames = ((pcm_len - position) / sample_bytes as u64).min(block_frames as u64) as usize;
        let batch = &mut pcm[..frames * frame_width];
        input.read_exact(batch).map_err(failure)?;
        digest.update(&*batch);
        let channel_batch = &mut mono[..frames * sample_bytes];
        for (channel, hasher) in channel_digests.iter_mut().enumerate() {
            let offset = channel * sample_bytes;
            for (dst, frame) in channel_batch
                .chunks_exact_mut(sample_bytes)
                .zip(batch.chunks_exact(frame_width))
            {
                dst.copy_from_slice(&frame[offset..offset + sample_bytes]);
            }
            output
                .seek(SeekFrom::Start(pcm_len * channel as u64 + position))
                .map_err(failure)?;
            output.write_all(channel_batch).map_err(failure)?;
            hasher.update(&*channel_batch);
        }
        position += (frames * sample_bytes) as u64;
    }
    if &<[u8; 32]>::from(digest.finalize()) != expected {
        return Err(invalid("复制的完整 PCM 样本与原生录音封存摘要不符"));
    }
    let copied = copy_bounded(input, &mut io::sink(), trailer_bytes, cancelled)?;
    if copied != trailer_bytes || input.read(&mut [0]).map_err(failure)? != 0 {
        return Err(invalid("原生录音 WAV 尾部长度与登记不符"));
    }
    Ok(channel_digests
        .into_iter()
        .map(|digest| digest.finalize().into())
        .collect())
}

fn package_manifest(db_path: &Path, runs: &[PreparedRun]) -> Result<Vec<u8>> {
    let conn = open_read_only(db_path)?.ok_or_else(|| invalid("没有运行数据库"))?;
    let (date, micros) = timestamp_parts(&conn, SystemTime::now(), 0).map_err(failure)?;
    let records: Vec<_> = runs.iter().map(|run| run.manifest.record_json.clone()).collect();
    let audio_files: usize = runs.iter().map(|run| run.manifest.channels.len()).sum();
    serde_json::to_vec(&json!({
        "schema": "jingcheng-run-audio-export/v3",
        "exported_at": format!("{date}.{micros:06}Z"),
        "counts": {
            "selected_runs": records.len(),
            "exported_runs": records.len(),
            "audio_files_emitted": audio_files,
        },
        "records": records,
    }))
    .map_err(failure)
}

struct RecordManifest {
    record_json: Value,
    channels: Vec<RecordChannel>,
    sample_bytes: usize,
    pcm_len: u64,
}

struct RecordChannel {
    path: String,
    header: Vec<u8>,
    trailer: Vec<u8>,
}

impl RecordChannel {
    fn byte_size(&self, pcm_len: u64) -> u64 {
        self.header.len() as u64 + pcm_len + self.trailer.len() as u64
    }
}

impl RecordManifest {
    #[allow(clippy::too_many_arguments)]
    fn new(
        sequence: usize,
        run_id: &str,
        facts: &Terminal,
        frozen: &Value,
        calibration: &Value,
        channels: &[u16],
        mono: WavSpec,
        encoding: WavEncoding,
        slug_allocator: &mut ExportSlugAllocator,
    ) -> Result<Self> {
        let workorder = &frozen["workorder"];
        let text = |keys: [&str; 2]| {
            keys.into_iter()
                .filter_map(|key| workorder[key].as_str())
                .map(|value| value.trim_matches(python_whitespace))
                .find(|value| !value.is_empty())
                .unwrap_or("")
        };
        let sn = text(["sn", "sn_code"]);
        let model = text(["model", "product_model"]);
        let base_slug = build_export_base_slug(
            run_id,
            sn,
            &facts.accepted_at,
            facts.judgment.as_deref(),
            facts.fault_type.as_deref(),
        )
        .map_err(|msg| invalid(&msg))?;
        let export_slug = slug_allocator.allocate(base_slug);
        let directory = format!("audio/{export_slug}");
        let sample_bytes = match encoding {
            WavEncoding::Pcm => 2,
            WavEncoding::IeeeFloat => 4,
        };
        let pcm_len = mono
            .expected_frames
            .checked_mul(sample_bytes as u64)
            .ok_or_else(|| invalid("单通道 RIFF 样本长度超限"))?;
        let mut entries = Vec::with_capacity(channels.len());
        let mut channel_items = Vec::with_capacity(channels.len());
        for (index, &source_channel) in channels.iter().enumerate() {
            let trailer = build_single_channel_metadata(source_channel, calibration)
                .map_err(failure)?
                .encode_info_list_chunk()
                .map_err(failure)?;
            let path = format!(
                "{directory}/{export_slug}_CH{}.wav",
                u32::from(source_channel) + 1
            );
            entries.push(json!({
                "position": index + 1,
                "source_channel": source_channel,
                "path": path,
            }));
            channel_items.push(RecordChannel {
                path,
                header: mono_header(mono, encoding, pcm_len, trailer.len())?,
                trailer,
            });
        }
        let record_json = json!({
            "sequence": sequence,
            "export_slug": export_slug,
            "directory": directory,
            "run": {"run_id": run_id, "accepted_at": facts.accepted_at, "sn": sn, "model": model},
            "outcome": {
                "result": facts.result().ok_or_else(|| invalid("无法确定运行导出的判定"))?,
                "judgment": facts.judgment,
                "judgment_source": facts.judgment_source,
                "fault_type": facts.fault_type,
            },
            "audio": {
                "selected": true,
                "status": "exported",
                "reason": null,
                "sample_rate_hz": mono.sample_rate,
                "frame_count": mono.expected_frames,
                "channels": entries,
            },
        });
        Ok(Self {
            record_json,
            channels: channel_items,
            sample_bytes,
            pcm_len,
        })
    }

    fn write(
        &self,
        zip: &mut ZipWriter<&mut File>,
        source: &mut File,
        cancelled: &impl Fn() -> bool,
    ) -> Result<()> {
        check_cancel(cancelled)?;
        source.seek(SeekFrom::Start(0)).map_err(failure)?;
        for item in &self.channels {
            check_cancel(cancelled)?;
            let options =
                zip_options().large_file(item.byte_size(self.pcm_len) >= u64::from(u32::MAX));
            zip.start_file(&item.path, options).map_err(failure)?;
            zip.write_all(&item.header).map_err(failure)?;
            if copy_bounded(source, zip, self.pcm_len, cancelled)? != self.pcm_len {
                return Err(invalid("暂存音频通道帧数不足"));
            }
            zip.write_all(&item.trailer).map_err(failure)?;
        }
        Ok(())
    }

    fn verify(
        &self,
        zip: &mut ZipArchive<&mut File>,
        start: usize,
        hashes: &[[u8; 32]],
        cancelled: &impl Fn() -> bool,
    ) -> Result<()> {
        check_cancel(cancelled)?;
        if self.channels.len() != hashes.len() {
            return Err(invalid("导出音频的通道摘要数量不符"));
        }
        for (index, (item, hash)) in self.channels.iter().zip(hashes).enumerate() {
            check_cancel(cancelled)?;
            let mut member = zip.by_index(start + index).map_err(failure)?;
            if member.name() != item.path || member.size() != item.byte_size(self.pcm_len) {
                return Err(invalid("压缩包中音频通道身份或长度不符"));
            }
            let mut header = vec![0; item.header.len()];
            member.read_exact(&mut header).map_err(failure)?;
            let mut digest = Sha256::new();
            let copied = copy_bounded(&mut member, &mut digest, self.pcm_len, cancelled)?;
            if copied != self.pcm_len
                || header != item.header
                || &<[u8; 32]>::from(digest.finalize()) != hash
            {
                return Err(invalid("压缩包读回的 WAV 头或 PCM 样本不符"));
            }
            let mut trailer = vec![0; item.trailer.len()];
            member.read_exact(&mut trailer).map_err(failure)?;
            if trailer != item.trailer || member.read(&mut [0]).map_err(failure)? != 0 {
                return Err(invalid("压缩包读回的 WAV 校准尾部不符"));
            }
        }
        Ok(())
    }
}

fn zip_options() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)
}

fn write_manifest(zip: &mut ZipWriter<&mut File>, path: &str, bytes: &[u8]) -> Result<()> {
    zip.start_file(path, zip_options()).map_err(failure)?;
    zip.write_all(bytes).map_err(failure)
}

fn verify_manifest(
    zip: &mut ZipArchive<&mut File>,
    index: usize,
    name: &str,
    bytes: &[u8],
) -> Result<()> {
    let mut member = zip.by_index(index).map_err(failure)?;
    if member.name() != name || member.size() != bytes.len() as u64 {
        return Err(invalid("导出清单身份或长度不符"));
    }
    let mut actual = Vec::with_capacity(bytes.len());
    member.read_to_end(&mut actual).map_err(failure)?;
    if actual != bytes {
        return Err(invalid("导出清单内容不符"));
    }
    Ok(())
}

fn verify_package(
    file: &mut File,
    root: &[u8],
    runs: &[PreparedRun],
    written: &[WrittenAudio],
    selections: &[RunAudioExportSelection],
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    file.seek(SeekFrom::Start(0)).map_err(failure)?;
    let mut zip = ZipArchive::new(file).map_err(failure)?;
    let expected_audio_files: usize = runs.iter().map(|run| run.manifest.channels.len()).sum();
    if runs.len() != written.len() || zip.len() != 1 + expected_audio_files {
        return Err(invalid("导出 ZIP 的文件数量不符"));
    }
    check_cancel(cancelled)?;
    verify_manifest(&mut zip, 0, ROOT_MANIFEST, root)?;
    let parsed_root: Value = serde_json::from_slice(root).map_err(failure)?;
    if parsed_root["schema"].as_str() != Some("jingcheng-run-audio-export/v3") {
        return Err(invalid("导出清单 schema 不符"));
    }
    let records = parsed_root["records"]
        .as_array()
        .filter(|arr| arr.len() == runs.len())
        .ok_or_else(|| invalid("导出清单记录数量不符"))?;
    let mut seen_upper = HashSet::with_capacity(1 + expected_audio_files);
    seen_upper.insert(ROOT_MANIFEST.to_uppercase());
    for (rec_entry, run) in records.iter().zip(runs) {
        let channels = rec_entry["audio"]["channels"]
            .as_array()
            .filter(|arr| arr.len() == run.manifest.channels.len())
            .ok_or_else(|| invalid("导出清单通道声明数量不符"))?;
        for (ch_entry, expected_ch) in channels.iter().zip(&run.manifest.channels) {
            let declared_path = ch_entry["path"]
                .as_str()
                .ok_or_else(|| invalid("导出清单通道路径缺失"))?;
            if declared_path != expected_ch.path || !valid_two_level_audio_path(declared_path) {
                return Err(invalid("导出清单通道路径无效"));
            }
            if !seen_upper.insert(declared_path.to_uppercase()) {
                return Err(invalid("导出压缩包存在大小写冲突路径"));
            }
        }
    }
    let mut start = 1;
    for (index, (run, audio)) in runs.iter().zip(written).enumerate() {
        run.manifest
            .verify(&mut zip, start, &audio.channel_digests, cancelled)
            .map_err(|error| selection_error(selections, index, error))?;
        start += run.manifest.channels.len();
    }
    Ok(())
}

fn mono_header(mono: WavSpec, encoding: WavEncoding, pcm_len: u64, trailer_len: usize) -> Result<Vec<u8>> {
    let mut header = match encoding {
        WavEncoding::Pcm => {
            if mono.pcm16_container().map_err(failure)? != WavContainer::Riff {
                return Err(invalid("单通道 RIFF 长度超限"));
            }
            mono.pcm16_finished_header()
        }
        WavEncoding::IeeeFloat => mono.float32_finished_header(),
    }.map_err(failure)?;
    let riff_size = checked_riff_size(header.len() as u64, pcm_len, trailer_len as u64).map_err(failure)?;
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Ok(header)
}

fn copy_bounded(
    source: &mut (impl Read + ?Sized),
    target: &mut impl Write,
    len: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<u64> {
    io::copy(
        &mut CancelReader {
            source: &mut source.take(len),
            cancelled,
        },
        target,
    )
    .map_err(failure)
}

struct CancelReader<'a, R, F> {
    source: &'a mut R,
    cancelled: &'a F,
}
impl<R: Read, F: Fn() -> bool> Read for CancelReader<'_, R, F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if (self.cancelled)() {
            return Err(io::Error::other("录音导出已取消"));
        }
        self.source.read(buffer)
    }
}

fn python_whitespace(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\x1c'..='\x1f')
}

#[derive(Default)]
pub(crate) struct ExportSlugAllocator {
    used_upper: HashSet<String>,
}

impl ExportSlugAllocator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn allocate(&mut self, base_slug: String) -> String {
        if self.used_upper.insert(base_slug.to_uppercase()) {
            return base_slug;
        }
        let mut suffix = 2usize;
        loop {
            let candidate = format!("{base_slug}_{suffix}");
            if self.used_upper.insert(candidate.to_uppercase()) {
                return candidate;
            }
            suffix += 1;
        }
    }
}

pub(crate) fn valid_two_level_audio_path(path: &str) -> bool {
    if path.contains('\\')
        || path
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return false;
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() != 3 || parts[0] != "audio" {
        return false;
    }
    let slug = parts[1];
    let file = parts[2];
    if slug.is_empty()
        || slug == "."
        || slug == ".."
        || slug.ends_with([' ', '.'])
        || reserved_windows(slug.split('.').next().unwrap_or(""))
    {
        return false;
    }
    let Some(rest) = file.strip_prefix(slug).and_then(|s| s.strip_prefix("_CH")) else {
        return false;
    };
    let Some(digits) = rest.strip_suffix(".wav") else {
        return false;
    };
    !digits.is_empty() && !digits.starts_with('0') && digits.bytes().all(|b| b.is_ascii_digit())
}

fn sanitize_path_token(raw: &str, max_chars: usize) -> Option<String> {
    let trimmed = raw.trim_matches(python_whitespace);
    if trimmed.is_empty() {
        return None;
    }
    let mut mapped = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        let clean = if ch.is_control()
            || python_whitespace(ch)
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            '_'
        } else {
            ch
        };
        if clean != '_' || !mapped.ends_with('_') {
            mapped.push(clean);
        }
    }
    let trimmed_edges = mapped.trim_matches(['.', ' ', '_']);
    if trimmed_edges.is_empty() {
        return None;
    }
    let guarded = if reserved_windows(trimmed_edges.split('.').next().unwrap_or("")) {
        format!("DEV_{trimmed_edges}")
    } else {
        trimmed_edges.to_owned()
    };
    let truncated: String = guarded.chars().take(max_chars).collect();
    let final_tok = truncated.trim_end_matches(['.', ' ', '_']);
    if final_tok.is_empty() {
        return None;
    }
    if reserved_windows(final_tok.split('.').next().unwrap_or("")) {
        let re_guarded: String = format!("DEV_{final_tok}").chars().take(max_chars).collect();
        let clean = re_guarded.trim_end_matches(['.', ' ', '_']).to_owned();
        return (!clean.is_empty()).then_some(clean);
    }
    Some(final_tok.to_owned())
}

pub(crate) fn sanitize_export_sn(raw: &str) -> String {
    sanitize_path_token(raw, 48).unwrap_or_else(|| "NOSN".to_owned())
}

pub(crate) fn sanitize_fault_tag(raw: &str) -> Option<String> {
    sanitize_path_token(raw, 24)
}

fn format_accepted_at_utc8(accepted_at_utc: &str) -> std::result::Result<String, String> {
    let (year, month, day, hour, minute, second, _micros) =
        parse_utc_timestamp(accepted_at_utc).map_err(|(_, msg)| msg)?;
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u32;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + i64::from(doe) - 719_468;

    let utc_secs =
        days * 86_400 + i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second);
    let utc8_secs = utc_secs + 8 * 3_600;
    let local_days = utc8_secs.div_euclid(86_400);
    let sec_of_day = utc8_secs.rem_euclid(86_400);
    let lh = sec_of_day / 3_600;
    let lm = (sec_of_day % 3_600) / 60;
    let ls = sec_of_day % 60;

    let z = local_days + 719_468;
    let l_era = z.div_euclid(146_097);
    let l_doe = z.rem_euclid(146_097);
    let l_yoe = (l_doe - l_doe / 1460 + l_doe / 36_524 - l_doe / 146_096) / 365;
    let l_y = l_yoe + l_era * 400;
    let l_doy = l_doe - (365 * l_yoe + l_yoe / 4 - l_yoe / 100);
    let l_mp = (5 * l_doy + 2) / 153;
    let l_day = l_doy - (153 * l_mp + 2) / 5 + 1;
    let l_month = if l_mp < 10 { l_mp + 3 } else { l_mp - 9 };
    let l_year = if l_month <= 2 { l_y + 1 } else { l_y };
    Ok(format!(
        "{l_year:04}{l_month:02}{l_day:02}_{lh:02}{lm:02}{ls:02}"
    ))
}

pub(crate) fn build_export_base_slug(
    run_id: &str,
    workorder_sn: &str,
    accepted_at_utc: &str,
    judgment: Option<&str>,
    fault_type: Option<&str>,
) -> std::result::Result<String, String> {
    let base_identity = if canonical_readable_run_id(run_id) {
        let suffix_start = run_id.len() - 23;
        let sn_token = &run_id[..suffix_start];
        let suffix = &run_id[suffix_start..];
        let trimmed_sn = workorder_sn.trim_matches(python_whitespace);
        if sn_token == "NOSN" && !trimmed_sn.is_empty() {
            format!("{}{suffix}", sanitize_export_sn(trimmed_sn))
        } else {
            run_id.to_owned()
        }
    } else if develop_uuid(run_id) {
        let sn_part = sanitize_export_sn(workorder_sn);
        let ts_utc8 = format_accepted_at_utc8(accepted_at_utc)?;
        let code6 = run_id[run_id.len() - 6..].to_ascii_uppercase();
        format!("{sn_part}_{ts_utc8}_{code6}")
    } else {
        return Err(format!("无效的运行编号：{run_id}"));
    };

    let outcome_tag = match judgment {
        Some("PASS") => "OK".to_owned(),
        Some("FAIL") => fault_type
            .and_then(sanitize_fault_tag)
            .unwrap_or_else(|| "NG".to_owned()),
        _ => "NG".to_owned(),
    };
    Ok(format!("{base_identity}_{outcome_tag}"))
}

fn reserved_windows(stem: &str) -> bool {
    let upper = stem.to_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            upper
                .strip_prefix(prefix)
                .is_some_and(|tail| matches!(tail.as_bytes(), [b'1'..=b'9']))
        })
}

struct Destination {
    directory: AnchoredDirectory,
    logical: PathBuf,
    physical: PathBuf,
}

impl Destination {
    fn open(path: &Path) -> Result<Self> {
        let leaf = path
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|leaf| {
                leaf.encode_utf16().count() <= 255
                    && !leaf
                        .chars()
                        .any(|ch| ch.is_control() || "<>:\"/\\|?*".contains(ch))
                    && !reserved_windows(leaf.split('.').next().unwrap_or("").trim_end())
            })
            .ok_or_else(|| invalid("导出文件名无效"))?;
        if !path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        {
            return Err(invalid("导出位置需要 .zip 文件名"));
        }
        let parent = path.parent().ok_or_else(|| invalid("导出文件缺少父目录"))?;
        let directory = AnchoredDirectory::open(parent).map_err(failure)?;
        let physical = directory.resolved_guid_directory().join(leaf);
        match fs::symlink_metadata(&physical) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(failure(error)),
            Ok(_) => return Err(invalid("导出路径已被占用")),
        }
        Ok(Self {
            directory,
            logical: path.to_owned(),
            physical,
        })
    }

    fn stage(&self) -> Result<StagedZip> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(failure)?;
        let path = self
            .directory
            .resolved_guid_directory()
            .join(format!(".develop-export-{}.part", hex(&random)));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(failure)?;
        Ok(StagedZip {
            file,
            published: false,
        })
    }

    fn publish(&self, mut staged: StagedZip) -> Result<()> {
        let identity = file_identity(&staged.file)?;
        let name: Vec<_> = self.physical.as_os_str().encode_wide().collect();
        let size = std::mem::size_of::<FILE_RENAME_INFO>() + name.len() * 2;
        let mut storage = vec![0u64; size.div_ceil(8)];
        let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // The backing buffer provides the structure's required alignment and
        // inline name. This rename uses the verified file handle and never
        // replaces an existing destination.
        let renamed = unsafe {
            (*info).Anonymous.ReplaceIfExists = false;
            (*info).FileNameLength = (name.len() * 2) as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
                name.len(),
            );
            SetFileInformationByHandle(
                staged.file.as_raw_handle(),
                FileRenameInfo,
                info.cast(),
                size as u32,
            )
        };
        if renamed == 0 {
            return Err(failure(io::Error::last_os_error()));
        }
        staged.published = true;
        let verify = || -> Result<()> {
            let probe = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&self.logical)
                .map_err(failure)?;
            if file_identity(&probe)? != identity || file_identity(&staged.file)? != identity {
                return Err(invalid("导出位置与已验证归档的文件身份不符"));
            }
            staged.file.sync_all().map_err(failure)
        };
        verify().map_err(|(_, detail)| ("RUN_AUDIO_EXPORT_UNCERTAIN", detail))
    }
}

struct StagedZip {
    file: File,
    published: bool,
}
impl Drop for StagedZip {
    fn drop(&mut self) {
        if !self.published {
            let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
            unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    FileDispositionInfo,
                    (&delete as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                );
            }
        }
    }
}

fn file_identity(file: &File) -> Result<(u64, [u8; 16])> {
    let meta = file.metadata().map_err(failure)?;
    let mut id = FILE_ID_INFO::default();
    let mut standard = FILE_STANDARD_INFO::default();
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            std::mem::size_of_val(&id) as u32,
        ) != 0
            && GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileStandardInfo,
                (&mut standard as *mut FILE_STANDARD_INFO).cast(),
                std::mem::size_of_val(&standard) as u32,
            ) != 0
    };
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !read
        || standard.Directory
        || standard.DeletePending
        || standard.NumberOfLinks != 1
    {
        return Err(invalid("导出文件不是可验证的独立普通文件"));
    }
    Ok((id.VolumeSerialNumber, id.FileId.Identifier))
}

fn check_cancel(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        Err(("RUN_AUDIO_EXPORT_CANCELLED", "录音导出已取消".into()))
    } else {
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn invalid(message: &str) -> (&'static str, String) {
    ("RUN_AUDIO_EXPORT_INVALID", message.into())
}

fn failure(error: impl std::fmt::Display) -> (&'static str, String) {
    ("RUN_AUDIO_EXPORT_FAILED", error.to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jingchen_backend::develop_capture_audio::{
        DevelopAudioSpec, DevelopAudioWriter, ProjectedChunk,
    };
    use jingchen_backend::playback_wav::WavStream;
    use jingchen_backend::wav_calibration_metadata::{
        build_capture_metadata, read_from_reader, RecordedChannelCalibration,
    };
    use jingchen_backend::wav_validation::validate_wav_and_hash;
    use rusqlite::{params, Connection};
    use std::io::Cursor;

    const RUN: &str = "12345678-1234-4321-8234-123456783101";
    const AUDIO: &str = "12345678-1234-4321-8234-123456783102";
    const SAVE: &str = "12345678-1234-4321-8234-123456783103";
    const ACCEPTED: &str = "2026-01-01T01:02:03.000000Z";
    const FINISHED: &str = "2026-01-01T01:02:04.000000Z";

    fn create_store(path: &Path) -> Connection {
        let connection = Connection::open(path).unwrap();
        connection.execute_batch(
            "PRAGMA application_id=1245924688; PRAGMA user_version=2;
             CREATE TABLE run(run_id TEXT PRIMARY KEY, ingress_kind TEXT, trigger_source TEXT,
               state TEXT, causal_revision INTEGER, config_id INTEGER, hardware_id INTEGER, config_snapshot_json TEXT,
               hardware_snapshot_json TEXT, calibration_snapshot_json TEXT, accepted_at TEXT, terminal_at TEXT,
               terminal_code TEXT, judgment TEXT, judgment_source TEXT, judged_at TEXT,
               manual_judgment_revision INTEGER, fault_type TEXT);
             CREATE TABLE audio(audio_id TEXT UNIQUE, save_job_id TEXT UNIQUE, run_id TEXT UNIQUE,
               source_kind TEXT, source_identity TEXT, content_revision INTEGER, final_path TEXT, container_format TEXT,
               sample_rate_hz INTEGER, channel_count INTEGER, frame_count INTEGER, duration_ms INTEGER, byte_size INTEGER,
               closed_verified_at TEXT, created_at TEXT);
             CREATE TABLE analysis_attempt(attempt_id TEXT PRIMARY KEY);"
        ).unwrap();
        connection
    }

    fn record_audio_fixture<const N: usize, const S: usize>(
        root: &Path,
        connection: &Connection,
        selection: &RunAudioExportSelection,
        save_id: &str,
        filename: &str,
        sn: &str,
        channel_order: [u16; N],
        samples: [f32; S],
        with_trailer: bool,
        float: bool,
        toolchain: Option<Value>,
    ) -> DevelopArtifactIdentity {
        let RunAudioExportSelection { run_id, audio_id } = selection;
        let mut config = json!({
            "schema":"analysis-input/v1","config":{"config_id":32,"config_name":"配置","selected_channels":channel_order.as_slice()},
            "channel_mapping":{"schema":"audio-channel-map/v1","channel_order":channel_order.as_slice()},
            "workorder":{"sn":sn,"model":"型号"},
            "analysis":{"window_start_seconds":0.0,"window_end_seconds":0.00004}
        });
        if let Some(toolchain) = toolchain {
            config["config"]["ai_binding"] = json!({"enabled":true,"toolchain_id":toolchain["toolchain_id"]});
            config["analysis"]["algorithm_revision"] = json!("legacy-judgment/v1");
            config["analysis"]["toolchain"] = toolchain;
        }
        let managed = json!({"hardware_id":"42","alias":"device"});
        let binding = json!({"hardware_id":"42","binding_revision":"7","sample_rate_hz":48000,
            "channel_count":if N == 6 {8} else {6}});
        let mut calibration = json!({"hardware_id":42,"calibration_revision":1,
            "channels":channel_order.iter().enumerate().map(|(column, &id)| {
                let trusted = N == 6 || column != 0;
                (id, trusted, 1, trusted.then_some(94.0))
            }).collect::<Vec<_>>()});
        let calibration_trailer = if with_trailer {
            calibration["channel_standard_spls"] = json!([[channel_order[1], 114.0]]);
            build_capture_metadata(&channel_order, &calibration)
                .unwrap()
                .encode_info_list_chunk()
                .unwrap()
        } else {
            Vec::new()
        };
        let spec = DevelopAudioSpec {
            run_id: run_id.clone(),
            audio_id: audio_id.clone(),
            save_job_id: save_id.into(),
            source_identity: format!("cpal:42:7:{run_id}"),
            source_generation: 42,
            wav: WavSpec {
                sample_rate: 48_000,
                channels: N as u16,
                expected_frames: 3,
            },
            source_channels: channel_order.to_vec(),
            calibration_trailer,
            context: json!({"config":config,"hardware":managed,"binding":binding,
                "calibration":calibration,"frame_origin":"fresh_stream"}),
        };
        let trigger = json!({"mode":"fresh_stream","trigger_clock_verified":false});
        let identity = if float {
            let mut wav = DevelopAudioWriter::create(root, filename, spec, 1024).unwrap();
            let identity = wav.identity().clone();
            wav.activate(&identity).unwrap();
            wav.bind_window(0, trigger).unwrap();
            wav.append_projected(ProjectedChunk { source_generation: 42, first_source_frame: 0,
                samples: Arc::from(samples) }, &|| false).unwrap();
            wav.seal_complete().unwrap();
            identity
        } else {
            crate::develop_capture_recovery_rpc::tests::legacy_pcm_capture(root, filename, spec, 0, trigger, &samples)
        };
        let hardware =
            json!({"managed_input":managed,"native_binding":binding,"capture_artifacts":identity});
        connection
            .execute(
                "INSERT INTO run VALUES (?1,'CAPTURED','MANUAL','SUCCEEDED',2,32,42,?2,?3,?4,?5,?6,
            'OK','PASS','AUTOMATIC',?6,NULL,NULL)",
                params![
                    run_id,
                    config.to_string(),
                    hardware.to_string(),
                    calibration.to_string(),
                    ACCEPTED,
                    FINISHED
                ],
            )
            .unwrap();
        let size = fs::metadata(&identity.logical_wav_path).unwrap().len();
        connection.execute("INSERT INTO audio VALUES (?1,?2,?3,'CAPTURED_AUDIO',?4,1,?5,?6,48000,?9,3,1,?7,?8,?8)",
            params![audio_id,save_id,run_id,identity.source_identity,identity.logical_wav_path.to_str().unwrap(),
                if float { "WAV_IEEE_FLOAT" } else { "WAV_PCM" },size,FINISHED,N]).unwrap();
        identity
    }

    pub(crate) fn registered_audio_fixture(root: &Path) -> RunAudioExportSelection {
        let (_, selection, _) = stereo_fixture(root, false);
        selection
    }

    fn stereo_fixture(
        root: &Path,
        with_trailer: bool,
    ) -> (Connection, RunAudioExportSelection, DevelopArtifactIdentity) {
        stereo_fixture_with_format(root, with_trailer, false)
    }

    fn stereo_fixture_with_format(root: &Path, with_trailer: bool, float: bool)
        -> (Connection, RunAudioExportSelection, DevelopArtifactIdentity)
    {
        let connection = create_store(&root.join("run_v2.db"));
        if float { connection.execute_batch("PRAGMA user_version=3").unwrap(); }
        let selection = RunAudioExportSelection {
            run_id: RUN.into(),
            audio_id: AUDIO.into(),
        };
        let identity = record_audio_fixture(
            root,
            &connection,
            &selection,
            SAVE,
            "EXPORT01.WAV",
            "fixture",
            [3, 0],
            [0.5, -0.5, 0.25, -0.25, 1.0, 0.0],
            with_trailer,
            float,
            None,
        );
        (connection, selection, identity)
    }

    fn declare_trailer_bytes(connection: &Connection, run_id: &str, length: u64) {
        connection.execute(
            "UPDATE run SET hardware_snapshot_json = json_set(hardware_snapshot_json, '$.capture_artifacts.trailer_bytes', ?1)
             WHERE run_id = ?2",
            params![length, run_id],
        ).unwrap();
    }

    fn expected_calibrated_factor() -> f64 {
        20e-6 * 10.0_f64.powf(94.0 / 20.0)
    }

    fn assert_mono_wav(
        bytes: &[u8],
        expected_pcm: &[u8],
        source_channel: u16,
        v2pa_factor: Option<f64>,
        standard_spl: Option<f64>,
    ) {
        let mut reader = Cursor::new(bytes);
        let (info, hash) = validate_wav_and_hash(&mut reader, 48_000).unwrap();
        assert_eq!((info.channels, info.frames, info.data_bytes), (1, 3, 6));
        assert_eq!(hash, <[u8; 32]>::from(Sha256::digest(expected_pcm)));
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize,
            bytes.len() - 8
        );
        assert_eq!(&bytes[44..50], expected_pcm);
        let wav = WavStream::open(&mut reader).unwrap();
        assert_eq!((wav.info().channels, wav.info().frames), (1, 3));
        let metadata = read_from_reader(&mut reader)
            .unwrap()
            .expect("mono calibration trailer");
        assert_eq!(
            metadata.recorded_channels,
            [RecordedChannelCalibration {
                wav_channel_index: 0,
                physical_input_channel: Some(source_channel),
                v2pa_factor,
                standard_spl,
                calibrated: v2pa_factor.is_some(),
            }]
        );
    }

    #[test]
    fn exports_trailer_bearing_stereo_as_mono_with_frozen_channel_calibration() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let path = root.join("run_v2.db");
        let (_, _, identity) = stereo_fixture(&root, true);
        let source = fs::read(&identity.logical_wav_path).unwrap();
        assert!(identity.trailer_bytes > 0);
        assert_eq!(&source[56..60], b"LIST");
        assert_eq!(&source[64..72], b"INFOICMT");
        let output = root.join("record.zip");
        let report = export(&path, RUN, AUDIO, &output, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(report.source_channels, [3, 0]);
        assert_eq!(report.pcm16_sha256, hex(&Sha256::digest(&source[44..56])));
        let mut zip = ZipArchive::new(File::open(output).unwrap()).unwrap();
        let slug = "fixture_20260101_090203_783101_OK";
        let factor = expected_calibrated_factor();
        for (column, (physical, v2pa, spl)) in [(3, None, None), (0, Some(factor), Some(114.0))]
            .into_iter()
            .enumerate()
        {
            let expected_pcm: Vec<_> = source[44..56]
                .chunks_exact(4)
                .flat_map(|frame| frame[column * 2..column * 2 + 2].iter().copied())
                .collect();
            let mut bytes = Vec::new();
            zip.by_name(&format!(
                "audio/{slug}/{slug}_CH{}.wav",
                physical + 1
            ))
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
            assert_mono_wav(&bytes, &expected_pcm, physical, v2pa, spl);
        }
    }

    #[test]
    fn exports_float_mono_without_reencoding_the_payload() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let output = root.join("record.zip");
        let (_, _, identity) = stereo_fixture_with_format(&root, true, true);
        let report = export(&root.join("run_v2.db"), RUN, AUDIO, &output, Arc::new(AtomicBool::new(false))).unwrap();
        let source = fs::read(&identity.logical_wav_path).unwrap();
        let samples = [0.5_f32, -0.5, 0.25, -0.25, 1.0, 0.0];
        let payload: Vec<_> = samples.into_iter().flat_map(f32::to_le_bytes).collect();
        assert_eq!(&source[58..82], payload);
        assert_eq!(report.pcm16_sha256, hex(&Sha256::digest(payload)));
        let mut zip = ZipArchive::new(File::open(output).unwrap()).unwrap();
        let slug = "fixture_20260101_090203_783101_OK";
        for (column, physical) in [3, 0].into_iter().enumerate() {
            let mut bytes = Vec::new();
            zip.by_name(&format!("audio/{slug}/{slug}_CH{}.wav", physical + 1)).unwrap().read_to_end(&mut bytes).unwrap();
            let mono: Vec<_> = samples.into_iter().skip(column).step_by(2).flat_map(f32::to_le_bytes).collect();
            assert_eq!(&bytes[38..42], b"fact");
            assert_eq!(&bytes[46..50], &3u32.to_le_bytes());
            assert_eq!(&bytes[58..70], mono);
            assert_eq!(validate_wav_and_hash(&mut Cursor::new(&bytes), 48_000).unwrap().1, <[u8;32]>::from(Sha256::digest(mono)));
            assert!(read_from_reader(&mut Cursor::new(bytes)).unwrap().is_some());
        }
    }

    #[test]
    fn exports_sealed_float_audio_from_a_terminal_ai_run() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let db = root.join("run_v2.db");
        let conn = create_store(&db);
        conn.execute_batch("PRAGMA user_version=3").unwrap();
        let selection = RunAudioExportSelection { run_id: RUN.into(), audio_id: AUDIO.into() };
        let toolchain = json!({
            "toolchain_id":"fixture-ai", "execution_revision":format!("sha256:{}", "a".repeat(64)),
            "execution_mode":"resident_process", "entrypoint":"offline.exe", "package_dir":root.join("offline"),
            "timeout_seconds":10.0, "params":{},
        });
        let samples = [3.0_f32, -0.0, 0.0001, 0.25, -2.5, -0.5];
        record_audio_fixture(&root, &conn, &selection, SAVE, "AIFLOAT.WAV", "fixture", [3, 0], samples,
            true, true, Some(toolchain));

        let target = root.join("ai-record.zip");
        let report = export(&db, RUN, AUDIO, &target, Arc::new(AtomicBool::new(false))).unwrap();
        let source_bytes: Vec<_> = samples.into_iter().flat_map(f32::to_le_bytes).collect();
        assert_eq!(report.pcm16_sha256, hex(&Sha256::digest(source_bytes)));
        let mut zip = ZipArchive::new(File::open(target).unwrap()).unwrap();
        let slug = "fixture_20260101_090203_783101_OK";
        let mut mono = Vec::new();
        zip.by_name(&format!("audio/{slug}/{slug}_CH4.wav")).unwrap().read_to_end(&mut mono).unwrap();
        assert_eq!(&mono[58..70], &samples.into_iter().step_by(2).flat_map(f32::to_le_bytes).collect::<Vec<_>>());
    }

    #[test]
    fn split_samples_reads_exact_pcm_and_requires_the_declared_trailer_length() {
        let pcm = [1, 2, 3, 4, 5, 6, 7, 8];
        let mut source = pcm.to_vec();
        source.extend_from_slice(b"LIST");
        let digest = Sha256::digest(pcm).into();
        let mut spool = tempfile::tempfile().unwrap();
        let hashes = split_samples(
            &mut source.as_slice(),
            &mut spool,
            2,
            2,
            4,
            4,
            &digest,
            &|| false,
        )
        .unwrap();
        let channels = [[1, 2, 5, 6], [3, 4, 7, 8]];
        assert_eq!(
            hashes,
            channels.map(|channel| <[u8; 32]>::from(Sha256::digest(channel)))
        );
        spool.rewind().unwrap();
        let mut samples = Vec::new();
        spool.read_to_end(&mut samples).unwrap();
        assert_eq!(samples, channels.concat());
        for declared in [0, 3, 5] {
            assert!(split_samples(
                &mut source.as_slice(),
                &mut spool,
                2,
                2,
                4,
                declared,
                &digest,
                &|| false
            )
            .is_err());
        }
    }

    #[test]
    fn mono_riff_size_checks_trailer_at_the_u32_limit() {
        // The maximum even RIFF size leaves space for a four-byte trailer here.
        let pcm_len = u64::from(u32::MAX) - 1 - 36 - 4;
        let mono = WavSpec {sample_rate: 48_000, channels: 1, expected_frames: pcm_len / 2};
        let header = mono_header(mono, WavEncoding::Pcm, pcm_len, 4).unwrap();
        assert_eq!(header[4..8], (u32::MAX - 1).to_le_bytes());
        assert_eq!(header[40..44], (pcm_len as u32).to_le_bytes());
        assert!(mono_header(mono, WavEncoding::Pcm, pcm_len, 6).is_err());
    }

    #[test]
    fn rejects_misdeclared_truncated_and_overlong_source_trailers_without_publication() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let path = root.join("run_v2.db");
        let (connection, _, identity) = stereo_fixture(&root, true);
        let source = fs::read(&identity.logical_wav_path).unwrap();
        let mut extra = source.clone();
        extra.push(0);
        for (declared, bytes) in [
            (identity.trailer_bytes - 2, source.as_slice()),
            (identity.trailer_bytes, &source[..source.len() - 1]),
            (identity.trailer_bytes, extra.as_slice()),
        ] {
            declare_trailer_bytes(&connection, RUN, declared);
            fs::write(&identity.logical_wav_path, bytes).unwrap();
            let output = root.join("invalid.zip");
            assert!(export(&path, RUN, AUDIO, &output, Arc::new(AtomicBool::new(false))).is_err());
            assert!(!output.exists());
        }
    }

    #[test]
    fn manifest_rejects_substituted_truncated_and_extra_mono_trailer_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let selection = registered_audio_fixture(&root);
        let path = root.join("run_v2.db");
        let mut run = PreparedRun::open(
            &AnalysisStore::new(&path),
            &path,
            &selection,
            1,
            &mut ExportSlugAllocator::new(),
            &|| false,
        )
        .unwrap();
        let destination = Destination::open(&root.join("record.zip")).unwrap();
        let mut staged = tempfile::tempfile().unwrap();
        let mut zip = ZipWriter::new(&mut staged);
        let written = run.write_zip(&mut zip, &destination, &|| false).unwrap();
        zip.finish().unwrap();
        let mut archive = ZipArchive::new(&mut staged).unwrap();
        run.manifest
            .verify(&mut archive, 0, &written.channel_digests, &|| false)
            .unwrap();
        let members: Vec<_> = (0..archive.len())
            .map(|index| {
                let mut file = archive.by_index(index).unwrap();
                let name = file.name().to_owned();
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).unwrap();
                (name, bytes)
            })
            .collect();
        let original = &members[1].1;
        let field = b"\"physical_input_channel\":0";
        let offset = original
            .windows(field.len())
            .position(|bytes| bytes == field)
            .expect("mono calibration with the original physical input channel");
        let mut substituted = original.clone();
        // Still valid RIFF and JSON, same length and PCM. Rebuild the ZIP so its CRC also matches.
        substituted[offset + field.len() - 1] = b'1';
        assert_mono_wav(
            &substituted,
            &original[44..50],
            1,
            Some(expected_calibrated_factor()),
            None,
        );
        let mut extra = original.clone();
        extra.push(0);
        for changed in [
            substituted.as_slice(),
            &original[..original.len() - 1],
            &extra,
        ] {
            let mut file = tempfile::tempfile().unwrap();
            let mut zip = ZipWriter::new(&mut file);
            for (index, (name, bytes)) in members.iter().enumerate() {
                zip.start_file(name, zip_options()).unwrap();
                zip.write_all(if index == 1 { changed } else { bytes })
                    .unwrap();
            }
            zip.finish().unwrap();
            let mut archive = ZipArchive::new(&mut file).unwrap();
            assert_eq!(
                run.manifest
                    .verify(&mut archive, 0, &written.channel_digests, &|| false)
                    .unwrap_err()
                    .0,
                "RUN_AUDIO_EXPORT_INVALID"
            );
        }
    }

    #[test]
    fn complete_registered_run_exports_v3_two_level_audio_without_touching_wav_or_db() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let path = root.join("run_v2.db");
        let output = root.join("record.zip");
        let connection = create_store(&path);
        let selection = RunAudioExportSelection {
            run_id: RUN.into(),
            audio_id: AUDIO.into(),
        };
        let identity = record_audio_fixture(
            &root,
            &connection,
            &selection,
            SAVE,
            "EXPORT01.WAV",
            " CON/a. ",
            [3, 0],
            [0.5, -0.5, 0.25, -0.25, 1.0, 0.0],
            false,
            false,
            None,
        );
        assert!(serde_json::to_value(&identity)
            .unwrap()
            .get("trailer_bytes")
            .is_none());
        drop(connection);

        let source = fs::read(&identity.logical_wav_path).unwrap();
        let db = fs::read(&path).unwrap();
        let journal = fs::read(&identity.journal_guid_path).unwrap();
        let exported =
            export(&path, RUN, AUDIO, &output, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(exported.source_channels, [3, 0]);
        assert_eq!(exported.pcm16_sha256, hex(&Sha256::digest(&source[44..])));
        let mut archive = ZipArchive::new(File::open(&output).unwrap()).unwrap();
        assert_eq!(archive.len(), 3);
        assert!(archive.by_name("export_manifest.json").is_err());
        let slug = "CON_a_20260101_090203_783101_OK";
        let dir = format!("audio/{slug}");
        let manifest: Value =
            serde_json::from_reader(archive.by_name("manifest.json").unwrap()).unwrap();
        assert_eq!(manifest["schema"], "jingcheng-run-audio-export/v3");
        assert_eq!(
            manifest["counts"],
            json!({"selected_runs":1,"exported_runs":1,"audio_files_emitted":2})
        );
        let rec = &manifest["records"][0];
        assert_eq!(rec["sequence"], 1);
        assert_eq!(rec["export_slug"], slug);
        assert_eq!(rec["directory"], dir);
        assert_eq!(rec["run"]["run_id"], RUN);
        assert_eq!(rec["run"]["sn"], "CON/a.");
        assert_eq!(rec["outcome"]["result"], "OK");
        for (column, channel) in [4, 1].into_iter().enumerate() {
            let mut actual = Vec::new();
            archive
                .by_name(&format!("{dir}/{slug}_CH{channel}.wav"))
                .unwrap()
                .read_to_end(&mut actual)
                .unwrap();
            let expected: Vec<_> = source[44..]
                .chunks_exact(4)
                .flat_map(|frame| frame[column * 2..column * 2 + 2].iter().copied())
                .collect();
            assert_eq!(actual[22..24], [1, 0]);
            assert_eq!(actual[40..44], [6, 0, 0, 0]);
            let factor = (column == 1).then(expected_calibrated_factor);
            assert_mono_wav(&actual, &expected, channel - 1, factor, None);
        }
        assert_eq!(fs::read(&path).unwrap(), db);
        assert_eq!(fs::read(&identity.logical_wav_path).unwrap(), source);
        assert_eq!(fs::read(&identity.journal_guid_path).unwrap(), journal);

        let cancelled = root.join("cancelled.zip");
        assert_eq!(
            export(
                &path,
                RUN,
                AUDIO,
                &cancelled,
                Arc::new(AtomicBool::new(true))
            )
            .unwrap_err()
            .0,
            "RUN_AUDIO_EXPORT_CANCELLED"
        );
        assert!(!cancelled.exists());

        let mut damaged = source;
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(&identity.logical_wav_path, damaged).unwrap();
        let corrupt = root.join("corrupt.zip");
        assert!(export(
            &path,
            RUN,
            AUDIO,
            &corrupt,
            Arc::new(AtomicBool::new(false))
        )
        .is_err());
        assert!(!corrupt.exists());
    }

    #[test]
    fn task4_split_export_writes_six_calibrated_mono_wavs_in_frozen_order() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let path = root.join("run_v2.db");
        let output = root.join("six.zip");
        let connection = create_store(&path);
        let order = [7,3,6,2,1,0];
        let selection = RunAudioExportSelection { run_id:RUN.into(), audio_id:AUDIO.into() };
        let identity = record_audio_fixture(&root, &connection, &selection, SAVE, "SIX.WAV", "six",
            order, std::array::from_fn::<_,18,_>(|i| (i as f32 - 9.0) / 16.0), false, false, None);
        let source = fs::read(&identity.logical_wav_path).unwrap();
        let exported = export(&path, RUN, AUDIO, &output, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(exported.source_channels, order);
        let mut zip = ZipArchive::new(File::open(output).unwrap()).unwrap();
        assert_eq!(zip.len(), 7);
        let manifest: Value = serde_json::from_reader(zip.by_name("manifest.json").unwrap()).unwrap();
        assert_eq!(manifest["counts"]["audio_files_emitted"], 6);
        let slug = manifest["records"][0]["export_slug"].as_str().unwrap();
        let dir = manifest["records"][0]["directory"].as_str().unwrap();
        for (column, id) in order.into_iter().enumerate() {
            let mut member = zip.by_index(column + 1).unwrap();
            assert_eq!(member.name(), format!("{dir}/{slug}_CH{}.wav", id + 1));
            let mut actual = Vec::new();
            member.read_to_end(&mut actual).unwrap();
            let expected: Vec<_> = source[44..].chunks_exact(12)
                .flat_map(|frame| frame[column * 2..column * 2 + 2].iter().copied()).collect();
            assert_mono_wav(&actual, &expected, id, Some(expected_calibrated_factor()), None);
        }
    }

    #[test]
    fn a_late_target_is_never_replaced_and_its_identity_does_not_become_the_export() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let path = root.join("result.zip");
        let output = Destination::open(&path).unwrap();
        let mut stage = output.stage().unwrap();
        stage.file.write_all(b"our isolated scratch").unwrap();
        fs::write(&path, b"fixture target appeared late").unwrap();
        assert!(output.publish(stage).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"fixture target appeared late");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert!(Destination::open(&path).is_err());
    }

    #[test]
    fn batch_preserves_selection_order_and_commits_only_the_complete_verified_archive() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let path = root.join("run_v2.db");
        let connection = create_store(&path);
        let first = RunAudioExportSelection {
            run_id: RUN.into(),
            audio_id: AUDIO.into(),
        };
        let second = RunAudioExportSelection {
            run_id: "12345678-1234-4321-8234-123456783201".into(),
            audio_id: "12345678-1234-4321-8234-123456783202".into(),
        };
        let first_file = record_audio_fixture(
            &root,
            &connection,
            &first,
            SAVE,
            "EXPORT01.WAV",
            " CON/a. ",
            [3, 0],
            [0.5, -0.5, 0.25, -0.25, 1.0, 0.0],
            false,
            false,
            None,
        );
        let second_file = record_audio_fixture(
            &root,
            &connection,
            &second,
            "12345678-1234-4321-8234-123456783203",
            "EXPORT02.WAV",
            " CON/a. ",
            [2, 5],
            [-0.25, 0.75, 0.0, -0.125, -1.0, 0.25],
            false,
            false,
            None,
        );
        declare_trailer_bytes(&connection, &second.run_id, 0);
        drop(connection);

        let selected = [second.clone(), first.clone()];
        let registered_files = [&second_file, &first_file];
        let wavs = registered_files.map(|file| fs::read(&file.logical_wav_path).unwrap());
        let journals = registered_files.map(|file| fs::read(&file.journal_guid_path).unwrap());
        let db = fs::read(&path).unwrap();
        let output = root.join("batch.zip");
        let (receipt, permission) =
            export_batch_authorized(&path, &selected, &output, || false, || Ok(7)).unwrap();
        assert_eq!(permission, 7);
        assert_eq!(receipt.path, output);
        assert_eq!(receipt.records.len(), 2);
        let mut archive = ZipArchive::new(File::open(&output).unwrap()).unwrap();
        assert_eq!(archive.len(), 5);
        let manifest: Value =
            serde_json::from_reader(archive.by_name("manifest.json").unwrap()).unwrap();
        assert_eq!(manifest["schema"], "jingcheng-run-audio-export/v3");
        assert_eq!(manifest["counts"]["selected_runs"], 2);
        assert_eq!(manifest["counts"]["exported_runs"], 2);
        assert_eq!(manifest["counts"]["audio_files_emitted"], 4);
        let expected_slugs = [
            "CON_a_20260101_090203_783201_OK",
            "CON_a_20260101_090203_783101_OK",
        ];
        for (index, ((pair, channels), slug)) in selected
            .iter()
            .zip([[2u16, 5], [3, 0]])
            .zip(expected_slugs)
            .enumerate()
        {
            let sequence = index + 1;
            let directory = format!("audio/{slug}");
            let record = &manifest["records"][index];
            assert_eq!(record["sequence"], sequence);
            assert_eq!(record["export_slug"], slug);
            assert_eq!(record["directory"], directory);
            assert_eq!(record["run"]["run_id"], pair.run_id);
            let report = &receipt.records[index];
            assert_eq!(report.run_id, pair.run_id);
            assert_eq!(report.audio_id, pair.audio_id);
            assert_eq!(report.source_channels, channels);
            assert_eq!(
                report.pcm16_sha256,
                hex(&Sha256::digest(&wavs[index][44..]))
            );
            for (column, channel) in channels.into_iter().enumerate() {
                let member_path = format!("{directory}/{slug}_CH{}.wav", channel + 1);
                let mut mono = Vec::new();
                archive
                    .by_name(&member_path)
                    .unwrap()
                    .read_to_end(&mut mono)
                    .unwrap();
                let expected: Vec<_> = wavs[index][44..]
                    .chunks_exact(4)
                    .flat_map(|frame| frame[column * 2..column * 2 + 2].iter().copied())
                    .collect();
                let factor = (column == 1).then(expected_calibrated_factor);
                assert_mono_wav(&mono, &expected, channel, factor, None);
            }
            assert_eq!(
                fs::read(&registered_files[index].logical_wav_path).unwrap(),
                wavs[index]
            );
            assert_eq!(
                fs::read(&registered_files[index].journal_guid_path).unwrap(),
                journals[index]
            );
        }
        drop(archive);
        assert_eq!(fs::read(&path).unwrap(), db);

        let duplicate = [first.clone(), first.clone()];
        assert!(validate_selection(&duplicate)
            .unwrap_err()
            .1
            .contains("第 2 条"));
        let mismatched = root.join("wrong-audio.zip");
        let unknown = RunAudioExportSelection {
            run_id: first.run_id.clone(),
            audio_id: "12345678-1234-4321-8234-123456783299".into(),
        };
        let error = export_batch_authorized::<()>(
            &path,
            &[second, unknown],
            &mismatched,
            || false,
            || {
                panic!("invalid selection must fail before publish authorization");
            },
        )
        .unwrap_err();
        assert!(error.1.contains("第 2 条") && error.1.contains(RUN));
        assert!(!mismatched.exists());

        let changed = root.join("late-change.zip");
        let error = export_batch_authorized(
            &path,
            &selected,
            &changed,
            || false,
            || {
                let writer = Connection::open(&path).unwrap();
                writer
                    .execute("UPDATE run SET causal_revision=3 WHERE run_id=?1", [RUN])
                    .unwrap();
                Ok(())
            },
        )
        .unwrap_err();
        assert!(error.1.contains("第 2 条") && error.1.contains(RUN));
        assert!(!changed.exists());
        assert!(!fs::read_dir(&root).unwrap().any(|item| {
            item.unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".part")
        }));
    }

    #[test]
    fn member_naming_and_timestamp_validation_match_original_examples() {
        assert_eq!(sanitize_export_sn(" con.ext "), "DEV_con.ext");
        assert_eq!(sanitize_export_sn(" con .ext "), "con_.ext");
        assert_eq!(sanitize_export_sn(" \\foo//bar?._ "), "foo_bar");
        assert_eq!(sanitize_export_sn("..."), "NOSN");
        assert_eq!(sanitize_export_sn("AUX"), "DEV_AUX");
        assert_eq!(sanitize_export_sn(&"电".repeat(80)).chars().count(), 48);
        assert_eq!(sanitize_fault_tag(" 轴伤音 ").as_deref(), Some("轴伤音"));
        assert_eq!(sanitize_fault_tag(" CON ").as_deref(), Some("DEV_CON"));
        assert_eq!(sanitize_fault_tag(" lpt9.bad ").as_deref(), Some("DEV_lpt9.bad"));
        assert_eq!(sanitize_fault_tag(" ../?*.. "), None);
        assert_eq!(
            sanitize_fault_tag(&"异响".repeat(20)).unwrap().chars().count(),
            24
        );
        assert!(utc("2024-02-29T23:59:59.000000Z"));
        assert!(!utc("2026-02-29T23:59:59.000000Z"));
    }

    #[test]
    fn exports_readable_nosn_fault_reserved_and_case_colliding_slugs_cleanly() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let path = root.join("run_v2.db");
        let conn = create_store(&path);
        conn.execute_batch("PRAGMA user_version=3").unwrap();

        let sel_pass = RunAudioExportSelection {
            run_id: "MD3726120204558_20261203_083015_A3F9K2".into(),
            audio_id: "12345678-1234-4321-8234-123456789001".into(),
        };
        let sel_fault = RunAudioExportSelection {
            run_id: "NOSN_20261203_083016_B4G8M1".into(),
            audio_id: "12345678-1234-4321-8234-123456789002".into(),
        };
        let sel_ng = RunAudioExportSelection {
            run_id: "SN-AUTO_20261203_083017_C5H7N2".into(),
            audio_id: "12345678-1234-4321-8234-123456789003".into(),
        };
        let sel_case_lower = RunAudioExportSelection {
            run_id: "sn-a_20261203_083018_D6J9P3".into(),
            audio_id: "12345678-1234-4321-8234-123456789004".into(),
        };
        let sel_case_upper = RunAudioExportSelection {
            run_id: "SN-A_20261203_083018_D6J9P3".into(),
            audio_id: "12345678-1234-4321-8234-123456789005".into(),
        };
        let sel_reserved = RunAudioExportSelection {
            run_id: "NOSN_20261203_083019_E7K1Q4".into(),
            audio_id: "12345678-1234-4321-8234-123456789006".into(),
        };

        let samples = [0.25_f32, -0.25, 0.5, -0.5, 0.75, -0.75];
        record_audio_fixture(
            &root, &conn, &sel_pass, "12345678-1234-4321-8234-123456789101",
            "R1.WAV", "OTHER-SN-IGNORED-WHEN-NON-NOSN", [0, 1], samples, true, true, None,
        );
        record_audio_fixture(
            &root, &conn, &sel_fault, "12345678-1234-4321-8234-123456789102",
            "R2.WAV", "SN-LATE-99", [0, 1], samples, true, true, None,
        );
        conn.execute(
            "UPDATE run SET judgment='FAIL', judgment_source='MANUAL', manual_judgment_revision=1, fault_type='轴伤音' WHERE run_id=?1",
            [&sel_fault.run_id],
        ).unwrap();

        record_audio_fixture(
            &root, &conn, &sel_ng, "12345678-1234-4321-8234-123456789103",
            "R3.WAV", "SN-AUTO", [0, 1], samples, true, true, None,
        );
        conn.execute(
            "UPDATE run SET judgment='FAIL', judgment_source='AUTOMATIC', manual_judgment_revision=NULL, fault_type=NULL WHERE run_id=?1",
            [&sel_ng.run_id],
        ).unwrap();

        record_audio_fixture(
            &root, &conn, &sel_case_lower, "12345678-1234-4321-8234-123456789104",
            "R4.WAV", "sn-a", [0, 1], samples, true, true, None,
        );
        record_audio_fixture(
            &root, &conn, &sel_case_upper, "12345678-1234-4321-8234-123456789105",
            "R5.WAV", "SN-A", [0, 1], samples, true, true, None,
        );
        record_audio_fixture(
            &root, &conn, &sel_reserved, "12345678-1234-4321-8234-123456789106",
            "R6.WAV", "CON", [0, 1], samples, true, true, None,
        );
        conn.execute(
            "UPDATE run SET judgment='FAIL', judgment_source='MANUAL', manual_judgment_revision=1, fault_type='AUX' WHERE run_id=?1",
            [&sel_reserved.run_id],
        ).unwrap();
        drop(conn);

        let selections = [
            sel_pass,
            sel_fault,
            sel_ng,
            sel_case_lower,
            sel_case_upper,
            sel_reserved,
        ];
        let output = root.join("all-slugs.zip");
        let (receipt, ()) = export_batch_authorized(&path, &selections, &output, || false, || Ok(())).unwrap();
        assert_eq!(receipt.records.len(), 6);

        let mut archive = ZipArchive::new(File::open(&output).unwrap()).unwrap();
        assert_eq!(archive.len(), 1 + 6 * 2);
        let manifest: Value = serde_json::from_reader(archive.by_name("manifest.json").unwrap()).unwrap();
        assert_eq!(manifest["schema"], "jingcheng-run-audio-export/v3");

        let expected_slugs = [
            "MD3726120204558_20261203_083015_A3F9K2_OK",
            "SN-LATE-99_20261203_083016_B4G8M1_轴伤音",
            "SN-AUTO_20261203_083017_C5H7N2_NG",
            "sn-a_20261203_083018_D6J9P3_OK",
            "SN-A_20261203_083018_D6J9P3_OK_2",
            "DEV_CON_20261203_083019_E7K1Q4_DEV_AUX",
        ];
        for (idx, slug) in expected_slugs.into_iter().enumerate() {
            assert_eq!(manifest["records"][idx]["export_slug"], slug);
            for ch in [1, 2] {
                let wav_path = format!("audio/{slug}/{slug}_CH{ch}.wav");
                assert!(archive.by_name(&wav_path).is_ok(), "missing {wav_path}");
            }
        }
    }
}
