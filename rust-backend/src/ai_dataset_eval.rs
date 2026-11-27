//! Offline dataset evaluation core. Worker ownership and authorization belong to the RPC layer.

#![cfg_attr(
    not(test),
    allow(dead_code, reason = "The dataset RPC worker is wired in Task 2")
)]

use crate::csv_text::quoted_field;
use fancy_regex::Regex;
use jingchen_backend::{
    anchored_wav::AnchoredDirectory,
    config_read,
    dsp::DspEngine,
    playback_wav::{WavInfo, WavStream, MAX_READ_BYTES},
    wav_store::WavSpec,
};
use rusqlite::{OptionalExtension, Transaction};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fmt,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    sync::LazyLock,
};
use windows_sys::{
    Wdk::Storage::FileSystem::{
        FileRenameInformation, NtSetInformationFile, FILE_RENAME_INFORMATION,
    },
    Win32::{
        Foundation::RtlNtStatusToDosError,
        Globalization::{CompareStringOrdinal, CSTR_EQUAL},
        Storage::FileSystem::{
            FileDispositionInfo, SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_HIDDEN,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

pub(crate) const MAX_WAV_FILES: usize = 20_000;
pub(crate) const MAX_STFT_FRAMES: u64 = 60 * 60 * 192_000;

type Result<T> = std::result::Result<T, EvalError>;

#[derive(Debug, Serialize)]
pub(crate) struct EvalError {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan_summary: Option<Box<ScanSummary>>,
    // Scan status stays compact; the worker can page these diagnostics separately.
    #[serde(skip)]
    pub scan_warnings: Vec<ScanWarning>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum Label {
    Ok,
    Ng,
    NotLabel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Morphology {
    SplitChannels,
    MultiChannelWav,
    SingleChannelWav,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SampleChannel {
    pub number: u32,
    pub file_index: usize,
    pub wav_channel_index: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Sample {
    pub sample_id: usize,
    pub name: String,
    pub true_label: Label,
    pub morphology: Morphology,
    pub files: Vec<PathBuf>,
    pub channels: Vec<SampleChannel>,
    pub sample_rate_hz: u32,
    pub audio_frames: u64,
    pub unready_reason: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct ScanSummary {
    pub total_samples: usize,
    pub ok_samples: usize,
    pub ng_samples: usize,
    pub notlabel_samples: usize,
    pub split_channels_samples: usize,
    pub multi_channel_samples: usize,
    pub single_channel_samples: usize,
    pub excluded_notlabel_samples: usize,
    pub excluded_notlabel_files: usize,
    pub ignored_files: usize,
    pub corrupt_files: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct ScanWarning {
    pub path: PathBuf,
    pub message: String,
}

#[derive(Debug)]
pub(crate) struct DatasetScan {
    pub dataset_dir: PathBuf,
    pub summary: ScanSummary,
    pub samples: Vec<Sample>,
    pub warnings: Vec<ScanWarning>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct EvalConfig {
    pub config_id: i64,
    pub selected_channels: Vec<u16>,
    pub analysis_window_offset_ms: u64,
    pub analysis_duration: f64,
    pub allow_incomplete_recording_analysis: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EvalRecipe {
    pub config: EvalConfig,
    pub config_snapshot: Value,
    pub toolchain: Value,
    pub default_threshold: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MappingStrategy {
    MatchedCh,
    OrdinalFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct MappedChannel {
    pub source_channel_index: usize,
    pub source_channel_number: u32,
    pub config_channel: u16,
    pub ai_channel_index: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ChannelMapping {
    pub strategy: MappingStrategy,
    pub mapped_channels: Vec<MappedChannel>,
}

#[derive(Debug, Serialize)]
pub(crate) struct AnalysisWindow {
    pub window_start_frame: u64,
    pub window_end_frame_exclusive: u64,
    pub window_start_sec: f64,
    pub window_end_sec: f64,
    pub effective_window_duration_ms: f64,
}

#[derive(Debug)]
pub(crate) struct PreparedSpecimen {
    pub path: PathBuf,
    pub channels: u16,
    pub sample_rate_hz: u32,
    pub audio_frames: u64,
    pub pcm16_sha256: String,
    pub window: AnalysisWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SampleStatus {
    Pending,
    Failed,
    Ok,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum Prediction {
    Pending,
    Failed,
    Ok,
    Ng,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) enum Outcome {
    #[serde(rename = "PENDING")]
    Pending,
    #[serde(rename = "FAILED")]
    Failed,
    #[serde(rename = "NG_to_OK")]
    NgToOk,
    #[serde(rename = "OK_to_NG")]
    OkToNg,
    #[serde(rename = "NOTLABEL_as_NG")]
    NotLabelAsNg,
    #[serde(rename = "NOTLABEL_as_OK")]
    NotLabelAsOk,
    #[serde(rename = "TP_OK")]
    TpOk,
    #[serde(rename = "TN_NG")]
    TnNg,
}

#[derive(Debug, Serialize)]
pub(crate) struct SampleStft {
    pub sample_rate_hz: u32,
    pub duration_sec: f64,
    pub times: Vec<f64>,
    pub frequencies: Vec<f64>,
    pub levels_db: Vec<Vec<f32>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExportMode {
    RawAllChannels,
    AiSelectedOnly,
}

pub(crate) struct ExportSample<'a> {
    pub sample: &'a Sample,
    pub mapping: &'a ChannelMapping,
    pub status: SampleStatus,
    pub score: Option<f64>,
    pub raw_passed: Option<bool>,
}

pub(crate) enum ExportSelection<'a> {
    Categories(&'a [Outcome]),
    SampleIds(&'a [usize]),
}

pub(crate) struct ExportOptions<'a> {
    pub dataset_dir: &'a Path,
    pub export_dir: &'a Path,
    pub selection: ExportSelection<'a>,
    pub threshold: f64,
    pub mode: ExportMode,
    pub summary_csv: bool,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct ExportReport {
    pub exported_samples: usize,
    pub copied_files: usize,
    pub category_counts: BTreeMap<Outcome, usize>,
    pub summary_csv_path: Option<PathBuf>,
    pub errors: Vec<ExportError>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ExportError {
    pub path: PathBuf,
    pub message: String,
}

impl EvalError {
    fn new(code: &'static str, message: impl fmt::Display) -> Self {
        Self {
            code,
            message: message.to_string(),
            scan_summary: None,
            scan_warnings: Vec::new(),
        }
    }
}

fn invalid(message: impl fmt::Display) -> EvalError {
    EvalError::new("INVALID_ARGUMENT", message)
}

fn io_error(error: impl fmt::Display) -> EvalError {
    EvalError::new("IO_ERROR", error)
}

fn destination_conflict(message: impl fmt::Display) -> EvalError {
    EvalError::new("EXPORT_DIR_CONFLICT", message)
}

fn check_cancel(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err(EvalError::new("CANCELLED", "测试集操作已取消"));
    }
    Ok(())
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|value| value.eq_ignore_ascii_case(extension))
}

fn is_reparse(metadata: &Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

// Pin ancestors against replacement, and deny write sharing on the leaf
// directory so it cannot become a reparse point in place while empty.
struct LockedDirectory {
    anchor: AnchoredDirectory,
    write_lock: RefCell<Option<File>>,
}

impl LockedDirectory {
    fn open(path: &Path) -> std::result::Result<Self, String> {
        let directory = Self {
            anchor: AnchoredDirectory::open(path).map_err(|error| error.to_string())?,
            write_lock: RefCell::new(None),
        };
        directory.lock_writes().map_err(|error| error.to_string())?;
        Ok(directory)
    }

    fn open_handle(&self, sharing: u32) -> io::Result<File> {
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
            .share_mode(sharing)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.path())?;
        let meta = file.metadata()?;
        if !meta.is_dir() || is_reparse(&meta) {
            return Err(io::Error::other(format!(
                "目录不是非重解析点的普通目录：{}",
                self.path().display()
            )));
        }
        Ok(file)
    }

    fn lock_writes(&self) -> io::Result<()> {
        let mut pin = self.write_lock.borrow_mut();
        if pin.is_none() {
            *pin = Some(self.open_handle(FILE_SHARE_READ)?);
        }
        Ok(())
    }

    fn path(&self) -> &Path {
        self.anchor.resolved_guid_directory()
    }
}

fn open_original(parent: &Path, name: &OsStr) -> Result<File> {
    let path = parent.join(name);
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(io_error)?;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() || is_reparse(&metadata) {
        return Err(invalid("源 WAV 必须是非重解析点的普通文件"));
    }
    Ok(file)
}

fn open_original_parent(path: &Path) -> Result<LockedDirectory> {
    LockedDirectory::open(path.parent().expect("scanned source has a parent")).map_err(io_error)
}

impl Label {
    fn from_directory(name: &OsStr) -> Option<Self> {
        if name.eq_ignore_ascii_case("OK") {
            Some(Self::Ok)
        } else if name.eq_ignore_ascii_case("NG") {
            Some(Self::Ng)
        } else if ["NOTLABEL", "NOT_LABEL", "NOT_LABELED"]
            .iter()
            .any(|alias| name.eq_ignore_ascii_case(alias))
        {
            Some(Self::NotLabel)
        } else {
            None
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Ng => "NG",
            Self::NotLabel => "NOTLABEL",
        }
    }
}

pub(crate) fn parse_channel_tag(stem: &str) -> Option<(u32, &str)> {
    static PATTERNS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
        [
            r"(?i)^(?:ch(?:annel)?)[_-]?\s*0*(?P<ch>[1-9][0-9]*)[_-]+(?P<stem>.+)$",
            r"(?i)^(?P<stem>.+?)[_-]+\s*(?:ch(?:annel)?)[_-]?\s*0*(?P<ch>[1-9][0-9]*)$",
            r"^(?P<stem>.+?[^A-Za-z])CH0*(?P<ch>[1-9][0-9]*)$",
        ]
        .map(|pattern| Regex::new(pattern).expect("static channel pattern"))
    });
    PATTERNS.iter().find_map(|pattern| {
        let captures = pattern
            .captures(stem)
            .expect("channel patterns use no backtracking constructs")?;
        let channel = captures.name("ch")?.as_str().parse().ok()?;
        Some((channel, captures.name("stem")?.as_str()))
    })
}

#[derive(Default)]
struct ScanFiles {
    wav_count: usize,
    ignored_files: usize,
    by_directory: BTreeMap<(PathBuf, Label), Vec<OsString>>,
}

impl ScanFiles {
    fn walk(
        &mut self,
        logical: &Path,
        directory: &LockedDirectory,
        is_root: bool,
        in_recognized_subtree: bool,
        label: Option<Label>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<()> {
        // read_dir takes a path. Keep the validated directory and its write-denying
        // lock alive through enumeration and recursion so the path cannot pivot.
        for entry in fs::read_dir(directory.path()).map_err(io_error)? {
            check_cancel(cancelled)?;
            let entry = entry.map_err(io_error)?;
            // DirEntry::metadata does not follow the entry's reparse point.
            let meta = entry.metadata().map_err(io_error)?;
            if is_reparse(&meta) {
                continue;
            }
            let name = entry.file_name();
            let temporary =
                name.to_string_lossy().starts_with("~$") || has_extension(Path::new(&name), "tmp");
            let hidden = meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0;
            if meta.is_dir() {
                if temporary {
                    continue;
                }
                let label = if is_root {
                    Label::from_directory(&name)
                } else {
                    label
                };
                // Hidden directories suppress samples without leaving the label subtree.
                let in_recognized_subtree = in_recognized_subtree || label.is_some();
                let label = label.filter(|_| !hidden);
                let path = logical.join(name);
                let child = LockedDirectory::open(&path).map_err(io_error)?;
                self.walk(
                    &path,
                    &child,
                    false,
                    in_recognized_subtree,
                    label,
                    cancelled,
                )?;
            } else if meta.is_file() {
                let wav = has_extension(Path::new(&name), "wav");
                if let Some(label) = label.filter(|_| wav && !hidden && !temporary) {
                    self.wav_count += 1;
                    if self.wav_count > MAX_WAV_FILES {
                        return Err(EvalError::new(
                            "DATASET_TOO_LARGE",
                            format!("测试集超过 {MAX_WAV_FILES} 个 WAV 文件"),
                        ));
                    }
                    self.by_directory
                        .entry((logical.to_owned(), label))
                        .or_default()
                        .push(name);
                } else if !temporary || (in_recognized_subtree && !wav) {
                    self.ignored_files += 1;
                }
            }
        }
        Ok(())
    }
}

struct TaggedWav {
    path: PathBuf,
    info: WavInfo,
    number: u32,
    stem: String,
}

pub(crate) fn scan_dataset(
    dataset_dir: &Path,
    exclude_notlabel: bool,
    cancelled: &impl Fn() -> bool,
) -> Result<DatasetScan> {
    check_cancel(cancelled)?;
    let directory = LockedDirectory::open(dataset_dir).map_err(invalid)?;
    let mut found = ScanFiles::default();
    found.walk(dataset_dir, &directory, true, false, None, cancelled)?;
    let mut summary = ScanSummary {
        ignored_files: found.ignored_files,
        ..Default::default()
    };
    let mut samples = Vec::new();
    let mut warnings = Vec::new();
    for ((directory, label), mut names) in found.by_directory {
        let parent = LockedDirectory::open(&directory).map_err(io_error)?;
        let mut groups: BTreeMap<String, Vec<TaggedWav>> = BTreeMap::new();
        let mut in_directory = Vec::new();
        names.sort_unstable();
        for name in names {
            check_cancel(cancelled)?;
            let path = directory.join(&name);
            let info = match open_original(parent.path(), &name)
                .and_then(|file| WavStream::open(file).map_err(invalid))
            {
                Ok(wav) => wav.info(),
                Err(error) => {
                    summary.corrupt_files += 1;
                    warnings.push(ScanWarning {
                        path,
                        message: error.message,
                    });
                    continue;
                }
            };
            let original_filename = name.to_string_lossy();
            let stem = Path::new(original_filename.as_ref())
                .file_stem()
                .expect("WAV has a stem")
                .to_string_lossy();
            if let Some((number, stem)) = parse_channel_tag(&stem) {
                if info.channels == 1 {
                    groups
                        .entry(stem.to_lowercase())
                        .or_default()
                        .push(TaggedWav {
                            path,
                            info,
                            number,
                            stem: stem.to_owned(),
                        });
                    continue;
                }
                warnings.push(ScanWarning {
                    path: path.clone(),
                    message:
                        "Ambiguous channel tag on multi-channel WAV; using its original columns"
                            .into(),
                });
            }
            in_directory.push(Sample {
                sample_id: 0,
                name: original_filename.into_owned(),
                true_label: label,
                morphology: if info.channels > 1 {
                    Morphology::MultiChannelWav
                } else {
                    Morphology::SingleChannelWav
                },
                files: vec![path],
                channels: (0..info.channels)
                    .map(|index| SampleChannel {
                        number: u32::from(index) + 1,
                        file_index: 0,
                        wav_channel_index: usize::from(index),
                    })
                    .collect(),
                sample_rate_hz: info.sample_rate,
                audio_frames: info.frames,
                unready_reason: None,
            });
        }
        in_directory.extend(
            groups
                .into_values()
                .map(|group| split_sample(label, group, &mut warnings)),
        );
        for mut sample in in_directory {
            if exclude_notlabel && label == Label::NotLabel {
                summary.excluded_notlabel_samples += 1;
                summary.excluded_notlabel_files += sample.files.len();
                continue;
            }
            match label {
                Label::Ok => summary.ok_samples += 1,
                Label::Ng => summary.ng_samples += 1,
                Label::NotLabel => summary.notlabel_samples += 1,
            }
            match sample.morphology {
                Morphology::SplitChannels => summary.split_channels_samples += 1,
                Morphology::MultiChannelWav => summary.multi_channel_samples += 1,
                Morphology::SingleChannelWav => summary.single_channel_samples += 1,
            }
            sample.sample_id = samples.len() + 1;
            samples.push(sample);
        }
    }
    check_cancel(cancelled)?;
    summary.total_samples = samples.len();
    if samples.is_empty() {
        let mut error = invalid("所选测试集目录中没有可推理的有效 WAV 样本");
        error.scan_summary = Some(Box::new(summary));
        error.scan_warnings = warnings;
        return Err(error);
    }
    Ok(DatasetScan {
        dataset_dir: dataset_dir.to_owned(),
        summary,
        samples,
        warnings,
    })
}

fn split_sample(
    label: Label,
    mut group: Vec<TaggedWav>,
    warnings: &mut Vec<ScanWarning>,
) -> Sample {
    // Filename ties are resolved using the actual spelling, not its folded pairing key.
    group.sort_unstable_by(|a, b| {
        (a.number, a.path.file_name()).cmp(&(b.number, b.path.file_name()))
    });
    let first = &group[0];
    let mut sample = Sample {
        sample_id: 0,
        name: first.stem.clone(),
        true_label: label,
        morphology: Morphology::SplitChannels,
        files: Vec::with_capacity(group.len()),
        channels: Vec::new(),
        sample_rate_hz: first.info.sample_rate,
        audio_frames: first.info.frames,
        unready_reason: None,
    };
    for tagged in group {
        let file_index = sample.files.len();
        if sample
            .channels
            .last()
            .is_some_and(|ch| ch.number == tagged.number)
        {
            warnings.push(ScanWarning {
                path: tagged.path.clone(),
                message: format!(
                    "Duplicate channel CH{}; keeping the first filename",
                    tagged.number
                ),
            });
        } else {
            if tagged.info.sample_rate != sample.sample_rate_hz {
                let message = format!(
                    "Split WAV sample rate mismatch: CH{} is {} Hz, expected {} Hz",
                    tagged.number, tagged.info.sample_rate, sample.sample_rate_hz
                );
                warnings.push(ScanWarning {
                    path: tagged.path.clone(),
                    message: message.clone(),
                });
                sample.unready_reason.get_or_insert(message);
            }
            sample.channels.push(SampleChannel {
                number: tagged.number,
                file_index,
                wav_channel_index: 0,
            });
            sample.audio_frames = sample.audio_frames.min(tagged.info.frames);
        }
        // Raw export includes every original, even a file that lost a duplicate tie.
        sample.files.push(tagged.path);
    }
    sample
}

pub(crate) fn read_eval_config_and_toolchain(
    tx: &Transaction<'_>,
    config_id: i64,
    toolchain_id: &str,
) -> Result<EvalRecipe> {
    let config_snapshot =
        config_read::get_capture_config_in_transaction(tx, config_id).map_err(invalid)?;
    let row = &config_snapshot["config"];
    let selected_channels: Vec<u16> = row["selected_channels"]
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .filter(|channels: &Vec<u16>| {
            !channels.is_empty() && channels.iter().collect::<BTreeSet<_>>().len() == channels.len()
        })
        .ok_or_else(|| invalid("检测配置必须包含有效且不重复的录音通道"))?;
    let config = EvalConfig {
        config_id,
        selected_channels,
        analysis_window_offset_ms: row["analysis_window_offset_ms"]
            .as_u64()
            .ok_or_else(|| invalid("检测配置分析窗起点无效"))?,
        analysis_duration: row["analysis_duration"]
            .as_f64()
            .filter(|s| s.is_finite() && *s > 0.0)
            .ok_or_else(|| invalid("检测配置分析时长无效"))?,
        allow_incomplete_recording_analysis: row["allow_incomplete_recording_analysis"]
            .as_i64()
            .ok_or_else(|| invalid("检测配置的不完整录音设置无效"))?
            != 0,
    };
    let enabled: i64 = tx
        .query_row(
            "SELECT enabled FROM main.ai_toolchain_table WHERE toolchain_id = ?1 COLLATE BINARY",
            [toolchain_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(invalid)?
        .ok_or_else(|| invalid("所选 AI 工具链不存在"))?;
    if enabled == 0 {
        return Err(EvalError::new("TOOLCHAIN_DISABLED", "所选 AI 工具链已停用"));
    }
    let toolchain =
        crate::develop_capture_plan::freeze_toolchain(tx, toolchain_id, None).map_err(invalid)?;
    let default_threshold = toolchain["params"]["decision_threshold"]
        .as_f64()
        .filter(|&value| is_probability(value));
    Ok(EvalRecipe {
        config,
        config_snapshot,
        toolchain,
        default_threshold,
    })
}

pub(crate) fn resolve_channel_mapping(
    sample: &Sample,
    config: &EvalConfig,
    first_channel_only: bool,
) -> ChannelMapping {
    let matches = config
        .selected_channels
        .iter()
        .filter_map(|&cfg| {
            let index = sample
                .channels
                .binary_search_by_key(&(u32::from(cfg) + 1), |chan| chan.number)
                .ok()?;
            Some((index, cfg))
        })
        .collect::<Vec<_>>();
    let (strategy, pairs) = if matches.is_empty() {
        (
            MappingStrategy::OrdinalFallback,
            (0..sample.channels.len())
                .zip(config.selected_channels.iter().copied())
                .collect(),
        )
    } else {
        (MappingStrategy::MatchedCh, matches)
    };
    let mapped_channels = pairs
        .into_iter()
        .take(if first_channel_only { 1 } else { usize::MAX })
        .enumerate()
        .map(
            |(ai_channel_index, (source_channel_index, config_channel))| MappedChannel {
                source_channel_index,
                source_channel_number: sample.channels[source_channel_index].number,
                config_channel,
                ai_channel_index,
            },
        )
        .collect();
    ChannelMapping {
        strategy,
        mapped_channels,
    }
}

pub(crate) fn analysis_window(
    config: &EvalConfig,
    sample_rate_hz: u32,
    audio_frames: u64,
) -> Result<AnalysisWindow> {
    let rate = f64::from(sample_rate_hz);
    let start_milliframes =
        u128::from(config.analysis_window_offset_ms) * u128::from(sample_rate_hz);
    let start_frame = u64::try_from(start_milliframes / 1_000)
        .map_err(|_| invalid("检测配置分析窗起点超出帧范围"))?;

    // Interpret the saved float as its shortest decimal, as the timing validator
    // does. Project onto milliframes (so the integer-ms offset adds exactly).
    // The fractional digits are multiplied right to left; sub-milliframe
    // digits cannot affect the final whole-frame floor.
    let invalid_end = || invalid("检测配置分析窗未包含有效帧范围");
    let duration = config.analysis_duration.to_string();
    let (seconds, fraction) = duration.split_once('.').unwrap_or((&duration, ""));
    let seconds: u64 = seconds.parse().map_err(|_| invalid_end())?;
    let milliframes_per_second = u64::from(sample_rate_hz) * 1_000;
    let fractional_milliframes = fraction.bytes().rev().fold(0, |carry, digit| {
        (u64::from(digit - b'0') * milliframes_per_second + carry) / 10
    });
    let end_milliframes = start_milliframes
        + u128::from(seconds) * u128::from(milliframes_per_second)
        + u128::from(fractional_milliframes);
    let end_frame = u64::try_from(end_milliframes / 1_000)
        .ok()
        .filter(|&end| end > start_frame)
        .ok_or_else(invalid_end)?;
    if audio_frames <= start_frame {
        return Err(invalid("音频结束位置不晚于分析窗起点"));
    }
    if audio_frames < end_frame && !config.allow_incomplete_recording_analysis {
        let end_sec = config.analysis_window_offset_ms as f64 / 1_000.0 + config.analysis_duration;
        return Err(invalid(format!(
            "音频实际时长 {:.1}s 短于分析窗截止 {:.1}s（配置拒绝不完整录音）",
            audio_frames as f64 / rate,
            end_sec
        )));
    }
    let effective_end = end_frame.min(audio_frames);
    Ok(AnalysisWindow {
        window_start_frame: start_frame,
        window_end_frame_exclusive: effective_end,
        window_start_sec: start_frame as f64 / rate,
        window_end_sec: effective_end as f64 / rate,
        effective_window_duration_ms: (effective_end - start_frame) as f64 * 1_000.0 / rate,
    })
}

struct SampleWav {
    stream: WavStream<File>,
    _parent: LockedDirectory,
}

fn open_sample_wav(sample: &Sample, file_index: usize) -> Result<SampleWav> {
    let path = &sample.files[file_index];
    let parent = open_original_parent(path)?;
    let stream = WavStream::open(open_original(
        parent.path(),
        path.file_name().expect("scanned WAV leaf"),
    )?)
    .map_err(invalid)?;
    if stream.info().sample_rate != sample.sample_rate_hz {
        return Err(invalid(format!(
            "WAV sample rate changed since scan: {}",
            path.display()
        )));
    }
    let expected_channels = if sample.morphology == Morphology::MultiChannelWav {
        sample.channels.len()
    } else {
        1
    };
    if usize::from(stream.info().channels) != expected_channels {
        return Err(invalid(format!(
            "WAV channel count changed since scan: {}",
            path.display()
        )));
    }
    Ok(SampleWav {
        stream,
        _parent: parent,
    })
}

fn chunk_frames(channels: usize) -> usize {
    (65_536 / channels.max(1)).clamp(64, 4096)
}

struct Pcm16Input {
    sources: Vec<(SampleWav, Vec<(usize, usize)>)>,
    spec: WavSpec,
}

impl Pcm16Input {
    fn open(
        sample: &Sample,
        mapping: &ChannelMapping,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self> {
        let total_channels = u16::try_from(mapping.mapped_channels.len())
            .ok()
            .filter(|&count| count != 0)
            .ok_or_else(|| invalid("没有可用的 AI 映射通道，或映射通道过多"))?;
        let mut selections: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
        for mapped in &mapping.mapped_channels {
            let source = &sample.channels[mapped.source_channel_index];
            selections
                .entry(source.file_index)
                .or_default()
                .push((source.wav_channel_index, mapped.ai_channel_index));
        }
        let mut sources = Vec::with_capacity(selections.len());
        let mut frames = u64::MAX;
        for (file, columns) in selections {
            check_cancel(cancelled)?;
            let source = open_sample_wav(sample, file)?;
            frames = frames.min(source.stream.info().frames);
            sources.push((source, columns));
        }
        Ok(Self {
            sources,
            spec: WavSpec {
                channels: total_channels,
                sample_rate: sample.sample_rate_hz,
                expected_frames: frames,
            },
        })
    }

    fn write(&mut self, file: &mut File, cancelled: &impl Fn() -> bool) -> Result<String> {
        let channels = usize::from(self.spec.channels);
        let mut frames_per_chunk = chunk_frames(channels);
        let mut max_input_channels = 0;
        for (source, _) in &self.sources {
            let info = source.stream.info();
            let input_channels = usize::from(info.channels);
            max_input_channels = max_input_channels.max(input_channels);
            // read_frames enforces this same byte cap; every input must deliver the same frames per iteration.
            frames_per_chunk = frames_per_chunk
                .min(MAX_READ_BYTES / (input_channels * usize::from(info.bytes_per_sample)));
        }
        let mut decoded = vec![0.0; frames_per_chunk * max_input_channels];
        let mut pcm = vec![0; frames_per_chunk * channels * 2];
        let mut remaining = self.spec.expected_frames;
        let mut digest = Sha256::new();
        let header = self.spec.pcm16_finished_header().map_err(invalid)?;
        file.write_all(&header).map_err(io_error)?;
        while remaining != 0 {
            check_cancel(cancelled)?;
            let frames = remaining.min(frames_per_chunk as u64) as usize;
            for (source, columns) in &mut self.sources {
                check_cancel(cancelled)?;
                let input_channels = usize::from(source.stream.info().channels);
                let input = &mut decoded[..frames * input_channels];
                let read = source.stream.read_frames(input).map_err(io_error)?;
                if read != frames {
                    return Err(io_error("WAV 在读取过程中提前结束"));
                }
                for (input_frame, out_frame) in input
                    .chunks_exact(input_channels)
                    .zip(pcm.chunks_exact_mut(channels * 2))
                {
                    for &(input_ch, output_ch) in columns.iter() {
                        // WavStream normalizes signed PCM against 32768, so format-preserving
                        // reads of existing PCM16 round-trip exactly, including full scale.
                        let value = (input_frame[input_ch] * 32768.0)
                            .round()
                            .clamp(-32768.0, 32767.0) as i16;
                        out_frame[output_ch * 2..output_ch * 2 + 2]
                            .copy_from_slice(&value.to_le_bytes());
                    }
                }
            }
            let payload = &pcm[..frames * channels * 2];
            file.write_all(payload).map_err(io_error)?;
            digest.update(payload);
            remaining -= frames as u64;
        }
        check_cancel(cancelled)?;
        file.sync_all().map_err(io_error)?;
        Ok(format!("{:x}", digest.finalize()))
    }
}

pub(crate) fn prepare_specimen_wav(
    sample: &Sample,
    config: &EvalConfig,
    mapping: &ChannelMapping,
    target: &Path,
    cancelled: &impl Fn() -> bool,
) -> Result<PreparedSpecimen> {
    if let Some(reason) = &sample.unready_reason {
        return Err(invalid(reason));
    }
    let (parent, leaf) = destination_parts(target, "wav")?;
    let parent = LockedDirectory::open(parent).map_err(io_error)?;
    let mut input = Pcm16Input::open(sample, mapping, cancelled)?;
    let spec = input.spec;
    let window = analysis_window(config, spec.sample_rate, spec.expected_frames)?;
    let mut staged = NewOutput::stage(&parent)?;
    // Keep the full selected recording up to the shortest mapped source. Protocol v1
    // applies the returned analysis bounds to this specimen, not to a pre-cropped WAV.
    let pcm16_sha256 = input.write(&mut staged.file, cancelled)?;
    check_cancel(cancelled)?;
    staged.publish(&parent, leaf).map_err(io_error)?;
    Ok(PreparedSpecimen {
        path: target.to_owned(),
        channels: spec.channels,
        sample_rate_hz: spec.sample_rate,
        audio_frames: spec.expected_frames,
        pcm16_sha256,
        window,
    })
}

fn is_probability(value: f64) -> bool {
    (0.0..=1.0).contains(&value)
}

pub(crate) fn predict_sample(
    status: SampleStatus,
    score: Option<f64>,
    raw_passed: Option<bool>,
    threshold: f64,
) -> Prediction {
    match status {
        SampleStatus::Pending => Prediction::Pending,
        SampleStatus::Failed => Prediction::Failed,
        SampleStatus::Ok => {
            let passed = match score {
                Some(score) if is_probability(score) && is_probability(threshold) => {
                    Some(score >= threshold)
                }
                Some(_) => None,
                None => raw_passed,
            };
            match passed {
                Some(true) => Prediction::Ok,
                Some(false) => Prediction::Ng,
                None => Prediction::Failed,
            }
        }
    }
}

pub(crate) fn classify_outcome(truth: Label, prediction: Prediction) -> Outcome {
    match (truth, prediction) {
        (_, Prediction::Pending) => Outcome::Pending,
        (_, Prediction::Failed) => Outcome::Failed,
        (Label::Ng, Prediction::Ok) => Outcome::NgToOk,
        (Label::Ok, Prediction::Ng) => Outcome::OkToNg,
        (Label::NotLabel, Prediction::Ng) => Outcome::NotLabelAsNg,
        (Label::NotLabel, Prediction::Ok) => Outcome::NotLabelAsOk,
        (Label::Ok, Prediction::Ok) => Outcome::TpOk,
        (Label::Ng, Prediction::Ng) => Outcome::TnNg,
    }
}

pub(crate) fn compute_sample_stft(
    sample: &Sample,
    channel_index: usize,
    cancelled: &impl Fn() -> bool,
) -> Result<SampleStft> {
    check_cancel(cancelled)?;
    let channel = sample
        .channels
        .get(channel_index)
        .ok_or_else(|| invalid("STFT 通道编号超出范围"))?;
    let mut source = open_sample_wav(sample, channel.file_index)?;
    let info = source.stream.info();
    if info.frames > MAX_STFT_FRAMES {
        return Err(invalid(format!("WAV 超出 STFT 帧数限制 {MAX_STFT_FRAMES}")));
    }
    const FFT_SIZE: usize = 1024;
    let nfft = info.frames.min(FFT_SIZE as u64) as usize;
    let hop = nfft - 3 * nfft / 4;
    let window_count = 1 + (info.frames - nfft as u64) / hop as u64;
    let fft_bins = nfft / 2 + 1;
    let time_bins = window_count.min(180) as usize;
    let frequency_bins = fft_bins.min(96);
    let mut levels_db = vec![vec![f32::NEG_INFINITY; time_bins]; frequency_bins];
    let rate = f64::from(info.sample_rate);
    let times = (0..time_bins)
        .map(|bin| {
            let first = (bin as u64 * window_count).div_ceil(time_bins as u64);
            let end = ((bin + 1) as u64 * window_count).div_ceil(time_bins as u64);
            let center = (first + end - 1) as f64 / 2.0;
            (center * hop as f64 + nfft as f64 / 2.0) / rate
        })
        .collect();
    let frequencies = (0..frequency_bins)
        .map(|bin| (bin * fft_bins).div_ceil(frequency_bins) as f64 * rate / nfft as f64)
        .collect();
    let channels = usize::from(info.channels);
    let mut interleaved = vec![0.0; chunk_frames(channels) * channels];
    let mut window = DspEngine::new().stft_window(nfft);
    let mut mono = [0.0; FFT_SIZE];
    let mut filled = 0;
    let mut column = 0;
    loop {
        check_cancel(cancelled)?;
        let read = source
            .stream
            .read_frames(&mut interleaved)
            .map_err(io_error)?;
        if read == 0 {
            break;
        }
        for frame in interleaved[..read * channels].chunks_exact(channels) {
            mono[filled] = frame[channel.wav_channel_index];
            filled += 1;
            if filled == nfft {
                let t = (column * time_bins as u64 / window_count) as usize;
                for (f, level) in window.levels(&mono[..nfft]).enumerate() {
                    if !level.is_finite() {
                        return Err(invalid("STFT 幅值超出数值范围"));
                    }
                    let cell = &mut levels_db[f * frequency_bins / fft_bins][t];
                    *cell = cell.max(level as f32);
                }
                column += 1;
                mono.copy_within(hop..nfft, 0);
                filled -= hop;
            }
        }
    }
    for level in levels_db.iter_mut().flatten() {
        // Bounded wire precision without allocating or rounding each FFT window.
        *level = (*level * 10.0).round() / 10.0;
    }
    Ok(SampleStft {
        sample_rate_hz: info.sample_rate,
        duration_sec: info.frames as f64 / rate,
        times,
        frequencies,
        levels_db,
    })
}

fn destination_parts<'a>(target: &'a Path, extension: &str) -> Result<(&'a Path, &'a OsStr)> {
    let invalid_path = || invalid(format!("请选择绝对路径及有效的 .{extension} 文件名"));
    if !target.is_absolute() || !has_extension(target, extension) {
        return Err(invalid_path());
    }
    let leaf = target
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(invalid_path)?;
    if leaf
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err(invalid_path());
    }
    Ok((target.parent().ok_or_else(invalid_path)?, OsStr::new(leaf)))
}

// Both paths are normalized volume-GUID paths from pinned directory handles.
// Compare components rather than string prefixes and use Windows ordinal folding.
fn contains_directory(ancestor: &Path, other: &Path) -> bool {
    let mut child = other.components();
    ancestor.components().all(|component| {
        child.next().is_some_and(|sub| {
            let a = component.as_os_str().encode_wide().collect::<Vec<_>>();
            let b = sub.as_os_str().encode_wide().collect::<Vec<_>>();
            // The strings come from Windows paths and fit the API's i32 lengths.
            unsafe {
                CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1)
                    == CSTR_EQUAL
            }
        })
    })
}

impl Outcome {
    fn export_category(self) -> Option<&'static str> {
        match self {
            Self::NgToOk | Self::OkToNg | Self::Failed | Self::NotLabelAsNg => {
                Some(self.export_folder())
            }
            _ => None,
        }
    }

    fn export_folder(self) -> &'static str {
        match self {
            Self::NgToOk => "NG_to_OK",
            Self::OkToNg => "OK_to_NG",
            Self::Failed => "FAILED",
            Self::NotLabelAsNg => "NOTLABEL_as_NG",
            Self::NotLabelAsOk => "NOTLABEL_as_OK",
            Self::TpOk => "TP_OK",
            Self::TnNg => "TN_NG",
            Self::Pending => "PENDING",
        }
    }
}

// Creation, rename and rollback all operate on the owned file. Another
// process cannot swap a temporary path out from under the export.
struct NewOutput {
    file: File,
    published: bool,
}

impl NewOutput {
    fn create(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .access_mode(FILE_GENERIC_WRITE | DELETE)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        Ok(Self {
            file,
            published: false,
        })
    }

    fn stage(directory: &LockedDirectory) -> Result<Self> {
        directory.lock_writes().map_err(io_error)?;
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(io_error)?;
        Self::create(&directory.path().join(format!(
            ".dataset-eval-{:032x}.part",
            u128::from_le_bytes(nonce)
        )))
        .map_err(io_error)
    }

    fn publish(&mut self, parent: &LockedDirectory, leaf: &OsStr) -> io::Result<()> {
        let name: Vec<_> = leaf.encode_wide().collect();
        let size = std::mem::size_of::<FILE_RENAME_INFORMATION>() + name.len() * 2;
        let mut storage = vec![0u64; size.div_ceil(8)];
        let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        let mut io_status = IO_STATUS_BLOCK::default();
        let target = parent.open_handle(FILE_SHARE_READ | FILE_SHARE_WRITE)?;
        // Windows opens the target directory for file addition during rename.
        // Only relax write sharing once the held staged file guarantees the
        // directory is nonempty (not convertible to a junction). The anchor
        // still prevents replacement of the directory and its ancestors.
        drop(parent.write_lock.borrow_mut().take());
        // The file was opened for synchronous I/O. The aligned buffer includes
        // the inline leaf, and zero ReplaceIfExists forbids clobbering. Target
        // the held directory handle rather than a fresh absolute path lookup.
        let status = unsafe {
            (*info).RootDirectory = target.as_raw_handle();
            (*info).FileNameLength = (name.len() * 2) as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
                name.len(),
            );
            let status = NtSetInformationFile(
                self.file.as_raw_handle(),
                &mut io_status,
                info.cast(),
                size as u32,
                FileRenameInformation,
            );
            if status == 0 {
                io_status.Anonymous.Status
            } else {
                status
            }
        };
        if status != 0 {
            // A collision can retry with another leaf. Restore protection
            // before the caller's next cancellation poll.
            parent.lock_writes()?;
            return Err(io::Error::from_raw_os_error(
                unsafe { RtlNtStatusToDosError(status) } as i32,
            ));
        }
        self.published = true;
        Ok(())
    }
}

impl Drop for NewOutput {
    fn drop(&mut self) {
        if !self.published {
            let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
            // Only the file created by this handle is eligible for rollback.
            let ok = unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    FileDispositionInfo,
                    (&delete as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of_val(&delete) as u32,
                )
            };
            if ok == 0 {
                eprintln!(
                    "无法移除未完成的测试集导出文件：{}",
                    io::Error::last_os_error()
                );
            }
        }
    }
}

fn stage_csv(directory: &LockedDirectory, text: &str) -> Result<NewOutput> {
    let mut staged = NewOutput::stage(directory)?;
    staged.file.write_all(b"\xef\xbb\xbf").map_err(io_error)?;
    staged
        .file
        .write_all(text.strip_prefix('\u{feff}').unwrap_or(text).as_bytes())
        .map_err(io_error)?;
    Ok(staged)
}

fn publish_csv(
    mut staged: NewOutput,
    parent: &LockedDirectory,
    leaf: &OsStr,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    check_cancel(cancelled)?;
    staged.file.sync_all().map_err(io_error)?;
    check_cancel(cancelled)?;
    staged.publish(parent, leaf).map_err(io_error)
}

pub(crate) fn write_csv_atomic(
    dataset_dir: &Path,
    target: &Path,
    text: &str,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    check_cancel(cancelled)?;
    let (parent, leaf) = destination_parts(target, "csv")?;
    let dataset = AnchoredDirectory::open(dataset_dir).map_err(invalid)?;
    let parent = LockedDirectory::open(parent).map_err(destination_conflict)?;
    if contains_directory(dataset.resolved_guid_directory(), parent.path()) {
        return Err(destination_conflict("CSV 不得写入测试集目录"));
    }
    let physical = parent.path();
    let target = physical.join(leaf);
    match fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_dir() || is_reparse(&meta) => {
            return Err(destination_conflict("CSV 目标不得是目录或重解析点"));
        }
        Ok(_) => return Err(io_error("CSV 目标文件已存在")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
    }
    publish_csv(stage_csv(&parent, text)?, &parent, leaf, cancelled)
}

fn wav_destination<T>(
    directory: &Path,
    name: &OsStr,
    cancelled: &impl Fn() -> bool,
    mut create: impl FnMut(&Path) -> io::Result<T>,
) -> Result<(OsString, T)> {
    let stem = Path::new(name)
        .file_stem()
        .expect("scanned WAV leaf")
        .to_string_lossy();
    for suffix in 1u32.. {
        check_cancel(cancelled)?;
        let name = if suffix == 1 {
            name.to_owned()
        } else {
            let ending = format!("__{suffix}.wav");
            let mut units = ending.len();
            stem.chars()
                .take_while(|ch| {
                    units += ch.len_utf16();
                    units <= 255
                })
                .chain(ending.chars())
                .collect::<String>()
                .into()
        };
        let path = directory.join(&name);
        match create(&path) {
            Ok(result) => return Ok((name, result)),
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    || fs::symlink_metadata(&path).is_ok() =>
            {
                continue
            }
            Err(error) => return Err(io_error(error)),
        }
    }
    unreachable!("Windows cannot hold that many same-stem WAV files")
}

fn copy_original_wav(
    source: &Path,
    directory: &LockedDirectory,
    cancelled: &impl Fn() -> bool,
) -> Result<OsString> {
    let parent = open_original_parent(source)?;
    let name = source.file_name().expect("scanned WAV leaf");
    let mut source = open_original(parent.path(), name)?;
    directory.lock_writes().map_err(io_error)?;
    let (name, mut destination) =
        wav_destination(directory.path(), name, cancelled, NewOutput::create)?;
    let mut bytes = [0; 65_536];
    loop {
        check_cancel(cancelled)?;
        let count = source.read(&mut bytes).map_err(io_error)?;
        if count == 0 {
            break;
        }
        destination
            .file
            .write_all(&bytes[..count])
            .map_err(io_error)?;
    }
    destination.file.sync_all().map_err(io_error)?;
    destination.published = true;
    Ok(name)
}

fn extract_original_wav(
    sample: &Sample,
    mapping: &ChannelMapping,
    directory: &LockedDirectory,
    cancelled: &impl Fn() -> bool,
) -> Result<OsString> {
    let mut input = Pcm16Input::open(sample, mapping, cancelled)?;
    let mut temp = NewOutput::stage(directory)?;
    input.write(&mut temp.file, cancelled)?;
    let name = sample.files[0].file_name().expect("multi-channel WAV leaf");
    wav_destination(directory.path(), name, cancelled, |target| {
        temp.publish(
            directory,
            target.file_name().expect("generated export leaf"),
        )
    })
    .map(|(name, ())| name)
}

pub(crate) fn export_error_audio(
    options: &ExportOptions<'_>,
    rows: &[ExportSample<'_>],
    cancelled: &impl Fn() -> bool,
) -> Result<ExportReport> {
    check_cancel(cancelled)?;
    if !is_probability(options.threshold) {
        return Err(invalid("错误音频导出的阈值或类别无效"));
    }
    let sample_ids = match options.selection {
        ExportSelection::Categories(categories) => {
            if categories.is_empty() || categories.iter().any(|c| c.export_category().is_none()) {
                return Err(invalid("错误音频导出的阈值或类别无效"));
            }
            BTreeSet::new()
        }
        ExportSelection::SampleIds(ids) => {
            let ids: BTreeSet<_> = ids.iter().copied().collect();
            let row_ids = rows.iter().map(|r| r.sample.sample_id).collect();
            if ids.is_empty() || ids.contains(&0) || !ids.is_subset(&row_ids) {
                return Err(invalid("选择的导出样本编号无效"));
            }
            ids
        }
    };
    let dataset = AnchoredDirectory::open(options.dataset_dir).map_err(invalid)?;
    let export = LockedDirectory::open(options.export_dir).map_err(destination_conflict)?;
    let dataset = dataset.resolved_guid_directory();
    if contains_directory(dataset, export.path()) || contains_directory(export.path(), dataset) {
        return Err(destination_conflict("导出目录不得与测试集目录重叠"));
    }
    let selected = rows
        .iter()
        .filter_map(|row| {
            let outcome = classify_outcome(
                row.sample.true_label,
                predict_sample(row.status, row.score, row.raw_passed, options.threshold),
            );
            let selected = match options.selection {
                ExportSelection::Categories(categories) => categories.contains(&outcome),
                ExportSelection::SampleIds(_) => sample_ids.contains(&row.sample.sample_id),
            };
            selected.then_some((outcome, row))
        })
        .collect::<Vec<_>>();
    let mut directories = BTreeMap::new();
    for outcome in selected
        .iter()
        .map(|&(outcome, _)| outcome)
        .collect::<BTreeSet<_>>()
    {
        check_cancel(cancelled)?;
        let name = outcome.export_folder();
        match fs::create_dir(export.path().join(name)) {
            Ok(()) => {}
            Err(ref error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error(error)),
        }
        let directory =
            LockedDirectory::open(&options.export_dir.join(name)).map_err(destination_conflict)?;
        if directory.path().parent() != Some(export.path()) {
            return Err(destination_conflict("导出类别目录未位于已验证的导出根目录"));
        }
        directories.insert(outcome, directory);
    }
    let mut report = ExportReport::default();
    let csv_path = options.export_dir.join("summary.csv");
    let mut summary = if options.summary_csv {
        match stage_csv(
            &export,
            "sample_id,true_label,score,threshold,outcome,source_path,export_path\r\n",
        ) {
            Ok(staged) => Some(staged),
            Err(error) => {
                report.errors.push(ExportError {
                    path: csv_path.clone(),
                    message: error.message,
                });
                None
            }
        }
    } else {
        None
    };
    for (outcome, row) in selected {
        check_cancel(cancelled)?;
        let sample = row.sample;
        let category = outcome.export_folder();
        let directory = &directories[&outcome];
        let mut files_copied = 0;
        let mut record = |source: &Path, copy: Result<OsString>| -> Result<()> {
            match copy {
                Ok(name) => {
                    files_copied += 1;
                    if let Some(staged) = &mut summary {
                        let output = Path::new(category).join(name);
                        if let Err(error) = write!(
                            staged.file,
                            "{},{},{},{},{},{},{}\r\n",
                            sample.sample_id,
                            sample.true_label.as_str(),
                            row.score
                                .filter(|&v| is_probability(v))
                                .map_or_else(String::new, |v| v.to_string()),
                            options.threshold,
                            category,
                            quoted_field(&source.to_string_lossy()),
                            quoted_field(&output.to_string_lossy())
                        ) {
                            report.errors.push(ExportError {
                                path: csv_path.clone(),
                                message: error.to_string(),
                            });
                            summary = None;
                        }
                    }
                }
                Err(error) if error.code == "CANCELLED" => return Err(error),
                Err(error) => report.errors.push(ExportError {
                    path: source.to_owned(),
                    message: error.message,
                }),
            }
            Ok(())
        };
        match options.mode {
            ExportMode::RawAllChannels => {
                for path in &sample.files {
                    record(path, copy_original_wav(path, directory, cancelled))?;
                }
            }
            ExportMode::AiSelectedOnly if row.mapping.mapped_channels.is_empty() => {
                record(&sample.files[0], Err(invalid("没有可导出的 AI 映射通道")))?;
            }
            ExportMode::AiSelectedOnly if sample.morphology == Morphology::MultiChannelWav => {
                record(
                    &sample.files[0],
                    extract_original_wav(sample, row.mapping, directory, cancelled),
                )?;
            }
            ExportMode::AiSelectedOnly => {
                for mapped in &row.mapping.mapped_channels {
                    let path =
                        &sample.files[sample.channels[mapped.source_channel_index].file_index];
                    record(path, copy_original_wav(path, directory, cancelled))?;
                }
            }
        }
        if files_copied != 0 {
            report.exported_samples += 1;
            report.copied_files += files_copied;
            *report.category_counts.entry(outcome).or_default() += 1;
        }
    }
    if let Some(staged) = summary {
        match publish_csv(staged, &export, OsStr::new("summary.csv"), cancelled) {
            Ok(()) => report.summary_csv_path = Some(csv_path),
            Err(error) if error.code == "CANCELLED" => return Err(error),
            Err(error) => report.errors.push(ExportError {
                path: csv_path,
                message: error.message,
            }),
        }
    }
    check_cancel(cancelled)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::{
        dsp::DspEngine,
        playback_wav::{Encoding, WavStream},
    };
    use rusqlite::Connection;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{
        cell::Cell,
        fs::{self, File, OpenOptions},
        io::Write,
        os::windows::fs::OpenOptionsExt,
        process::Command,
    };

    // Scope the test allocator's accounting to the calling thread, so the
    // harness and other tests do not affect the measured STFT working set.
    thread_local! {
        static HEAP: Cell<Option<(isize, isize)>> = const { Cell::new(None) };
    }

    struct MeasuringAllocator;
    #[global_allocator]
    static ALLOCATOR: MeasuringAllocator = MeasuringAllocator;

    fn count_bytes(delta: isize) {
        let _ = HEAP.try_with(|state| {
            if let Some((current, peak)) = state.get() {
                let current = current + delta;
                state.set(Some((current, peak.max(current))));
            }
        });
    }

    // Allocation, alignment, and ownership are delegated unchanged to System.
    unsafe impl std::alloc::GlobalAlloc for MeasuringAllocator {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            let ptr = unsafe { std::alloc::System.alloc(layout) };
            if !ptr.is_null() {
                count_bytes(layout.size() as isize);
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            count_bytes(-(layout.size() as isize));
            unsafe { std::alloc::System.dealloc(ptr, layout) };
        }
    }

    fn measure_peak<T>(run: impl FnOnce() -> T) -> (T, usize) {
        HEAP.with(|state| {
            assert!(state.replace(Some((0, 0))).is_none());
            let result = run();
            (result, state.replace(None).unwrap().1 as usize)
        })
    }

    struct Fixture {
        root: tempfile::TempDir,
        dataset: PathBuf,
        export: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let dataset = root.path().join("Dataset");
            let export = root.path().join("Export");
            fs::create_dir(&dataset).unwrap();
            fs::create_dir(&export).unwrap();
            Self {
                root,
                dataset,
                export,
            }
        }

        fn path(&self, relative: &str) -> PathBuf {
            let path = self.dataset.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            path
        }

        fn pcm(&self, relative: &str, channels: u16, rate: u32, samples: &[i16]) -> PathBuf {
            let path = self.path(relative);
            let mut file = write_header(&path, 1, channels, rate, 16, (samples.len() * 2) as u32);
            for sample in samples {
                file.write_all(&sample.to_le_bytes()).unwrap();
            }
            path
        }

        fn silence(&self, relative: &str, channels: u16, rate: u32, frames: u32) -> PathBuf {
            let path = self.path(relative);
            let bytes = frames * u32::from(channels) * 2;
            write_header(&path, 1, channels, rate, 16, bytes)
                .set_len(44 + u64::from(bytes))
                .unwrap();
            path
        }

        fn scan(&self, exclude: bool) -> DatasetScan {
            scan_dataset(&self.dataset, exclude, &|| false).unwrap()
        }
    }

    fn write_header(
        path: &Path,
        format: u16,
        channels: u16,
        rate: u32,
        bits: u16,
        data: u32,
    ) -> File {
        let mut file = File::create(path).unwrap();
        let align = channels * (bits / 8);
        file.write_all(b"RIFF").unwrap();
        file.write_all(&(36 + data).to_le_bytes()).unwrap();
        file.write_all(b"WAVEfmt \x10\0\0\0").unwrap();
        file.write_all(&format.to_le_bytes()).unwrap();
        file.write_all(&channels.to_le_bytes()).unwrap();
        file.write_all(&rate.to_le_bytes()).unwrap();
        file.write_all(&(rate * u32::from(align)).to_le_bytes())
            .unwrap();
        file.write_all(&align.to_le_bytes()).unwrap();
        file.write_all(&bits.to_le_bytes()).unwrap();
        file.write_all(b"data").unwrap();
        file.write_all(&data.to_le_bytes()).unwrap();
        file
    }

    fn channels(sample: &Sample) -> Vec<u32> {
        sample
            .channels
            .iter()
            .map(|channel| channel.number)
            .collect()
    }

    fn config(selected_channels: &[u16]) -> EvalConfig {
        EvalConfig {
            config_id: 1,
            selected_channels: selected_channels.to_vec(),
            analysis_window_offset_ms: 0,
            analysis_duration: 0.01,
            allow_incomplete_recording_analysis: false,
        }
    }

    fn junction(path: &Path, points_to: &Path) {
        let output = Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(path.components().collect::<PathBuf>())
            .arg(points_to.components().collect::<PathBuf>())
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
    }

    #[test]
    fn scan_groups_excluded_aliases_counts_ignored_and_reports_corrupt_headers() {
        let f = Fixture::new();
        f.pcm("ok/nested/batch1.WAV", 2, 51_199, &[1, -1]);
        f.pcm("Ng/a.wav", 1, 7_321, &[1]);
        for name in ["NOTLABEL", "not_label", "Not_Labeled"] {
            f.pcm(&format!("{name}/CH2_unit.wav"), 1, 8_000, &[1]);
            f.pcm(&format!("{name}/unit_CH4.WAV"), 1, 8_000, &[2]);
        }
        f.pcm("not_label/normal.wav", 1, 8_000, &[1]);
        f.pcm("not_label/unit_ch02.wav", 1, 8_000, &[1]);
        for path in [
            "notes/nested/deep/readme.txt",
            "notes/extra.wav",
            "root.wav",
            "ok/nested/note.txt",
        ] {
            fs::write(f.path(path), []).unwrap();
        }
        fs::write(f.path("notes/scratch.TMP"), []).unwrap();
        f.pcm("Ng/~$temporary.wav", 1, 8_000, &[1]);
        let hidden = f.path("Ng/hidden.wav");
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .attributes(2)
            .open(hidden)
            .unwrap();
        fs::write(f.path("Ng/bad.wav"), b"bad header").unwrap();
        fs::write(f.path("not_label/bad.wav"), b"bad header").unwrap();
        let scan = f.scan(true);
        assert_eq!(scan.dataset_dir, f.dataset);
        assert_eq!(scan.summary.total_samples, 2);
        assert_eq!(
            (
                scan.summary.ok_samples,
                scan.summary.ng_samples,
                scan.summary.notlabel_samples
            ),
            (1, 1, 0)
        );
        assert_eq!(scan.summary.ignored_files, 5);
        assert_eq!(scan.summary.corrupt_files, 2);
        assert_eq!(scan.summary.excluded_notlabel_samples, 4);
        assert_eq!(scan.summary.excluded_notlabel_files, 8);
        assert!(scan
            .warnings
            .iter()
            .any(|warning| warning.path.ends_with("Ng/bad.wav")));
        assert!(scan
            .warnings
            .iter()
            .any(|warning| warning.path.ends_with("not_label/bad.wav")));
        assert!(scan
            .samples
            .iter()
            .any(|s| s.morphology == Morphology::MultiChannelWav && s.sample_rate_hz == 51_199));
        let included = f.scan(false);
        assert_eq!(included.summary.total_samples, 6);
        assert_eq!(included.summary.notlabel_samples, 4);
        assert_eq!(included.summary.excluded_notlabel_samples, 0);
    }

    #[test]
    fn scan_rejects_empty_relative_and_reparse_roots_and_skips_reparse_entries() {
        let f = Fixture::new();
        let wav = f.pcm("NOTLABEL/valid.wav", 1, 8000, &[1]);
        assert_eq!(
            scan_dataset(Path::new("relative"), false, &|| false)
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            scan_dataset(&wav, false, &|| false).unwrap_err().code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            scan_dataset(&f.dataset.join("missing"), false, &|| false)
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        let error = scan_dataset(&f.dataset, true, &|| false).unwrap_err();
        assert_eq!(error.code, "INVALID_ARGUMENT");
        assert_eq!(error.scan_summary.unwrap().excluded_notlabel_files, 1);
        junction(&f.dataset.join("OK"), wav.parent().unwrap());
        junction(&f.dataset.join("notes"), wav.parent().unwrap());
        junction(&f.root.path().join("Alias"), &f.dataset);
        assert_eq!(
            scan_dataset(&f.root.path().join("Alias"), false, &|| false)
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            scan_dataset(&f.root.path().join("Alias/NOTLABEL"), false, &|| false)
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        // Creating file symlinks requires Developer Mode or elevated privileges. The junction coverage above is unconditional.
        let _ = std::os::windows::fs::symlink_file(&wav, f.path("NG/alias.wav"));
        let scan = f.scan(false);
        assert_eq!(scan.summary.total_samples, 1);
        assert_eq!(scan.summary.ignored_files, 0);
        assert_eq!(scan.summary.corrupt_files, 0);
        assert_eq!(
            scan_dataset(&f.dataset, false, &|| true).unwrap_err().code,
            "CANCELLED"
        );
    }

    #[test]
    fn scan_denies_writes_to_every_walked_directory_during_nested_enumeration() {
        let f = Fixture::new();
        f.pcm("OK/nested/a.wav", 1, 8_000, &[1]);
        let recognized = f.dataset.join("OK");
        let nested = recognized.join("nested");
        let directories = [&f.dataset, &recognized, &nested];
        // Junction conversion needs a writable directory handle. Probe real
        // Windows sharing at the traversal's existing cancellation boundary.
        let open_for_write = |path: &Path| {
            OpenOptions::new()
                .write(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
        };
        for directory in directories {
            assert!(open_for_write(directory).is_ok());
        }
        let observed_locked_walk = Cell::new(false);
        let scan = scan_dataset(&f.dataset, false, &|| {
            if directories.iter().all(|directory| {
                open_for_write(directory)
                    .err()
                    .and_then(|error| error.raw_os_error())
                    == Some(windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32)
            }) {
                observed_locked_walk.set(true);
            }
            false
        })
        .unwrap();
        assert_eq!(scan.samples.len(), 1);
        assert!(
            observed_locked_walk.get(),
            "walk never denied writes to the whole traversed chain"
        );
        for directory in directories {
            assert!(open_for_write(directory).is_ok());
        }
    }

    #[test]
    fn scan_preserves_all_corrupt_file_warnings_on_empty_result() {
        let f = Fixture::new();
        let corrupt = [f.path("OK/bad.wav"), f.path("NG/nested/empty.wav")];
        fs::write(&corrupt[0], b"not a WAV header").unwrap();
        fs::write(&corrupt[1], []).unwrap();
        let error = scan_dataset(&f.dataset, false, &|| false).unwrap_err();
        assert_eq!(error.code, "INVALID_ARGUMENT");
        let summary = error.scan_summary.as_ref().unwrap();
        assert_eq!(summary.total_samples, 0);
        assert_eq!(summary.corrupt_files, corrupt.len());
        assert_eq!(error.scan_warnings.len(), corrupt.len());
        for path in corrupt {
            assert!(error
                .scan_warnings
                .iter()
                .any(|warning| warning.path == path && !warning.message.is_empty()));
        }
        assert!(serde_json::to_value(&error)
            .unwrap()
            .get("scan_warnings")
            .is_none());
    }

    #[test]
    fn scan_counts_temp_non_wavs_only_in_recognized_subtrees() {
        let f = Fixture::new();
        f.pcm("OK/a.wav", 1, 8_000, &[1]);
        fs::write(f.path("OK/scratch.tmp"), []).unwrap();
        let scan = f.scan(false);
        assert_eq!(scan.summary.ignored_files, 1);
        assert_eq!(scan.samples.len(), 1);
        assert_eq!(scan.samples[0].name, "a.wav");

        for path in [
            "OK/nested/~$pending.txt",
            "notes/scratch.tmp",
            "notes/~$pending.txt",
        ] {
            fs::write(f.path(path), []).unwrap();
        }
        f.pcm("OK/~$pending.wav", 1, 8_000, &[1]);
        let scan = f.scan(false);
        assert_eq!(scan.summary.ignored_files, 2);
        assert_eq!(scan.summary.corrupt_files, 0);
        assert_eq!(scan.samples.len(), 1);
        assert_eq!(scan.samples[0].name, "a.wav");

        fs::write(f.path("OK/hidden/scratch.tmp"), []).unwrap();
        fs::write(f.path("OK/hidden/nested/~$pending.txt"), []).unwrap();
        f.pcm("OK/hidden/nested/excluded.wav", 1, 8_000, &[1]);
        fs::write(f.path("notes/hidden/scratch.tmp"), []).unwrap();
        for directory in ["OK/hidden", "notes/hidden"] {
            let path = f.dataset.join(directory).components().collect::<PathBuf>();
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            // The NUL-terminated path remains valid through the call.
            let result = unsafe {
                windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(
                    wide.as_ptr(),
                    FILE_ATTRIBUTE_HIDDEN,
                )
            };
            assert_ne!(
                result,
                0,
                "{}: {}",
                path.display(),
                io::Error::last_os_error()
            );
        }
        let scan = f.scan(false);
        assert_eq!(scan.summary.ignored_files, 5);
        assert_eq!(scan.summary.corrupt_files, 0);
        assert_eq!(scan.samples.len(), 1);
        assert_eq!(scan.samples[0].name, "a.wav");
    }

    #[test]
    fn scan_limits_recognized_wavs_including_excluded_and_corrupt() {
        let f = Fixture::new();
        let only = f.pcm("OK/one.wav", 1, 8_000, &[1]);
        let folder = f.path("NOTLABEL/placeholder").parent().unwrap().to_owned();
        for index in 0..MAX_WAV_FILES {
            File::create(folder.join(format!("{index}.wav"))).unwrap();
        }
        assert_eq!(
            scan_dataset(&f.dataset, true, &|| false).unwrap_err().code,
            "DATASET_TOO_LARGE"
        );
        fs::remove_file(only).unwrap();
        let error = scan_dataset(&f.dataset, true, &|| false).unwrap_err();
        assert_eq!(error.code, "INVALID_ARGUMENT");
        assert_eq!(error.scan_summary.unwrap().corrupt_files, MAX_WAV_FILES);
    }

    #[test]
    fn channel_tag_patterns_preserve_ordinary_words() {
        for (name, number, stem) in [
            ("CH2_a", 2, "a"),
            ("cHaNnEl- 004__run", 4, "run"),
            ("ch1-sample", 1, "sample"),
            ("a_cH1", 1, "a"),
            ("a- CHANNEL_ 02", 2, "a"),
            ("motor01CH002", 2, "motor01"),
            ("CH65536_a", 65536, "a"),
        ] {
            assert_eq!(parse_channel_tag(name), Some((number, stem)), "{name}");
        }
        for name in [
            "batch1",
            "switch2",
            "match1",
            "pitch3",
            "motorCH2",
            "motor01ch2",
            "a_CH0",
            "ch1_",
            "a_CH4294967296",
        ] {
            assert_eq!(parse_channel_tag(name), None, "{name}");
        }
    }

    #[test]
    fn scan_pairs_only_mono_with_same_parent_and_label_and_marks_ambiguities() {
        let f = Fixture::new();
        let first = f.pcm("NG/CH2_a.wav", 1, 8_000, &[9]);
        f.pcm("NG/a_CH02.wav", 1, 9_000, &[10]);
        f.pcm("NG/CH4_A.wav", 1, 8_000, &[2]);
        f.pcm("OK/a_ch1.wav", 1, 8_000, &[1]);
        f.pcm("OK/A_ch2.wav", 1, 8_000, &[2]);
        f.pcm("OK/nested/a_ch2.wav", 1, 8_000, &[1]);
        f.pcm("OK/nested/a_ch3.wav", 1, 9_000, &[2]);
        f.pcm("NG/motor01CH2.wav", 1, 8_000, &[1]);
        f.pcm("NG/motor01-Ch4.wav", 1, 8_000, &[1]);
        f.pcm("OK/foo_CH1.wav", 2, 8_000, &[1, 2]);
        f.pcm("OK/foo_ch2.wav", 1, 8_000, &[1]);
        let scan = f.scan(false);
        assert_eq!(scan.samples.len(), 6);
        let paired = scan
            .samples
            .iter()
            .find(|s| s.true_label == Label::Ng && s.name == "a")
            .unwrap();
        assert_eq!(channels(paired), [2, 4]);
        assert_eq!(paired.files[paired.channels[0].file_index], first);
        assert_eq!(paired.files.len(), 3);
        assert!(paired.unready_reason.is_none());
        assert!(scan
            .warnings
            .iter()
            .any(|warning| warning.message.contains("Duplicate channel CH2")));
        assert!(scan
            .warnings
            .iter()
            .any(|warning| warning.message.contains("sample rate")));
        let mismatch = scan.samples.iter().find(|s| channels(s) == [2, 3]).unwrap();
        assert!(mismatch
            .unready_reason
            .as_ref()
            .unwrap()
            .contains("sample rate"));
        let tagged_multi = scan
            .samples
            .iter()
            .find(|s| s.name == "foo_CH1.wav")
            .unwrap();
        assert_eq!(tagged_multi.morphology, Morphology::MultiChannelWav);
        assert_eq!(channels(tagged_multi), [1, 2]);
        assert!(scan
            .warnings
            .iter()
            .any(|warning| warning.message.contains("multi-channel")));
        assert_eq!(
            scan.samples.iter().map(|s| s.sample_id).collect::<Vec<_>>(),
            f.scan(false)
                .samples
                .iter()
                .map(|s| s.sample_id)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn mapping_prefers_any_overlap_respects_config_order_and_only_then_falls_back() {
        let f = Fixture::new();
        f.pcm("OK/both_CH2.wav", 1, 8_000, &[1]);
        f.pcm("OK/both_CH4.wav", 1, 8_000, &[1]);
        f.pcm("OK/partial.wav", 2, 8_000, &[1, 2]);
        f.pcm("OK/none_CH1.wav", 1, 8_000, &[1]);
        f.pcm("OK/none_CH3.wav", 1, 8_000, &[1]);
        let scan = f.scan(false);
        let by_name = |name| scan.samples.iter().find(|s| s.name == name).unwrap();
        let run = |name, order: &[u16], first| {
            let mapping = resolve_channel_mapping(by_name(name), &config(order), first);
            let rows = mapping
                .mapped_channels
                .iter()
                .map(|m| {
                    (
                        m.source_channel_number,
                        m.config_channel,
                        m.ai_channel_index,
                    )
                })
                .collect::<Vec<_>>();
            (mapping.strategy, rows)
        };
        assert_eq!(
            run("both", &[1, 3], false),
            (MappingStrategy::MatchedCh, vec![(2, 1, 0), (4, 3, 1)])
        );
        assert_eq!(
            run("both", &[3, 1], true),
            (MappingStrategy::MatchedCh, vec![(4, 3, 0)])
        );
        assert_eq!(
            run("partial.wav", &[3, 1], false),
            (MappingStrategy::MatchedCh, vec![(2, 1, 0)])
        );
        assert_eq!(
            run("none", &[1, 3], false),
            (MappingStrategy::OrdinalFallback, vec![(1, 1, 0), (3, 3, 1)])
        );
        assert_eq!(
            run("none", &[3, 1], true),
            (MappingStrategy::OrdinalFallback, vec![(1, 3, 0)])
        );
    }

    #[test]
    fn recipe_reads_sqlite_types_freezes_unbound_toolchain_and_detects_changes() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(r#"
            CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT, selected_channels TEXT,
                analysis_window_offset_ms INTEGER, analysis_duration REAL, allow_incomplete_recording_analysis INTEGER);
            CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER);
            CREATE TABLE ai_toolchain_table(toolchain_id TEXT PRIMARY KEY, enabled INTEGER, version TEXT, updated_time TEXT,
                entrypoint TEXT, package_dir TEXT, execution_mode TEXT, protocol_version INTEGER, default_timeout_ms INTEGER, params_json TEXT);
            CREATE TABLE test_config_ai_binding_table(config_id INTEGER, toolchain_id TEXT, params_json TEXT, enabled INTEGER);
            INSERT INTO test_config_table VALUES (1,'line','[3,1]',500,1.25,1);
            INSERT INTO ai_toolchain_table VALUES ('free',1,'1','then','infer.exe','C:\AI','resident_process',5000,1000,'{}');
            UPDATE ai_toolchain_table SET protocol_version=1, params_json='{"decision_threshold":0.72}';
            INSERT INTO test_config_ai_binding_table VALUES (1,'another','{}',1);
        "#).unwrap();
        let read = |id, tool| {
            let tx = db.unchecked_transaction().unwrap();
            read_eval_config_and_toolchain(&tx, id, tool)
        };
        let recipe = read(1, "free").unwrap();
        assert_eq!(recipe.config.selected_channels, [3, 1]);
        assert_eq!(recipe.config.analysis_duration, 1.25);
        assert_eq!(recipe.config.analysis_window_offset_ms, 500);
        assert!(recipe.config.allow_incomplete_recording_analysis);
        assert_eq!(recipe.default_threshold, Some(0.72));
        let tx = db.unchecked_transaction().unwrap();
        assert_eq!(
            recipe.toolchain,
            crate::develop_capture_plan::freeze_toolchain(&tx, "free", None).unwrap()
        );
        tx.commit().unwrap();
        db.execute_batch(r#"UPDATE ai_toolchain_table SET params_json='{"decision_threshold":2}'; UPDATE test_config_table SET allow_incomplete_recording_analysis=0;"#).unwrap();
        let new = read(1, "free").unwrap();
        assert_eq!(new.default_threshold, None);
        assert!(!new.config.allow_incomplete_recording_analysis);
        assert_ne!(new.config_snapshot, recipe.config_snapshot);
        assert_ne!(
            new.toolchain["execution_revision"],
            recipe.toolchain["execution_revision"]
        );
        assert_eq!(read(2, "free").unwrap_err().code, "INVALID_ARGUMENT");
        assert_eq!(read(1, "missing").unwrap_err().code, "INVALID_ARGUMENT");
        db.execute_batch("UPDATE test_config_table SET selected_channels='[]';")
            .unwrap();
        assert_eq!(read(1, "free").unwrap_err().code, "INVALID_ARGUMENT");
        db.execute_batch(
            "UPDATE test_config_table SET selected_channels='[0]',analysis_window_offset_ms=-1;",
        )
        .unwrap();
        assert_eq!(read(1, "free").unwrap_err().code, "INVALID_ARGUMENT");
        db.execute_batch("UPDATE test_config_table SET analysis_window_offset_ms=0; UPDATE ai_toolchain_table SET enabled=0;").unwrap();
        assert_eq!(read(1, "free").unwrap_err().code, "TOOLCHAIN_DISABLED");
    }

    #[test]
    fn analysis_window_uses_exact_decimal_endpoints() {
        let mut config = config(&[0]);
        config.analysis_duration = 0.29;
        let window = analysis_window(&config, 48_000, 13_920).unwrap();
        assert_eq!(
            (window.window_start_frame, window.window_end_frame_exclusive),
            (0, 13_920)
        );
        let error = analysis_window(&config, 48_000, 13_919).err().unwrap();
        assert_eq!(error.code, "INVALID_ARGUMENT");
        assert!(error.message.contains("配置拒绝不完整录音"));

        config.analysis_window_offset_ms = 10;
        let window = analysis_window(&config, 48_000, 14_401).unwrap();
        assert_eq!(
            (window.window_start_frame, window.window_end_frame_exclusive),
            (480, 14_400)
        );

        config.analysis_window_offset_ms = 1;
        config.analysis_duration = 0.106;
        let window = analysis_window(&config, 44_100, 4_720).unwrap();
        assert_eq!(
            (window.window_start_frame, window.window_end_frame_exclusive),
            (44, 4_718)
        );
    }

    #[test]
    fn specimen_interleaves_float_and_pcm_and_clamps_window_without_touching_originals() {
        let f = Fixture::new();
        let pcm = f.pcm("OK/CH2_a.wav", 1, 1_000, &[123, -456, 789, 32767]);
        let float = f.path("OK/a_CH4.wav");
        let mut file = write_header(&float, 3, 1, 1_000, 32, 12);
        for value in [0.25_f32, 2.0, -2.0] {
            file.write_all(&value.to_le_bytes()).unwrap();
        }
        drop(file);
        let originals = [fs::read(&pcm).unwrap(), fs::read(&float).unwrap()];
        let scan = f.scan(false);
        let mut config = config(&[3, 1]);
        config.analysis_window_offset_ms = 1;
        let sample = &scan.samples[0];
        let mapping = resolve_channel_mapping(sample, &config, false);
        let path = f.export.join("specimen.wav");
        let error = prepare_specimen_wav(sample, &config, &mapping, &path, &|| false).unwrap_err();
        assert_eq!(error.code, "INVALID_ARGUMENT");
        assert!(error.message.contains("配置拒绝不完整录音"));
        assert!(!path.exists());
        config.allow_incomplete_recording_analysis = true;
        let prepared = prepare_specimen_wav(sample, &config, &mapping, &path, &|| false).unwrap();
        assert_eq!(prepared.path, path);
        assert_eq!(prepared.audio_frames, 3);
        assert_eq!(prepared.channels, 2);
        assert_eq!(prepared.sample_rate_hz, 1000);
        assert_eq!(prepared.window.window_start_frame, 1);
        assert_eq!(prepared.window.window_end_frame_exclusive, 3);
        assert_eq!(prepared.window.window_start_sec, 0.001);
        assert_eq!(prepared.window.window_end_sec, 0.003);
        assert_eq!(prepared.window.effective_window_duration_ms, 2.0);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(
            prepared.pcm16_sha256,
            format!("{:x}", Sha256::digest(&bytes[44..]))
        );
        let mut wave = WavStream::open(File::open(&path).unwrap()).unwrap();
        assert_eq!(wave.info().encoding, Encoding::Pcm);
        let mut output = [0.0; 6];
        assert_eq!(wave.read_frames(&mut output).unwrap(), 3);
        assert_eq!(
            output.map(|x| (x * 32768.0) as i16),
            [8192, 123, 32767, -456, -32768, 789]
        );
        drop(wave);
        assert!(prepare_specimen_wav(sample, &config, &mapping, &path, &|| false).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        config.analysis_window_offset_ms = 3;
        assert_eq!(
            prepare_specimen_wav(sample, &config, &mapping, &path, &|| false)
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(fs::read(pcm).unwrap(), originals[0]);
        assert_eq!(fs::read(float).unwrap(), originals[1]);
    }

    #[test]
    fn specimen_cancels_mid_stream_and_rechecks_source_access_and_rate() {
        let f = Fixture::new();
        let first = f.silence("OK/sub/a_ch2.wav", 1, 8000, 20_000);
        let second = f.silence("OK/sub/a_ch4.wav", 1, 8000, 20_000);
        let sample = &f.scan(false).samples[0];
        let config = config(&[1, 3]);
        let mapping = resolve_channel_mapping(sample, &config, false);
        let path = f.export.join("specimen.wav");
        let calls = Cell::new(0);
        let stop = || {
            calls.set(calls.get() + 1);
            if calls.get() == 3 {
                assert!(OpenOptions::new().write(true).open(&first).is_err());
                assert!(OpenOptions::new().read(true).open(&first).is_ok());
            }
            calls.get() >= 9
        };
        assert_eq!(
            prepare_specimen_wav(sample, &config, &mapping, &path, &stop)
                .unwrap_err()
                .code,
            "CANCELLED"
        );
        assert_eq!(fs::read_dir(&f.export).unwrap().count(), 0);
        let changed = f.pcm("OK/sub/a_ch4.wav", 1, 9_000, &[0]);
        assert_eq!(second, changed);
        assert!(
            prepare_specimen_wav(sample, &config, &mapping, &path, &|| false)
                .unwrap_err()
                .message
                .contains("sample rate")
        );
        fs::remove_file(&first).unwrap();
        fs::remove_file(second).unwrap();
        fs::remove_dir(first.parent().unwrap()).unwrap();
        junction(first.parent().unwrap(), &f.export);
        assert!(prepare_specimen_wav(sample, &config, &mapping, &path, &|| false).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn score_first_verdict_matches_every_outcome_and_never_falls_back_on_invalid_score() {
        use Label::{Ng, NotLabel, Ok};
        use Outcome::*;
        for (status, score, raw, prediction) in [
            (
                SampleStatus::Pending,
                Some(0.8),
                Some(true),
                Prediction::Pending,
            ),
            (
                SampleStatus::Failed,
                Some(0.8),
                Some(true),
                Prediction::Failed,
            ),
            (SampleStatus::Ok, Some(0.65), Some(false), Prediction::Ok),
            (SampleStatus::Ok, Some(0.0), Some(true), Prediction::Ng),
            (SampleStatus::Ok, Some(1.0), None, Prediction::Ok),
            (SampleStatus::Ok, None, Some(false), Prediction::Ng),
            (SampleStatus::Ok, None, Some(true), Prediction::Ok),
            (SampleStatus::Ok, None, None, Prediction::Failed),
        ] {
            assert_eq!(predict_sample(status, score, raw, 0.65), prediction);
        }
        for score in [-0.01, 1.01, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                predict_sample(SampleStatus::Ok, Some(score), Some(true), 0.65),
                Prediction::Failed
            );
        }
        for (label, verdict, outcome, wire) in [
            (Ng, Prediction::Ok, NgToOk, "NG_to_OK"),
            (Ok, Prediction::Ng, OkToNg, "OK_to_NG"),
            (Ok, Prediction::Ok, TpOk, "TP_OK"),
            (Ng, Prediction::Ng, TnNg, "TN_NG"),
            (NotLabel, Prediction::Ng, NotLabelAsNg, "NOTLABEL_as_NG"),
            (NotLabel, Prediction::Ok, NotLabelAsOk, "NOTLABEL_as_OK"),
            (Ng, Prediction::Pending, Pending, "PENDING"),
            (Ng, Prediction::Failed, Failed, "FAILED"),
        ] {
            let classified = classify_outcome(label, verdict);
            assert_eq!(classified, outcome);
            assert_eq!(serde_json::to_value(classified).unwrap(), json!(wire));
        }
    }

    #[test]
    fn stft_matches_hann_reference_across_chunk_boundary_and_selects_wav_column() {
        let f = Fixture::new();
        let samples: Vec<i16> = (0..5_888)
            .map(|i| ((i as f64 * std::f64::consts::TAU / 32.0).sin() * 16000.0) as i16)
            .collect();
        let interleaved: Vec<i16> = samples.iter().flat_map(|&s| [0, s]).collect();
        f.pcm("OK/tone.wav", 2, 4096, &interleaved);
        let scan = f.scan(false);
        let actual = compute_sample_stft(&scan.samples[0], 1, &|| false).unwrap();
        let mono: Vec<_> = samples.iter().map(|&s| f64::from(s) / 32768.0).collect();
        let expected = DspEngine::new().stft(&mono, 4096.0, 1024, 0.75).unwrap();
        assert_eq!(actual.times, expected.times);
        assert_eq!(actual.frequencies.len(), 96);
        assert_eq!(actual.sample_rate_hz, 4096);
        assert_eq!(actual.duration_sec, 5_888.0 / 4096.0);
        let mut pooled = vec![vec![f64::NEG_INFINITY; expected.times.len()]; 96];
        for (bin, row) in expected.levels_db.iter().enumerate() {
            for (t, &db) in row.iter().enumerate() {
                let cell = &mut pooled[bin * 96 / expected.frequencies.len()][t];
                *cell = cell.max(db);
            }
        }
        for (row, reference) in actual.levels_db.iter().zip(pooled) {
            for (&db, expected) in row.iter().zip(reference) {
                assert!((f64::from(db) - expected).abs() < 0.051);
            }
        }
        assert_eq!(
            compute_sample_stft(&scan.samples[0], 2, &|| false)
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
    }

    #[test]
    fn stft_bounds_working_buffers_and_payload_for_long_audio_and_honors_budget_and_cancel() {
        let f = Fixture::new();
        f.silence("OK/short.wav", 2, 8_000, 1_024);
        f.silence("OK/wide.wav", 256, 8_000, 2_048);
        f.silence("OK/long.wav", 2, 8_000, 1_440_000);
        f.silence("OK/huge.wav", 1, 192_000, MAX_STFT_FRAMES as u32 + 1);
        let scan = f.scan(false);
        let sample = |name| {
            scan.samples
                .iter()
                .find(|sample| sample.name == name)
                .unwrap()
        };
        let (short, short_peak) =
            measure_peak(|| compute_sample_stft(sample("short.wav"), 1, &|| false).unwrap());
        let (long, long_peak) =
            measure_peak(|| compute_sample_stft(sample("long.wav"), 1, &|| false).unwrap());
        let (wide, wide_peak) =
            measure_peak(|| compute_sample_stft(sample("wide.wav"), 255, &|| false).unwrap());
        assert!(
            long_peak <= short_peak + 96 * 180 * 4 + 128 * 1024,
            "short={short_peak}, long={long_peak}"
        );
        assert!(long_peak < 2 * 1024 * 1024 && wide_peak < 2 * 1024 * 1024);
        for stft in [&short, &long, &wide] {
            assert!(stft.times.len() <= 180 && stft.levels_db.len() <= 96);
            assert!(stft
                .levels_db
                .iter()
                .all(|row| row.len() == stft.times.len()));
            assert!(serde_json::to_vec(stft).unwrap().len() < 300 * 1024);
        }
        assert_eq!(long.times.len(), 180);
        assert_eq!(
            compute_sample_stft(sample("huge.wav"), 0, &|| false)
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        let calls = Cell::new(0);
        assert_eq!(
            compute_sample_stft(sample("long.wav"), 0, &|| {
                calls.set(calls.get() + 1);
                calls.get() > 2
            })
            .unwrap_err()
            .code,
            "CANCELLED"
        );
    }

    fn export_options(f: &Fixture) -> ExportOptions<'_> {
        ExportOptions {
            dataset_dir: &f.dataset,
            export_dir: &f.export,
            selection: ExportSelection::Categories(&[
                Outcome::NgToOk,
                Outcome::OkToNg,
                Outcome::NotLabelAsNg,
                Outcome::Failed,
            ]),
            threshold: 0.65,
            mode: ExportMode::RawAllChannels,
            summary_csv: true,
        }
    }

    #[test]
    fn export_raw_categorizes_score_first_continues_per_file_and_never_overwrites() {
        let f = Fixture::new();
        let copy = f.pcm("NG/motor_CH2.wav", 1, 8_000, &[2]);
        let missing = f.pcm("NG/motor_CH4.wav", 1, 8_000, &[4]);
        f.pcm("OK/rejected.wav", 1, 8_000, &[3]);
        f.pcm("NG/pending.wav", 1, 8_000, &[4]);
        f.pcm("OK/failed.wav", 1, 8_000, &[5]);
        f.pcm("NOTLABEL/unknown.wav", 1, 8_000, &[6]);
        let original = fs::read(&copy).unwrap();
        let scan = f.scan(false);
        fs::remove_file(&missing).unwrap();
        let category = f.export.join("NG_to_OK");
        fs::create_dir(&category).unwrap();
        fs::write(category.join("motor_CH2.wav"), "existing").unwrap();
        let rows: Vec<_> = scan
            .samples
            .iter()
            .map(|sample| ExportSample {
                sample,
                mapping: &EMPTY_MAPPING,
                status: match sample.name.as_str() {
                    "pending.wav" => SampleStatus::Pending,
                    "failed.wav" => SampleStatus::Failed,
                    _ => SampleStatus::Ok,
                },
                score: Some(if sample.name == "motor" { 0.65 } else { 0.3 }),
                raw_passed: Some(false),
            })
            .collect();
        let report = export_error_audio(&export_options(&f), &rows, &|| false).unwrap();
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].path, missing);
        assert_eq!(report.copied_files, 4);
        assert_eq!(report.exported_samples, 4);
        assert_eq!(
            report.category_counts,
            BTreeMap::from([
                (Outcome::NgToOk, 1),
                (Outcome::OkToNg, 1),
                (Outcome::NotLabelAsNg, 1),
                (Outcome::Failed, 1)
            ])
        );
        assert_eq!(
            fs::read(category.join("motor_CH2.wav")).unwrap(),
            b"existing"
        );
        assert_eq!(
            fs::read(category.join("motor_CH2__2.wav")).unwrap(),
            original
        );
        assert_eq!(fs::read(copy).unwrap(), original);
        assert!(!category.join("pending.wav").exists());
        assert!(f.export.join("OK_to_NG/rejected.wav").is_file());
        assert!(f.export.join("FAILED/failed.wav").is_file());
        assert!(f.export.join("NOTLABEL_as_NG/unknown.wav").is_file());
        let summary = fs::read_to_string(report.summary_csv_path.unwrap()).unwrap();
        assert!(summary.starts_with('\u{feff}'));
        assert!(summary.contains("motor_CH2__2.wav") && summary.contains("0.65"));
        assert!(!summary.contains("pending.wav"));
    }

    #[test]
    fn export_sample_ids_copies_all_outcomes_in_row_order_in_both_modes() {
        for mode in [ExportMode::RawAllChannels, ExportMode::AiSelectedOnly] {
            let f = Fixture::new();
            f.pcm("NG/a.wav", 1, 8_000, &[1]);
            f.pcm("OK/b.wav", 1, 8_000, &[2]);
            f.pcm("OK/c.wav", 1, 8_000, &[3]);
            f.pcm("NOTLABEL/d.wav", 1, 8_000, &[4]);
            f.pcm("NOTLABEL/e.wav", 1, 8_000, &[5]);
            let stereo = f.pcm("OK/f.wav", 2, 8_000, &[6, 7]);
            f.pcm("NG/g_CH1.wav", 1, 8_000, &[8]);
            f.pcm("NG/g_CH2.wav", 1, 8_000, &[9]);
            f.pcm("NG/h.wav", 1, 8_000, &[10]);
            f.pcm("OK/unselected.wav", 1, 8_000, &[11]);
            let expected = BTreeMap::from([
                (
                    "a.wav",
                    (Outcome::NgToOk, "NG_to_OK/a.wav", SampleStatus::Ok, 0.9),
                ),
                (
                    "b.wav",
                    (Outcome::OkToNg, "OK_to_NG/b.wav", SampleStatus::Ok, 0.1),
                ),
                (
                    "c.wav",
                    (Outcome::Failed, "FAILED/c.wav", SampleStatus::Failed, 0.9),
                ),
                (
                    "d.wav",
                    (
                        Outcome::NotLabelAsNg,
                        "NOTLABEL_as_NG/d.wav",
                        SampleStatus::Ok,
                        0.1,
                    ),
                ),
                (
                    "e.wav",
                    (
                        Outcome::NotLabelAsOk,
                        "NOTLABEL_as_OK/e.wav",
                        SampleStatus::Ok,
                        0.9,
                    ),
                ),
                (
                    "f.wav",
                    (Outcome::TpOk, "TP_OK/f__2.wav", SampleStatus::Ok, 0.9),
                ),
                (
                    "g",
                    (Outcome::TnNg, "TN_NG/g_CH1.wav", SampleStatus::Ok, 0.1),
                ),
                (
                    "h.wav",
                    (
                        Outcome::Pending,
                        "PENDING/h.wav",
                        SampleStatus::Pending,
                        0.9,
                    ),
                ),
            ]);
            let scan = f.scan(false);
            let mappings: Vec<_> = scan
                .samples
                .iter()
                .map(|s| resolve_channel_mapping(s, &config(&[0]), true))
                .collect();
            let rows: Vec<_> = scan
                .samples
                .iter()
                .zip(&mappings)
                .rev()
                .map(|(sample, mapping)| {
                    let (status, score) = expected
                        .get(sample.name.as_str())
                        .map_or((SampleStatus::Ok, 0.9), |&(_, _, status, score)| {
                            (status, score)
                        });
                    ExportSample {
                        sample,
                        mapping,
                        status,
                        score: Some(score),
                        raw_passed: None,
                    }
                })
                .collect();
            let selected = rows
                .iter()
                .filter(|row| expected.contains_key(row.sample.name.as_str()))
                .collect::<Vec<_>>();
            let mut ids: Vec<_> = selected
                .iter()
                .rev()
                .map(|row| row.sample.sample_id)
                .collect();
            ids.rotate_right(1);
            ids.push(ids[0]);
            let collision = f.export.join("TP_OK/f.wav");
            fs::create_dir(collision.parent().unwrap()).unwrap();
            fs::write(&collision, "existing").unwrap();
            let options = ExportOptions {
                mode,
                selection: ExportSelection::SampleIds(&ids),
                ..export_options(&f)
            };
            let report = export_error_audio(&options, &rows, &|| false).unwrap();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(report.exported_samples, 8);
            let raw = mode == ExportMode::RawAllChannels;
            assert_eq!(report.copied_files, if raw { 9 } else { 8 });
            assert_eq!(
                report.category_counts,
                expected
                    .values()
                    .map(|&(outcome, ..)| (outcome, 1))
                    .collect()
            );

            let csv = f.export.join("summary.csv");
            assert_eq!(report.summary_csv_path.as_ref(), Some(&csv));
            let text = fs::read_to_string(csv).unwrap();
            let mut lines = text.lines();
            assert_eq!(
                lines.next().unwrap(),
                "\u{feff}sample_id,true_label,score,threshold,outcome,source_path,export_path"
            );
            let mut expected_wavs = BTreeSet::from([collision.clone()]);
            for row in selected {
                let (_, relative, _, score) = expected[row.sample.name.as_str()];
                let mut paths = vec![relative];
                if raw && row.sample.name == "g" {
                    paths.push("TN_NG/g_CH2.wav");
                }
                for (source, dest) in row.sample.files.iter().zip(paths) {
                    let (folder, name) = dest.split_once('/').unwrap();
                    let relative = Path::new(folder).join(name);
                    let output = f.export.join(&relative);
                    assert_eq!(
                        lines.next().unwrap(),
                        format!(
                            "{},{},{score},0.65,{folder},\"{}\",\"{}\"",
                            row.sample.sample_id,
                            row.sample.true_label.as_str(),
                            source.display(),
                            relative.display()
                        )
                    );
                    if !raw && *source == stereo {
                        let mut wave = WavStream::open(File::open(&output).unwrap()).unwrap();
                        assert_eq!(wave.info().channels, 1);
                        let mut frame = [0.0];
                        assert_eq!(wave.read_frames(&mut frame).unwrap(), 1);
                        assert_eq!(frame[0], 6.0 / 32768.0);
                    } else {
                        assert_eq!(fs::read(&output).unwrap(), fs::read(source).unwrap());
                    }
                    expected_wavs.insert(output);
                }
            }
            assert!(lines.next().is_none());
            assert_eq!(fs::read(collision).unwrap(), b"existing");
            let actual_wavs: BTreeSet<_> = fs::read_dir(&f.export)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|path| path.is_dir())
                .flat_map(|dir| fs::read_dir(dir).unwrap())
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(actual_wavs, expected_wavs);
        }
    }

    #[test]
    fn export_sample_ids_reject_empty_and_unknown_ids_without_writing() {
        let f = Fixture::new();
        f.pcm("OK/a.wav", 1, 8_000, &[1]);
        let scan = f.scan(false);
        let rows = [ExportSample {
            sample: &scan.samples[0],
            mapping: &EMPTY_MAPPING,
            status: SampleStatus::Ok,
            score: Some(0.9),
            raw_passed: None,
        }];
        for ids in [&[][..], &[1, 0], &[1, 2]] {
            let options = ExportOptions {
                selection: ExportSelection::SampleIds(ids),
                ..export_options(&f)
            };
            let error = export_error_audio(&options, &rows, &|| false).unwrap_err();
            assert_eq!(error.code, "INVALID_ARGUMENT");
            assert_eq!(error.message, "选择的导出样本编号无效");
        }
        let options = ExportOptions {
            selection: ExportSelection::Categories(&[]),
            ..export_options(&f)
        };
        assert_eq!(
            export_error_audio(&options, &rows, &|| false)
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(fs::read_dir(&f.export).unwrap().count(), 0);
    }

    #[test]
    fn export_sample_ids_reject_overlap_and_reparse_destinations_including_tp_ok() {
        let f = Fixture::new();
        let original = f.pcm("OK/a.wav", 1, 8_000, &[1]);
        let scan = f.scan(false);
        let rows = [ExportSample {
            sample: &scan.samples[0],
            mapping: &EMPTY_MAPPING,
            status: SampleStatus::Ok,
            score: Some(0.9),
            raw_passed: None,
        }];
        let alias = f.root.path().join("alias");
        junction(&alias, &f.export);
        junction(&f.export.join("TP_OK"), original.parent().unwrap());
        for export_dir in [original.parent().unwrap(), f.root.path(), &alias, &f.export] {
            let options = ExportOptions {
                export_dir,
                selection: ExportSelection::SampleIds(&[1]),
                ..export_options(&f)
            };
            assert_eq!(
                export_error_audio(&options, &rows, &|| false)
                    .unwrap_err()
                    .code,
                "EXPORT_DIR_CONFLICT"
            );
        }
        assert_eq!(fs::read_dir(original.parent().unwrap()).unwrap().count(), 1);
        assert!(!f.export.join("summary.csv").exists());
    }

    static EMPTY_MAPPING: ChannelMapping = ChannelMapping {
        strategy: MappingStrategy::MatchedCh,
        mapped_channels: Vec::new(),
    };

    #[test]
    fn export_selected_copies_split_files_and_extracts_multi_without_collisions() {
        let f = Fixture::new();
        let ch2 = f.pcm("NG/pair_ch2.wav", 1, 8_000, &[7, 8]);
        f.pcm("NG/pair_ch4.wav", 1, 8_000, &[9, 10]);
        let stereo = f.pcm("NG/stereo.wav", 2, 8_000, &[3, 4, 5, 6]);
        let stereo_original = fs::read(&stereo).unwrap();
        let scan = f.scan(false);
        let mappings: Vec<_> = scan
            .samples
            .iter()
            .map(|s| resolve_channel_mapping(s, &config(&[1, 3]), true))
            .collect();
        let rows: Vec<_> = scan
            .samples
            .iter()
            .zip(&mappings)
            .map(|(sample, mapping)| ExportSample {
                sample,
                mapping,
                status: SampleStatus::Ok,
                score: Some(0.8),
                raw_passed: None,
            })
            .collect();
        let category = f.export.join("NG_to_OK");
        fs::create_dir(&category).unwrap();
        fs::write(category.join("stereo.wav"), "existing").unwrap();
        let options = ExportOptions {
            mode: ExportMode::AiSelectedOnly,
            summary_csv: false,
            ..export_options(&f)
        };
        let checked_staging = Cell::new(false);
        let report = export_error_audio(&options, &rows, &|| {
            if let Some(temp) = fs::read_dir(&category)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| has_extension(path, "part"))
            {
                assert!(OpenOptions::new().write(true).open(&temp).is_err());
                assert!(fs::rename(&temp, category.join("replacement.part")).is_err());
                for dir in [&f.export, &category] {
                    assert!(OpenOptions::new()
                        .write(true)
                        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                        .open(dir)
                        .is_err());
                }
                checked_staging.set(true);
            }
            false
        })
        .unwrap();
        assert!(checked_staging.get());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.copied_files, 2);
        assert!(report.summary_csv_path.is_none());
        assert_eq!(
            fs::read(category.join("pair_ch2.wav")).unwrap(),
            fs::read(ch2).unwrap()
        );
        assert!(!category.join("pair_ch4.wav").exists());
        let mut wave =
            WavStream::open(File::open(category.join("stereo__2.wav")).unwrap()).unwrap();
        assert_eq!(wave.info().channels, 1);
        let mut output = [0.0; 2];
        assert_eq!(wave.read_frames(&mut output).unwrap(), 2);
        assert_eq!(output.map(|x| (x * 32768.0) as i16), [4, 6]);
        assert_eq!(fs::read(category.join("stereo.wav")).unwrap(), b"existing");
        assert_eq!(fs::read(stereo).unwrap(), stereo_original);
        assert_eq!(fs::read_dir(category).unwrap().count(), 3);
    }

    #[test]
    fn export_rejects_canonical_overlap_reparse_destinations_and_reparsed_source_parents() {
        let f = Fixture::new();
        let original = f.pcm("NG/sub/sample.wav", 1, 8_000, &[1]);
        let scan = f.scan(false);
        let row = ExportSample {
            sample: &scan.samples[0],
            mapping: &EMPTY_MAPPING,
            status: SampleStatus::Ok,
            score: Some(0.9),
            raw_passed: None,
        };
        let rows = [row];
        for export_dir in [
            &f.dataset,
            &f.root.path().join("dataset"),
            &f.dataset.join("NG"),
            &f.root.path().to_owned(),
        ] {
            let options = ExportOptions {
                export_dir,
                ..export_options(&f)
            };
            assert_eq!(
                export_error_audio(&options, &rows, &|| false)
                    .unwrap_err()
                    .code,
                "EXPORT_DIR_CONFLICT"
            );
        }
        let alias = f.root.path().join("alias");
        junction(&alias, &f.export);
        let options = ExportOptions {
            export_dir: &alias,
            ..export_options(&f)
        };
        assert_eq!(
            export_error_audio(&options, &rows, &|| false)
                .unwrap_err()
                .code,
            "EXPORT_DIR_CONFLICT"
        );
        let category = f.export.join("NG_to_OK");
        junction(&category, original.parent().unwrap());
        let options = export_options(&f);
        assert_eq!(
            export_error_audio(&options, &rows, &|| false)
                .unwrap_err()
                .code,
            "EXPORT_DIR_CONFLICT"
        );
        assert_eq!(fs::read_dir(original.parent().unwrap()).unwrap().count(), 1);
        fs::remove_dir(category).unwrap();
        let replacement = f.export.join("replacement");
        fs::rename(original.parent().unwrap(), &replacement).unwrap();
        junction(original.parent().unwrap(), &replacement);
        let report = export_error_audio(&options, &rows, &|| false).unwrap();
        assert_eq!(report.copied_files, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(!f.export.join("NG_to_OK/sample.wav").exists());
    }

    #[test]
    fn summary_csv_path_fields_escape_both_formulas_and_embedded_quotes() {
        for (value, expected) in [
            ("  ＝cmd.wav", "\"'  ＝cmd.wav\""),
            ("\tdata.wav", "\"'\tdata.wav\""),
            ("\u{200b}@sum.wav", "\"'\u{200b}@sum.wav\""),
            ("\u{feff}+1.wav", "\"'\u{feff}+1.wav\""),
            ("=a,\"b\".wav", "\"'=a,\"\"b\"\".wav\""),
            (r"OK_to_NG\=cmd.wav", r#""OK_to_NG\=cmd.wav""#),
        ] {
            assert_eq!(quoted_field(&Path::new(value).to_string_lossy()), expected);
        }
    }

    #[test]
    fn csv_rejects_dataset_directory_itself_and_a_reparse_leaf() {
        let f = Fixture::new();
        let dataset = f.root.path().join("Audio dataset.csv");
        fs::rename(&f.dataset, &dataset).unwrap();
        let alias = f.export.join("Alias.csv");
        junction(&alias, &dataset);
        for target in [&dataset, &alias] {
            let error = write_csv_atomic(&dataset, target, "never", &|| false).unwrap_err();
            assert_eq!(
                error.code,
                "EXPORT_DIR_CONFLICT",
                "{}: {error:?}",
                target.display()
            );
        }
        assert_eq!(fs::read_dir(dataset).unwrap().count(), 0);
    }

    #[test]
    fn csv_is_atomic_bom_encoded_and_validates_extension_ancestry_and_existing_files() {
        let f = Fixture::new();
        let wav = f.pcm("OK/source.wav", 1, 8_000, &[7]);
        let before = fs::read(&wav).unwrap();
        assert_eq!(
            write_csv_atomic(&f.dataset, &wav, "never", &|| false)
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        let inside = f.dataset.join("OK/detail.csv");
        assert_eq!(
            write_csv_atomic(&f.dataset, &inside, "never", &|| false)
                .unwrap_err()
                .code,
            "EXPORT_DIR_CONFLICT"
        );
        let join = f.root.path().join("alt");
        junction(&join, &f.dataset);
        assert_eq!(
            write_csv_atomic(&f.dataset, &join.join("OK/detail.csv"), "never", &|| false)
                .unwrap_err()
                .code,
            "EXPORT_DIR_CONFLICT"
        );
        assert!(!inside.exists());
        assert_eq!(fs::read(wav).unwrap(), before);
        let destination = f.export.join("详情.CSV");
        assert_eq!(
            write_csv_atomic(&f.dataset, &destination, "never", &|| true)
                .unwrap_err()
                .code,
            "CANCELLED"
        );
        assert_eq!(fs::read_dir(&f.export).unwrap().count(), 0);
        let content = "真实标签,试算阈值\r\nOK,0.65\r\n";
        write_csv_atomic(&f.dataset, &destination, content, &|| false).unwrap();
        assert_eq!(
            fs::read_to_string(&destination).unwrap(),
            format!("\u{feff}{content}")
        );
        assert!(write_csv_atomic(&f.dataset, &destination, "never", &|| false).is_err());
        assert_eq!(fs::read_dir(&f.export).unwrap().count(), 1);
        assert_eq!(
            fs::read_to_string(destination).unwrap(),
            format!("\u{feff}{content}")
        );
    }
}
