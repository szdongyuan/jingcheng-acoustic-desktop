//! Durable diagnostic bytes for volatile develop capture failures.
//!
//! Different magic from the append journal, raw recovery batches and live
//! archives. Even a fully verified file cannot grant replay or attachment
//! authority. A caller owns the original allocations until persistence is
//! acknowledged, and retains them on any error.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use jingchen_backend::{
    anchored_wav::{AnchorErrorKind, AnchoredDirectory, AnchoredRecovery},
    capture_registry::generate_wav_name,
    develop_capture_audio::ProjectedChunk,
    develop_resident_input::{PacketCustody, ResidentUnprocessedTail},
    recovery_spool::{
        MAX_DIAGNOSTIC_PROJECTED_SAMPLES, MAX_RAW_BATCH_BLOCKS, MAX_RAW_BATCH_METADATA_BYTES,
        MAX_RAW_BATCH_SAMPLES,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 8] = b"JCDVOL01";
const END_MAGIC: &[u8; 8] = b"JCVEND01";
const HEADER_BYTES: u64 = 20;
const FOOTER_BYTES: u64 = 40;
const MAX_NAME_ATTEMPTS: usize = 8;

type EvidenceError = (&'static str, String);
type Result<T> = std::result::Result<T, EvidenceError>;

/// The capture owner supplies these observations. A missing frame origin or
/// generation remains absent. Durability and the target are WAV-relative;
/// sample block positions are source-absolute.
pub(crate) struct VolatileRunInput<'a> {
    pub(crate) run_id: &'a str,
    pub(crate) sample_rate: u32,
    pub(crate) source_channels: u16,
    pub(crate) physical_columns: &'a [u16],
    pub(crate) source_generation: Option<u64>,
    pub(crate) window_start: Option<u64>,
    pub(crate) target_frames: u64,
    pub(crate) durable_frames: u64,
    pub(crate) wav_path: Option<&'a Path>,
    pub(crate) projected: &'a [ProjectedChunk],
    pub(crate) raw_tail: Option<&'a ResidentUnprocessedTail>,
}

#[derive(Debug)]
pub(crate) struct PersistedVolatileRecovery {
    pub(crate) path: PathBuf,
    /// SHA-256 over container header, serialized metadata and the PCM bytes,
    /// excluding the independently checked footer.
    pub(crate) content_sha256: [u8; 32],
    pub(crate) projected_blocks: usize,
    pub(crate) raw_packets: usize,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceMetadata {
    version: u32,
    diagnostic_only: bool,
    run_id: String,
    sample_rate: u32,
    source_channels: u16,
    projected_physical_columns: Vec<u16>,
    declared_source_generation: Option<u64>,
    window_start_frame: Option<u64>,
    target_wav_frames: u64,
    durable_wav_frames: u64,
    original_wav: Option<PathBuf>,
    projected: Vec<ProjectedObservation>,
    raw_tail: Option<TailObservation>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectedObservation {
    source_generation: u64,
    absolute_start_frame: u64,
    sample_count: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TailObservation {
    source_generation: u64,
    accepted_through: u64,
    processed_through: u64,
    packets: Vec<PacketObservation>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PacketObservation {
    absolute_start_frame: u64,
    sample_count: u64,
    custody: ObservedCustody,
    callback_seconds_bits: u64,
    capture_delay_seconds_bits: Option<u64>,
    capture_clock_verified: bool,
    input_overflow: bool,
    wasapi_qpc: Option<QpcObservation>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct QpcObservation {
    capture_nanos: String,
    callback_nanos: String,
    validity: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ObservedCustody {
    BeforeHandoff,
    LiveHandoffCommitted,
    HandoffUncertain,
}

impl From<PacketCustody> for ObservedCustody {
    fn from(custody: PacketCustody) -> Self {
        match custody {
            PacketCustody::BeforeHandoff => Self::BeforeHandoff,
            PacketCustody::LiveHandoffCommitted => Self::LiveHandoffCommitted,
            PacketCustody::HandoffUncertain => Self::HandoffUncertain,
        }
    }
}

impl EvidenceMetadata {
    fn from_input(input: &VolatileRunInput<'_>) -> Result<Self> {
        if !crate::develop_run_judgment::develop_run_id(input.run_id)
            || input.projected.len() > MAX_RAW_BATCH_BLOCKS
            || input
                .raw_tail
                .is_some_and(|tail| tail.len() > MAX_RAW_BATCH_BLOCKS)
        {
            return Err(invalid("录音保全编号或内存块数无效"));
        }
        let projected = input
            .projected
            .iter()
            .map(|block| ProjectedObservation {
                source_generation: block.source_generation,
                absolute_start_frame: block.first_source_frame,
                sample_count: block.samples.len() as u64,
            })
            .collect();
        let raw_tail = input
            .raw_tail
            .map(|tail| -> Result<TailObservation> {
                let packets = (0..tail.len())
                    .map(|index| {
                        let (chunk, custody) = tail
                            .packet(index)
                            .ok_or_else(|| invalid("保全期间原始数据包清单发生变化"))?;
                        let audio = chunk.as_audio_block();
                        let wasapi_qpc = chunk.wasapi_qpc_diagnostic().map(|qpc| QpcObservation {
                            capture_nanos: qpc.capture_nanos.to_string(),
                            callback_nanos: qpc.callback_nanos.to_string(),
                            validity: format!("{:?}", qpc.validity),
                        });
                        Ok(PacketObservation {
                            absolute_start_frame: audio.sample_start,
                            sample_count: audio.data.len() as u64,
                            custody: custody.into(),
                            callback_seconds_bits: audio.callback_monotonic_seconds.to_bits(),
                            capture_delay_seconds_bits: audio
                                .capture_delay_seconds
                                .map(f64::to_bits),
                            capture_clock_verified: audio.capture_clock_verified,
                            input_overflow: audio.input_overflow,
                            wasapi_qpc,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(TailObservation {
                    source_generation: tail.generation(),
                    accepted_through: tail.accepted_through(),
                    processed_through: tail.processed_through(),
                    packets,
                })
            })
            .transpose()?;
        Ok(Self {
            version: 1,
            diagnostic_only: true,
            run_id: input.run_id.into(),
            sample_rate: input.sample_rate,
            source_channels: input.source_channels,
            projected_physical_columns: input.physical_columns.to_vec(),
            declared_source_generation: input.source_generation,
            window_start_frame: input.window_start,
            target_wav_frames: input.target_frames,
            durable_wav_frames: input.durable_frames,
            original_wav: input.wav_path.map(Path::to_path_buf),
            projected,
            raw_tail,
        })
    }

    fn sample_count(&self) -> io::Result<u64> {
        if self.version != 1
            || !self.diagnostic_only
            || !crate::develop_run_judgment::develop_run_id(&self.run_id)
            || self.sample_rate == 0
            || self.source_channels == 0
            || self.projected_physical_columns.len() > usize::from(u16::MAX)
            || self.projected.len() > MAX_RAW_BATCH_BLOCKS
            || self.raw_count() > MAX_RAW_BATCH_BLOCKS
        {
            return Err(invalid_container("invalid volatile recording metadata"));
        }
        let projected = bounded_samples(
            self.projected.iter().map(|block| block.sample_count),
            MAX_DIAGNOSTIC_PROJECTED_SAMPLES,
        )?;
        let raw = bounded_samples(
            self.raw_tail
                .iter()
                .flat_map(|tail| tail.packets.iter().map(|packet| packet.sample_count)),
            MAX_RAW_BATCH_SAMPLES,
        )?;
        // Do not infer coverage from declarations. In particular retain gaps,
        // duplicated ranges, inconsistent positions and exact NaN encodings.
        Ok(projected + raw)
    }

    fn raw_count(&self) -> usize {
        self.raw_tail.as_ref().map_or(0, |tail| tail.packets.len())
    }
}

fn bounded_samples(counts: impl Iterator<Item = u64>, max: u64) -> io::Result<u64> {
    counts.into_iter().try_fold(0_u64, |total, count| {
        total
            .checked_add(count)
            .filter(|total| *total <= max)
            .ok_or_else(|| invalid_container("volatile recording exceeds its storage bound"))
    })
}

/// Preserve one run's observed memory without moving it. The caller may
/// release those particular allocations after receiving a verified receipt.
/// This is diagnostic custody, independently of any WAV, JCR or SQLite row.
pub(crate) fn persist(
    data_dir: &Path,
    input: &VolatileRunInput<'_>,
) -> Result<Option<PersistedVolatileRecovery>> {
    if input.projected.is_empty() && input.raw_tail.is_none_or(ResidentUnprocessedTail::is_empty) {
        return Ok(None);
    }
    let metadata = EvidenceMetadata::from_input(input)?;
    let sample_count = metadata.sample_count().map_err(verification_error)?;
    let encoded = serde_json::to_vec(&metadata).map_err(verification_error)?;
    if encoded.len() > MAX_RAW_BATCH_METADATA_BYTES {
        return Err(invalid("录音保全记录超过元数据上限"));
    }

    let root = AnchoredDirectory::open(data_dir).map_err(storage_error)?;
    let audio = child_directory(root, data_dir, "run_audio")?;
    let audio_dir = data_dir.join("run_audio");
    let output = child_directory(audio, &audio_dir, "volatile")?;
    let mut file = create_recovery(output, &audio_dir.join("volatile"))?;
    let path = file.resolved_guid_path().to_owned();
    let projected = input
        .projected
        .iter()
        .map(|chunk| Ok(chunk.samples.as_ref()));
    let tail = input.raw_tail.into_iter().flat_map(|tail| {
        (0..tail.len()).map(move |index| {
            tail.packet(index)
                .map(|(packet, _)| packet.as_audio_block().data)
                .ok_or_else(|| invalid_container("original packet is missing"))
        })
    });
    let saved = write_and_verify(
        &mut file,
        &metadata,
        &encoded,
        sample_count,
        projected.chain(tail),
    );
    let content_sha256 = saved.map_err(|error| {
        (
            "VOLATILE_RECOVERY_INCOMPLETE",
            format!(
                "录音内存保全未确认：{error}。原内存仍需保留，候选文件 {}",
                path.display()
            ),
        )
    })?;
    Ok(Some(PersistedVolatileRecovery {
        path,
        content_sha256,
        projected_blocks: metadata.projected.len(),
        raw_packets: metadata.raw_count(),
    }))
}

fn child_directory(
    parent: AnchoredDirectory,
    parent_path: &Path,
    name: &'static str,
) -> Result<AnchoredDirectory> {
    let physical = parent.resolved_guid_directory().join(name);
    match fs::create_dir(&physical) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(storage_error(error)),
    }
    let child = AnchoredDirectory::open(&parent_path.join(name)).map_err(storage_error)?;
    let child_path = child.resolved_guid_directory();
    if child_path.parent() != Some(parent.resolved_guid_directory())
        || !child_path
            .file_name()
            .and_then(|leaf| leaf.to_str())
            .is_some_and(|leaf| leaf.eq_ignore_ascii_case(name))
        || child.identity().volume_guid() != parent.identity().volume_guid()
        || child.identity().volume_serial() != parent.identity().volume_serial()
    {
        return Err(storage_error("录音保全目录与锁定父目录不一致"));
    }
    Ok(child)
}

fn create_recovery(output: AnchoredDirectory, logical_path: &Path) -> Result<AnchoredRecovery> {
    // Leave the caller's anchor pinned across each independent, exclusive
    // creation. Only a definite name collision permits another random leaf.
    for _ in 0..MAX_NAME_ATTEMPTS {
        let name = generate_wav_name().map_err(storage_error)?;
        let name = name.replace(".WAV", ".JCR");
        // Open the logical path; opening a persisted GUID directory cannot
        // issue creates. The second anchor must match the first identity.
        let candidate = AnchoredDirectory::open(logical_path).map_err(storage_error)?;
        if candidate.resolved_guid_directory() != output.resolved_guid_directory() {
            return Err(storage_error("录音保全目录的物理位置已变化"));
        }
        match candidate.create_recovery(&name, output.identity()) {
            Ok(file) => return Ok(file),
            Err(error)
                if error.kind == AnchorErrorKind::AlreadyExists
                    && error.possible_file.is_none() => {}
            Err(error) => {
                let detail = match &error.possible_file {
                    Some(file) => format!("{error}。候选文件 {}", file.display()),
                    None => error.to_string(),
                };
                return Err(storage_error(detail));
            }
        }
    }
    Err(storage_error("未能分配独占的录音保全文件名"))
}

trait EvidenceFile: Read + Seek + Write {
    fn sync_evidence(&self) -> io::Result<()>;
}

impl EvidenceFile for AnchoredRecovery {
    fn sync_evidence(&self) -> io::Result<()> {
        self.sync_all()
    }
}

fn write_and_verify<'a>(
    file: &mut impl EvidenceFile,
    metadata: &EvidenceMetadata,
    encoded: &[u8],
    sample_count: u64,
    fragments: impl IntoIterator<Item = io::Result<&'a [f32]>>,
) -> io::Result<[u8; 32]> {
    if file.seek(SeekFrom::End(0))? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "evidence file is not empty",
        ));
    }
    let mut digest = Sha256::new();
    let metadata_len = u32::try_from(encoded.len()).map_err(invalid_io)?;
    write_hashed(file, &mut digest, MAGIC)?;
    write_hashed(file, &mut digest, &metadata_len.to_le_bytes())?;
    write_hashed(file, &mut digest, &sample_count.to_le_bytes())?;
    write_hashed(file, &mut digest, encoded)?;

    let mut buffer = [0_u8; 64 * 1024];
    let mut fragments = fragments.into_iter();
    let counts = metadata
        .projected
        .iter()
        .map(|block| block.sample_count)
        .chain(
            metadata
                .raw_tail
                .iter()
                .flat_map(|tail| tail.packets.iter().map(|packet| packet.sample_count)),
        );
    for count in counts {
        let samples = fragments
            .next()
            .ok_or_else(|| invalid_container("volatile PCM block missing"))??;
        if samples.len() as u64 != count {
            return Err(invalid_container(
                "volatile PCM block disagrees with its recorded count",
            ));
        }
        for block in samples.chunks(buffer.len() / 4) {
            for (sample, output) in block.iter().zip(buffer.chunks_exact_mut(4)) {
                output.copy_from_slice(&sample.to_bits().to_le_bytes());
            }
            write_hashed(file, &mut digest, &buffer[..block.len() * 4])?;
        }
    }
    if fragments.next().is_some() {
        return Err(invalid_container(
            "volatile samples differ from their recorded count",
        ));
    }
    let expected: [u8; 32] = digest.finalize().into();
    file.write_all(&expected)?;
    file.write_all(END_MAGIC)?;
    file.flush()?;
    file.sync_evidence()?;
    let (saved, verified_hash) = inspect(file)?;
    if saved != *metadata || verified_hash != expected {
        return Err(invalid_container(
            "volatile recovery readback differs from the original snapshot",
        ));
    }
    Ok(verified_hash)
}

fn inspect(file: &mut (impl Read + Seek)) -> io::Result<(EvidenceMetadata, [u8; 32])> {
    let size = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0_u8; HEADER_BYTES as usize];
    file.read_exact(&mut header)?;
    if &header[..8] != MAGIC {
        return Err(invalid_container("unexpected volatile evidence format"));
    }
    let metadata_len = u32::from_le_bytes(header[8..12].try_into().expect("fixed header")) as usize;
    let samples = u64::from_le_bytes(header[12..20].try_into().expect("fixed header"));
    if metadata_len == 0
        || metadata_len > MAX_RAW_BATCH_METADATA_BYTES
        || samples > MAX_DIAGNOSTIC_PROJECTED_SAMPLES + MAX_RAW_BATCH_SAMPLES
        || size != HEADER_BYTES + metadata_len as u64 + samples * 4 + FOOTER_BYTES
    {
        return Err(invalid_container(
            "volatile evidence length or sample count is invalid",
        ));
    }
    let mut encoded = vec![0_u8; metadata_len];
    file.read_exact(&mut encoded)?;
    let metadata: EvidenceMetadata = serde_json::from_slice(&encoded).map_err(invalid_io)?;
    if metadata.sample_count()? != samples {
        return Err(invalid_container(
            "volatile evidence sample count differs from metadata",
        ));
    }
    let mut digest = Sha256::new();
    digest.update(header);
    digest.update(encoded);
    let mut buffer = [0_u8; 64 * 1024];
    let mut remaining = samples * 4;
    while remaining > 0 {
        let length = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..length])?;
        digest.update(&buffer[..length]);
        remaining -= length as u64;
    }
    let actual: [u8; 32] = digest.finalize().into();
    let mut footer = [0_u8; FOOTER_BYTES as usize];
    file.read_exact(&mut footer)?;
    if footer[..32] != actual || &footer[32..] != END_MAGIC {
        return Err(invalid_container(
            "volatile evidence digest or trailer mismatch",
        ));
    }
    Ok((metadata, actual))
}

fn write_hashed(file: &mut impl Write, digest: &mut Sha256, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    digest.update(bytes);
    Ok(())
}

fn invalid_container(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn invalid_io(error: impl std::fmt::Display) -> io::Error {
    invalid_container(&error.to_string())
}

fn invalid(message: &str) -> EvidenceError {
    ("VOLATILE_RECOVERY_ARGUMENT", message.into())
}

fn verification_error(error: impl std::fmt::Display) -> EvidenceError {
    (
        "VOLATILE_RECOVERY_INVALID",
        format!("录音保全数据无效：{error}"),
    )
}

fn storage_error(error: impl std::fmt::Display) -> EvidenceError {
    (
        "VOLATILE_RECOVERY_STORAGE",
        format!("录音保全存储不可用：{error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, fs::File, io::Cursor, sync::Arc};

    const RUN: &str = "12345678-1234-4321-8234-123456781001";

    fn input(projected: &[ProjectedChunk]) -> VolatileRunInput<'_> {
        VolatileRunInput {
            run_id: RUN,
            sample_rate: 48_000,
            source_channels: 6,
            physical_columns: &[4, 1],
            source_generation: Some(31),
            window_start: Some(8_000),
            target_frames: 9_000,
            durable_frames: 12,
            wav_path: None,
            projected,
            raw_tail: None,
        }
    }

    #[test]
    fn anchored_file_preserves_absolute_order_conflicts_and_exact_sample_bits() {
        let scratch = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(scratch.path()).unwrap();
        let first = [0x8000_0000, 0x7fc0_0123, 0x0000_0000, 0x3f80_0000];
        let second = [0x4000_0000, 0xffc0_0019];
        let projected = [
            ProjectedChunk {
                source_generation: 31,
                first_source_frame: 8_030,
                samples: Arc::from(first.map(f32::from_bits)),
            },
            ProjectedChunk {
                source_generation: 31,
                first_source_frame: 8_000,
                samples: Arc::from(second.map(f32::from_bits)),
            },
        ];
        let original = input(&projected);
        let report = persist(&path, &original).unwrap().unwrap();
        let duplicate = persist(&path, &original).unwrap().unwrap();
        assert_ne!(report.path, duplicate.path);
        assert_eq!(report.content_sha256, duplicate.content_sha256);
        assert_eq!((report.projected_blocks, report.raw_packets), (2, 0));
        assert_eq!(
            report.path.parent().unwrap().file_name().unwrap(),
            "volatile"
        );

        let mut file = File::open(&report.path).unwrap();
        let (metadata, digest) = inspect(&mut file).unwrap();
        assert_eq!(digest, report.content_sha256);
        assert_eq!(metadata.run_id, RUN);
        assert_eq!(metadata.window_start_frame, Some(8_000));
        assert_eq!(metadata.durable_wav_frames, 12);
        assert_eq!(metadata.projected_physical_columns, [4, 1]);
        assert_eq!(metadata.projected[0].absolute_start_frame, 8_030);
        assert_eq!(metadata.projected[1].absolute_start_frame, 8_000);
        assert!(jingchen_backend::recovery_spool::inspect_recovery(&mut file).is_err());

        let bytes = fs::read(&report.path).unwrap();
        let metadata_bytes = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let payload_start = HEADER_BYTES as usize + metadata_bytes;
        let payload: Vec<_> = first
            .into_iter()
            .chain(second)
            .flat_map(u32::to_le_bytes)
            .collect();
        assert_eq!(
            &bytes[payload_start..payload_start + payload.len()],
            payload
        );
        assert_eq!(projected[0].samples[1].to_bits(), 0x7fc0_0123);
    }

    #[derive(Default)]
    struct MemoryFile {
        cursor: Cursor<Vec<u8>>,
        damaged_after_sync: Cell<bool>,
        inject_damage: bool,
    }

    impl Read for MemoryFile {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let count = self.cursor.read(bytes)?;
            if count > 0 && self.damaged_after_sync.replace(false) {
                bytes[0] ^= 1;
            }
            Ok(count)
        }
    }

    impl Seek for MemoryFile {
        fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
            self.cursor.seek(offset)
        }
    }

    impl Write for MemoryFile {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.cursor.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.cursor.flush()
        }
    }

    impl EvidenceFile for MemoryFile {
        fn sync_evidence(&self) -> io::Result<()> {
            self.damaged_after_sync.set(self.inject_damage);
            Ok(())
        }
    }

    #[test]
    fn raw_custody_is_exact_and_readback_failure_issues_no_receipt() {
        let mut metadata = EvidenceMetadata::from_input(&input(&[])).unwrap();
        metadata.raw_tail = Some(TailObservation {
            source_generation: 31,
            accepted_through: 8004,
            processed_through: 8003,
            packets: vec![PacketObservation {
                absolute_start_frame: 8002,
                sample_count: 2,
                custody: PacketCustody::HandoffUncertain.into(),
                callback_seconds_bits: (-0.0_f64).to_bits(),
                capture_delay_seconds_bits: None,
                capture_clock_verified: false,
                input_overflow: false,
                wasapi_qpc: Some(QpcObservation {
                    capture_nanos: u128::MAX.to_string(),
                    callback_nanos: "100".into(),
                    validity: "CaptureAfterCallback".into(),
                }),
            }],
        });
        let encoded = serde_json::to_vec(&metadata).unwrap();
        let samples = [f32::from_bits(0x8000_0000), f32::from_bits(0x7fc0_000b)];
        let mut valid = MemoryFile::default();
        write_and_verify(&mut valid, &metadata, &encoded, 2, [Ok(samples.as_slice())]).unwrap();
        let (decoded, _) = inspect(&mut valid).unwrap();
        assert_eq!(
            decoded.raw_tail.unwrap().packets[0].custody,
            ObservedCustody::HandoffUncertain
        );

        let mut damaged = MemoryFile {
            inject_damage: true,
            ..MemoryFile::default()
        };
        assert!(write_and_verify(
            &mut damaged,
            &metadata,
            &encoded,
            2,
            [Ok(samples.as_slice())]
        )
        .is_err());
        assert_eq!(samples[1].to_bits(), 0x7fc0_000b);
        assert!(!damaged.cursor.get_ref().is_empty());
    }

    #[test]
    fn empty_input_creates_no_directory_and_excess_counts_are_rejected() {
        let scratch = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(scratch.path()).unwrap();
        assert!(persist(&path, &input(&[])).unwrap().is_none());
        assert!(!path.join("run_audio").exists());
        assert!(bounded_samples(
            [MAX_RAW_BATCH_SAMPLES, 1].into_iter(),
            MAX_RAW_BATCH_SAMPLES
        )
        .is_err());
    }
}
