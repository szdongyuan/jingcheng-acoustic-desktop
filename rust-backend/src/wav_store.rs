//! Streaming WAV persistence, isolated from the real-time callback.
//!
//! A capture worker must copy each retained block to a dedicated writer, in
//! order, and handle every error as a failed/incomplete recording. Counters in
//! the capture coordinator describe delivery, not disk durability. Only
//! `WavReport::durable_frames` after a successful sync describes synced audio;
//! a run is complete only after `finish(Complete)` returns `Complete` and the
//! associated metadata transaction has also succeeded. Never call these
//! blocking file operations from an audio callback.
//!
//! WAV's RIFF sizes are 32-bit. This implementation writes IEEE float32 with
//! a `fact` chunk (the same layout as SciPy) or signed PCM16. It selects RF64
//! before recording if the expected size would exceed RIFF. On an error the path remains available for
//! recovery, and finalization makes a best effort to retain full frames and
//! repair/sync the header. A synced file still depends on the filesystem and
//! storage hardware honoring their flush guarantees.

use crate::wav_calibration_metadata::riff_size_for_total_file;
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const RIFF_HEADER_LEN: u64 = 58;
const RF64_DS64_LEN: u64 = 36;
#[cfg(test)]
const RF64_HEADER_LEN: u64 = RIFF_HEADER_LEN + RF64_DS64_LEN;
#[cfg(test)]
const MAX_RIFF_DATA_BYTES: u64 = u32::MAX as u64 - (RIFF_HEADER_LEN - 8);
static NEXT_FILE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum PayloadFormat {
    Float32,
    Pcm16,
}

impl PayloadFormat {
    const fn bytes_per_sample(self) -> u16 {
        match self {
            Self::Float32 => 4,
            Self::Pcm16 => 2,
        }
    }

    const fn riff_header_len(self) -> u64 {
        match self {
            Self::Float32 => RIFF_HEADER_LEN,
            Self::Pcm16 => 44,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavContainer {
    Riff,
    Rf64,
}

impl WavContainer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Riff => "RIFF",
            Self::Rf64 => "RF64",
        }
    }
}

/// `expected_frames` is the target of one session, after warmup removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavSpec {
    pub sample_rate: u32,
    pub channels: u16,
    pub expected_frames: u64,
}

impl WavSpec {
    fn validate(self) -> Result<(), String> {
        self.validate_format(PayloadFormat::Float32)
    }

    fn validate_format(self, format: PayloadFormat) -> Result<(), String> {
        let align = u32::from(self.channels) * u32::from(format.bytes_per_sample());
        if self.channels == 0
            || self.sample_rate == 0
            || self.expected_frames == 0
            || align > u16::MAX as u32
        {
            return Err("invalid channel count, sample rate or expected frame count".into());
        }
        if self.sample_rate.checked_mul(align).is_none() {
            return Err("WAV byte rate exceeds the RIFF limit".into());
        }
        let data = self
            .expected_frames
            .checked_mul(u64::from(align))
            .ok_or_else(|| "recording length exceeds the RF64 limit".to_string())?;
        // The actual seek/file length includes the full header, not merely
        // the RIFF chunk length (which excludes its first eight bytes).
        if data > u64::MAX - format.riff_header_len() - RF64_DS64_LEN {
            return Err("recording length exceeds the RF64 limit".into());
        }
        Ok(())
    }

    fn bytes_per_frame(self, format: PayloadFormat) -> u64 {
        u64::from(self.channels) * u64::from(format.bytes_per_sample())
    }

    fn is_rf64(self, format: PayloadFormat) -> bool {
        // `validate` has already checked this multiplication.
        self.expected_frames * self.bytes_per_frame(format)
            > u64::from(u32::MAX) - (format.riff_header_len() - 8)
    }

    /// Container selected before any samples are written. Invalid specs are
    /// rejected, so callers can safely persist this metadata in a journal.
    pub fn container(self) -> Result<WavContainer, String> {
        self.container_for(PayloadFormat::Float32)
    }

    /// Container of a signed 16-bit PCM recording with this frame specification.
    pub fn pcm16_container(self) -> Result<WavContainer, String> {
        self.container_for(PayloadFormat::Pcm16)
    }

    fn container_for(self, format: PayloadFormat) -> Result<WavContainer, String> {
        self.validate_format(format)?;
        Ok(if self.is_rf64(format) {
            WavContainer::Rf64
        } else {
            WavContainer::Riff
        })
    }

    /// Number of bytes before the first interleaved float32 sample.
    pub fn header_len(self) -> Result<u64, String> {
        self.validate()?;
        Ok(self.encoded_header_len(PayloadFormat::Float32))
    }

    /// Number of bytes before the first interleaved signed 16-bit sample.
    pub fn pcm16_header_len(self) -> Result<u64, String> {
        self.validate_format(PayloadFormat::Pcm16)?;
        Ok(self.encoded_header_len(PayloadFormat::Pcm16))
    }

    /// Header for an independent complete PCM16 file of exactly this geometry.
    pub fn pcm16_finished_header(self) -> Result<Vec<u8>, String> {
        self.validate_format(PayloadFormat::Pcm16)?;
        Ok(header(self, self.expected_frames, PayloadFormat::Pcm16))
    }

    /// Header for a complete IEEE Float32 RIFF file of exactly this geometry.
    pub fn float32_finished_header(self) -> Result<Vec<u8>, String> {
        if self.container()? != WavContainer::Riff {
            return Err("Float32 WAV exceeds RIFF capacity".into());
        }
        Ok(header(self, self.expected_frames, PayloadFormat::Float32))
    }

    fn encoded_header_len(self, format: PayloadFormat) -> u64 {
        if self.is_rf64(format) {
            format.riff_header_len() + RF64_DS64_LEN
        } else {
            format.riff_header_len()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WavError {
    /// The exclusively created file is intentionally retained for recovery.
    pub path: Option<PathBuf>,
    pub message: String,
}

impl fmt::Display for WavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(path) = &self.path {
            write!(f, "{} ({})", self.message, path.display())
        } else {
            f.write_str(&self.message)
        }
    }
}
impl std::error::Error for WavError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishMode {
    /// The source has delivered the entire expected window without faults.
    Complete,
    /// User stop, device fault, cancellation, or any other incomplete source.
    Partial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavOutcome {
    Recording,
    Complete,
    Partial,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WavReport {
    pub path: PathBuf,
    pub expected_frames: u64,
    /// Valid frames presented to `append`, including frames not fully written.
    pub received_frames: u64,
    /// Whole frames written to the file, not necessarily synced to storage.
    pub written_frames: u64,
    /// Whole frames whose samples and matching WAV header were successfully synced.
    pub durable_frames: u64,
    /// False after a header rewrite fails, even if some earlier data was synced.
    pub header_durable: bool,
    pub outcome: WavOutcome,
    pub error: Option<String>,
}

/// SHA-256 of the exact synced interleaved sample payload (not the header).
/// It detects subsequent accidental changes when persisted and compared; it
/// does not establish source fidelity, timing accuracy or file ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurablePayloadDigest {
    pub frames: u64,
    pub sha256: [u8; 32],
}

/// Required file operations are explicit so failures can be tested. `sync_all`
/// must flush file contents and metadata to the strongest level offered by the
/// underlying file API; its success is not a promise about defective hardware.
pub trait WavFile: Write + Seek {
    fn set_len(&mut self, length: u64) -> io::Result<()>;
    fn sync_all(&mut self) -> io::Result<()>;
}

impl WavFile for File {
    fn set_len(&mut self, length: u64) -> io::Result<()> {
        File::set_len(self, length)
    }
    fn sync_all(&mut self) -> io::Result<()> {
        File::sync_all(self)
    }
}

#[cfg(windows)]
impl WavFile for crate::anchored_wav::AnchoredWav {
    fn set_len(&mut self, length: u64) -> io::Result<()> {
        crate::anchored_wav::AnchoredWav::set_len(self, length)
    }
    fn sync_all(&mut self) -> io::Result<()> {
        crate::anchored_wav::AnchoredWav::sync_all(self)
    }
}

pub struct WavStore<W: WavFile = File> {
    file: W,
    path: PathBuf,
    spec: WavSpec,
    format: PayloadFormat,
    trailer: Vec<u8>,
    received_frames: u64,
    written_bytes: u64,
    durable_frames: u64,
    header_durable: bool,
    payload_hash: Sha256,
    payload_hash_valid: bool,
    durable_digest: Option<DurablePayloadDigest>,
    fault: Option<String>,
    outcome: WavOutcome,
    finish_mode: Option<FinishMode>,
}

impl WavStore<File> {
    /// Create a unique recording file under `directory`, never replacing an
    /// existing file or following an existing symlink at the generated name.
    pub fn create_unique(directory: &Path, spec: WavSpec) -> Result<Self, WavError> {
        spec.validate().map_err(|message| WavError {
            path: None,
            message,
        })?;
        fs::create_dir_all(directory).map_err(|e| WavError {
            path: None,
            message: format!("cannot create recording directory: {e}"),
        })?;
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for _ in 0..128 {
            let sequence = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
            let path = directory.join(format!(
                "capture-{epoch}-{}-{sequence}.wav",
                std::process::id()
            ));
            match Self::create_new(&path, spec) {
                Ok(store) => return Ok(store),
                Err(error) if error.message.starts_with("file already exists:") => continue,
                Err(error) => return Err(error),
            }
        }
        Err(WavError {
            path: None,
            message: "could not reserve a unique recording path".into(),
        })
    }

    /// Create a specific path exclusively. Useful when another service assigns
    /// the name; it fails if anything already exists at that path.
    pub fn create_new(path: &Path, spec: WavSpec) -> Result<Self, WavError> {
        spec.validate().map_err(|message| WavError {
            path: None,
            message,
        })?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| WavError {
                // No file was created by us; never present an existing path
                // as a recoverable recording from this failed attempt.
                path: None,
                message: if error.kind() == io::ErrorKind::AlreadyExists {
                    format!("file already exists: {} ({error})", path.display())
                } else {
                    format!("cannot create recording file {}: {error}", path.display())
                },
            })?;
        Self::from_file(path.to_path_buf(), file, spec)
    }
}

#[cfg(windows)]
impl WavStore<crate::anchored_wav::AnchoredWav> {
    pub(crate) fn anchored_file(&mut self) -> &mut crate::anchored_wav::AnchoredWav {
        &mut self.file
    }

    /// Inspect the same file held by the writer, under the original directory anchor.
    pub fn anchored_reader(&mut self) -> &mut (impl std::io::Read + Seek) {
        &mut self.file
    }

    /// Initialize an already-exclusively-created file without reopening its
    /// path. The owned anchor keeps every directory handle alive while this
    /// writer exists. The GUID path is diagnostic; production manifest and
    /// registry integration must agree on this identity before starting.
    pub fn from_anchored(
        file: crate::anchored_wav::AnchoredWav,
        spec: WavSpec,
    ) -> Result<Self, WavError> {
        Self::from_anchored_with_trailer(file, spec, Vec::new())
    }

    /// Initialize an IEEE Float32 WAV and append the trailer only on complete finalization.
    pub fn from_anchored_with_trailer(
        file: crate::anchored_wav::AnchoredWav,
        spec: WavSpec,
        trailer: Vec<u8>,
    ) -> Result<Self, WavError> {
        Self::from_anchored_with_format(file, spec, PayloadFormat::Float32, trailer)
    }

    /// Initialize an already-exclusively-created file as signed PCM16 WAV.
    pub fn from_anchored_pcm16(
        file: crate::anchored_wav::AnchoredWav,
        spec: WavSpec,
    ) -> Result<Self, WavError> {
        Self::from_anchored_pcm16_with_trailer(file, spec, Vec::new())
    }

    /// Append pre-encoded, even-aligned RIFF chunks only on complete finalization.
    pub fn from_anchored_pcm16_with_trailer(
        file: crate::anchored_wav::AnchoredWav,
        spec: WavSpec,
        trailer: Vec<u8>,
    ) -> Result<Self, WavError> {
        Self::from_anchored_with_format(file, spec, PayloadFormat::Pcm16, trailer)
    }

    fn from_anchored_with_format(
        mut file: crate::anchored_wav::AnchoredWav,
        spec: WavSpec,
        format: PayloadFormat,
        trailer: Vec<u8>,
    ) -> Result<Self, WavError> {
        let path = file.resolved_guid_path().to_owned();
        let length = file.seek(SeekFrom::End(0)).map_err(|error| WavError {
            path: Some(path.clone()),
            message: format!("cannot inspect anchored WAV length: {error}"),
        })?;
        if length != 0 {
            return Err(WavError {
                path: Some(path),
                message: "anchored WAV is not empty; retained for recovery".into(),
            });
        }
        file.seek(SeekFrom::Start(0)).map_err(|error| WavError {
            path: Some(path.clone()),
            message: format!("cannot seek anchored WAV: {error}"),
        })?;
        Self::from_file_with_format(path, file, spec, format, trailer)
    }
}

impl<W: WavFile> WavStore<W> {
    fn from_file(path: PathBuf, file: W, spec: WavSpec) -> Result<Self, WavError> {
        Self::from_file_with_format(path, file, spec, PayloadFormat::Float32, Vec::new())
    }

    fn from_file_with_format(
        path: PathBuf,
        mut file: W,
        spec: WavSpec,
        format: PayloadFormat,
        trailer: Vec<u8>,
    ) -> Result<Self, WavError> {
        spec.validate_format(format)
            .and_then(|()| {
                if !trailer.is_empty() {
                    let data_bytes = spec.expected_frames * spec.bytes_per_frame(format);
                    checked_riff_size(
                        spec.encoded_header_len(format),
                        data_bytes,
                        trailer.len() as u64,
                    )?;
                }
                Ok(())
            })
            .map_err(|message| WavError {
                path: Some(path.clone()),
                message,
            })?;
        if let Err(error) = file
            .write_all(&header(spec, 0, format))
            .and_then(|_| file.sync_all())
        {
            // The file already exists exclusively. Preserve it and make one
            // best-effort attempt to leave a recoverable empty WAV header.
            let recovery = file
                .set_len(spec.encoded_header_len(format))
                .and_then(|_| file.seek(SeekFrom::Start(0)).map(|_| ()))
                .and_then(|_| file.write_all(&header(spec, 0, format)))
                .and_then(|_| file.sync_all());
            let suffix = recovery
                .err()
                .map(|e| format!("; header recovery failed: {e}"))
                .unwrap_or_default();
            return Err(WavError {
                path: Some(path.clone()),
                message: format!("cannot initialize recording file: {error}{suffix}"),
            });
        }
        Ok(Self {
            file,
            path,
            spec,
            format,
            trailer,
            received_frames: 0,
            written_bytes: 0,
            durable_frames: 0,
            header_durable: true,
            payload_hash: Sha256::new(),
            payload_hash_valid: true,
            durable_digest: None,
            fault: None,
            outcome: WavOutcome::Recording,
            finish_mode: None,
        })
    }

    /// Append interleaved complete frames. A failed/short write latches a fault;
    /// do not retry this block as that could duplicate a prefix on disk.
    pub fn append(&mut self, samples: &[f32]) -> Result<(), WavError> {
        if self.outcome != WavOutcome::Recording || self.fault.is_some() {
            return Err(self.error("recording is no longer accepting samples"));
        }
        if samples.len() % self.spec.channels as usize != 0 {
            return Err(self.latch("samples do not form complete interleaved frames"));
        }
        let frames = (samples.len() / self.spec.channels as usize) as u64;
        let Some(received) = self.received_frames.checked_add(frames) else {
            return Err(self.latch("received frame count overflow"));
        };
        if received > self.spec.expected_frames {
            return Err(self.latch("input exceeds the expected recording frame count"));
        }
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(self.latch("WAV input contains a non-finite sample"));
        }
        self.received_frames = received;
        if samples.is_empty() {
            return Ok(());
        }
        if let Err(error) = self.file.seek(SeekFrom::Start(
            self.spec.encoded_header_len(self.format) + self.written_bytes,
        )) {
            return Err(self.latch(format!("cannot seek to audio data: {error}")));
        }
        let mut buffer = [0_u8; 64 * 1024];
        let width = usize::from(self.format.bytes_per_sample());
        for chunk in samples.chunks(buffer.len() / width) {
            match self.format {
                PayloadFormat::Float32 => {
                    for (sample, bytes) in chunk.iter().zip(buffer.chunks_exact_mut(4)) {
                        bytes.copy_from_slice(&sample.to_le_bytes());
                    }
                }
                PayloadFormat::Pcm16 => {
                    for (&sample, bytes) in chunk.iter().zip(buffer.chunks_exact_mut(2)) {
                        bytes.copy_from_slice(&quantize_pcm16(sample).to_le_bytes());
                    }
                }
            }
            let bytes = &buffer[..chunk.len() * width];
            let mut offset = 0;
            while offset < bytes.len() {
                match self.file.write(&bytes[offset..]) {
                    Ok(0) => return Err(self.latch("audio write returned zero bytes")),
                    Ok(written) => {
                        offset += written;
                        self.written_bytes += written as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(self.latch(format!("audio write failed: {error}"))),
                }
            }
            // Hash only after the whole encoded chunk was accepted by the
            // file. Any short/failed append invalidates the current digest;
            // partial-frame truncation must never reuse an unaligned hash.
            self.payload_hash.update(bytes);
        }
        Ok(())
    }

    /// Sync written frames and their matching header. This is blocking I/O;
    /// schedule it on the writer thread according to the recovery budget.
    pub fn sync(&mut self) -> Result<WavReport, WavError> {
        if self.outcome != WavOutcome::Recording || self.fault.is_some() {
            return Err(self.error("recording cannot be synced normally after a fault"));
        }
        if let Err(error) = self.checkpoint() {
            return Err(self.latch(format!("recording sync failed: {error}")));
        }
        Ok(self.report())
    }

    /// Freeze the output, repair the header for full written frames, and sync.
    /// Even if this fails the path and counters remain in the returned report.
    pub fn finish(&mut self, mode: FinishMode) -> WavReport {
        if self.outcome != WavOutcome::Recording {
            let mut report = self.report();
            if self.finish_mode != Some(mode) {
                // The already finalized file is not rewritten. The return
                // value must not present a conflicting command as success.
                report.outcome = WavOutcome::Partial;
                let conflict = "conflicting WAV finalization; the existing file was not rewritten";
                report.error = Some(match report.error.take() {
                    Some(error) => format!("{error}; {conflict}"),
                    None => conflict.to_owned(),
                });
            }
            return report;
        }
        let align = self.spec.bytes_per_frame(self.format);
        let aligned = self.written_bytes - self.written_bytes % align;
        if aligned != self.written_bytes {
            match self
                .file
                .set_len(self.spec.encoded_header_len(self.format) + aligned)
            {
                Ok(()) => self.written_bytes = aligned,
                Err(error) => {
                    self.note_fault(format!("cannot truncate incomplete frame: {error}"));
                }
            }
        }
        if let Err(error) = self.checkpoint() {
            self.note_fault(format!("cannot finalize recording header: {error}"));
        }
        let complete = mode == FinishMode::Complete
            && self.fault.is_none()
            && self.header_durable
            && self.received_frames == self.spec.expected_frames
            && self.written_frames() == self.spec.expected_frames
            && self.durable_frames == self.spec.expected_frames;
        if complete && !self.trailer.is_empty() {
            if let Err(error) = self.finish_trailer() {
                self.note_fault(format!("cannot finalize WAV trailer: {error}"));
            }
        }
        self.outcome = if complete && self.fault.is_none() {
            WavOutcome::Complete
        } else {
            WavOutcome::Partial
        };
        self.finish_mode = Some(mode);
        self.report()
    }

    pub fn report(&self) -> WavReport {
        WavReport {
            path: self.path.clone(),
            expected_frames: self.spec.expected_frames,
            received_frames: self.received_frames,
            written_frames: self.written_frames(),
            durable_frames: self.durable_frames,
            header_durable: self.header_durable,
            outcome: self.outcome,
            error: self.fault.clone(),
        }
    }

    /// Return a hash only for the current successfully synced prefix. If a
    /// write/sync failed or the header's durability is unknown, no digest is
    /// offered, even if an older checkpoint was once valid.
    pub fn durable_payload_digest(&self) -> Option<DurablePayloadDigest> {
        self.durable_digest.filter(|digest| {
            self.header_durable && self.fault.is_none() && digest.frames == self.durable_frames
        })
    }

    fn written_frames(&self) -> u64 {
        self.written_bytes / self.spec.bytes_per_frame(self.format)
    }

    fn checkpoint(&mut self) -> io::Result<()> {
        // Sync samples first. A successful header sync then commits precisely
        // that prefix; an interrupted header rewrite is explicitly reported.
        self.file.flush()?;
        self.file.sync_all()?;
        self.header_durable = false;
        self.file.seek(SeekFrom::Start(0))?;
        self.file
            .write_all(&header(self.spec, self.written_frames(), self.format))?;
        self.file.flush()?;
        self.file.sync_all()?;
        self.durable_frames = self.written_frames();
        self.header_durable = true;
        self.durable_digest = if self.payload_hash_valid
            && self.written_bytes % self.spec.bytes_per_frame(self.format) == 0
        {
            Some(DurablePayloadDigest {
                frames: self.durable_frames,
                sha256: self.payload_hash.clone().finalize().into(),
            })
        } else {
            None
        };
        self.file.seek(SeekFrom::Start(
            self.spec.encoded_header_len(self.format) + self.written_bytes,
        ))?;
        Ok(())
    }

    fn finish_trailer(&mut self) -> io::Result<()> {
        let header_bytes = self.spec.encoded_header_len(self.format);
        let riff_size = checked_riff_size(header_bytes, self.written_bytes, self.trailer.len() as u64)
            .map_err(io::Error::other)?;
        let data_end = header_bytes + self.written_bytes;
        self.header_durable = false;
        let result = (|| {
            self.file.seek(SeekFrom::Start(data_end))?;
            self.file.write_all(&self.trailer)?;
            patch_riff_size(&mut self.file, riff_size)
        })();
        if result.is_err() {
            // Best-effort rollback to the synced PCM-only WAV. Even if storage
            // remains unavailable, we only touched bytes beyond PCM and the
            // RIFF size field. Journal recovery does not trust that field.
            self.header_durable = self
                .file
                .set_len(data_end)
                .and_then(|()| patch_riff_size(&mut self.file, (data_end - 8) as u32))
                .is_ok();
        } else {
            self.header_durable = true;
        }
        result
    }

    fn error(&self, message: impl Into<String>) -> WavError {
        WavError {
            path: Some(self.path.clone()),
            message: message.into(),
        }
    }

    fn latch(&mut self, message: impl Into<String>) -> WavError {
        let message = message.into();
        self.payload_hash_valid = false;
        self.note_fault(message.clone());
        self.error(message)
    }

    fn note_fault(&mut self, message: String) {
        if let Some(previous) = &mut self.fault {
            previous.push_str("; ");
            previous.push_str(&message);
        } else {
            self.fault = Some(message);
        }
    }
}

impl<W: WavFile> Drop for WavStore<W> {
    fn drop(&mut self) {
        if self.outcome == WavOutcome::Recording {
            let _ = self.finish(FinishMode::Partial);
        }
    }
}

fn patch_riff_size(file: &mut impl WavFile, riff_size: u32) -> io::Result<()> {
    file.seek(SeekFrom::Start(4))?;
    file.write_all(&riff_size.to_le_bytes())?;
    file.flush()?;
    file.sync_all()
}

pub fn checked_riff_size(
    header_bytes: u64,
    data_bytes: u64,
    trailer_bytes: u64,
) -> Result<u32, String> {
    if trailer_bytes % 2 != 0 {
        return Err("WAV trailer must be even-aligned".into());
    }
    let total = header_bytes
        .checked_add(data_bytes)
        .and_then(|end| end.checked_add(trailer_bytes))
        .ok_or("WAV length overflow")?;
    riff_size_for_total_file(total).map_err(|error| error.to_string())
}

/// Rebuild a header for an independently verified prefix. Container choice is
/// based on the original target, including for short prefixes of RF64 files.
pub(crate) fn confirmed_prefix_header(spec: WavSpec, frames: u64) -> Result<Vec<u8>, String> {
    spec.validate()?;
    if frames > spec.expected_frames {
        return Err("prefix exceeds the original recording target".into());
    }
    Ok(header(spec, frames, PayloadFormat::Float32))
}

fn quantize_pcm16(sample: f32) -> i16 {
    let sample = f64::from(sample).clamp(-1.0, 1.0);
    let full_scale = if sample >= 0.0 { 32_767.0 } else { 32_768.0 };
    (sample * full_scale).round() as i16
}

fn header(spec: WavSpec, frames: u64, format: PayloadFormat) -> Vec<u8> {
    let data_bytes = frames * spec.bytes_per_frame(format);
    let is_rf64 = spec.is_rf64(format);
    let header_len = spec.encoded_header_len(format);
    let mut out = vec![0_u8; header_len as usize];
    out[0..4].copy_from_slice(if is_rf64 { b"RF64" } else { b"RIFF" });
    let riff_size = if is_rf64 {
        u32::MAX
    } else {
        (header_len - 8 + data_bytes) as u32
    };
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    out[8..12].copy_from_slice(b"WAVE");
    let offset = if is_rf64 {
        out[12..16].copy_from_slice(b"ds64");
        out[16..20].copy_from_slice(&28_u32.to_le_bytes());
        out[20..28].copy_from_slice(&(header_len - 8 + data_bytes).to_le_bytes());
        out[28..36].copy_from_slice(&data_bytes.to_le_bytes());
        out[36..44].copy_from_slice(&frames.to_le_bytes());
        out[44..48].copy_from_slice(&0_u32.to_le_bytes());
        36
    } else {
        0
    };
    out[12 + offset..16 + offset].copy_from_slice(b"fmt ");
    let (tag, fmt_len) = match format {
        PayloadFormat::Float32 => (3_u16, 18_u32),
        PayloadFormat::Pcm16 => (1_u16, 16_u32),
    };
    out[16 + offset..20 + offset].copy_from_slice(&fmt_len.to_le_bytes());
    out[20 + offset..22 + offset].copy_from_slice(&tag.to_le_bytes());
    out[22 + offset..24 + offset].copy_from_slice(&spec.channels.to_le_bytes());
    out[24 + offset..28 + offset].copy_from_slice(&spec.sample_rate.to_le_bytes());
    let alignment = spec.channels * format.bytes_per_sample();
    out[28 + offset..32 + offset]
        .copy_from_slice(&(spec.sample_rate * u32::from(alignment)).to_le_bytes());
    out[32 + offset..34 + offset].copy_from_slice(&alignment.to_le_bytes());
    out[34 + offset..36 + offset].copy_from_slice(&(8 * format.bytes_per_sample()).to_le_bytes());
    if format == PayloadFormat::Float32 {
        out[36 + offset..38 + offset].copy_from_slice(&0_u16.to_le_bytes());
        out[38 + offset..42 + offset].copy_from_slice(b"fact");
        out[42 + offset..46 + offset].copy_from_slice(&4_u32.to_le_bytes());
        out[46 + offset..50 + offset]
            .copy_from_slice(&(u32::try_from(frames).unwrap_or(u32::MAX)).to_le_bytes());
    }
    let data_size = if is_rf64 { u32::MAX } else { data_bytes as u32 };
    let data_offset = out.len() - 8;
    out[data_offset..data_offset + 4].copy_from_slice(b"data");
    out[data_offset + 4..].copy_from_slice(&data_size.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MemoryFile {
        bytes: Vec<u8>,
        position: usize,
        write_budget: Option<usize>,
        fail_sync_on: Option<usize>,
        fail_sync_always: bool,
        fail_sync_above_len: Option<usize>,
        short_write_at: Option<(usize, usize)>,
        synced_bytes: Vec<u8>,
        syncs: usize,
    }

    impl Write for MemoryFile {
        fn write(&mut self, source: &[u8]) -> io::Result<usize> {
            if let Some((offset, budget)) = self.short_write_at {
                if offset == self.position {
                    self.short_write_at = None;
                    self.write_budget = Some(budget);
                }
            }
            if self.write_budget == Some(0) {
                self.write_budget = None; // one injected failure; finalization can recover
                return Err(io::Error::other("simulated disk write failure"));
            }
            let count = self
                .write_budget
                .map_or(source.len(), |budget| budget.min(source.len()));
            if let Some(budget) = &mut self.write_budget {
                *budget -= count;
            }
            let end = self.position + count;
            if self.bytes.len() < end {
                self.bytes.resize(end, 0);
            }
            self.bytes[self.position..end].copy_from_slice(&source[..count]);
            self.position = end;
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for MemoryFile {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            let next = match position {
                SeekFrom::Start(offset) => i128::from(offset),
                SeekFrom::End(offset) => self.bytes.len() as i128 + i128::from(offset),
                SeekFrom::Current(offset) => self.position as i128 + i128::from(offset),
            };
            if next < 0 || next > usize::MAX as i128 {
                return Err(io::Error::other("invalid seek"));
            }
            self.position = next as usize;
            Ok(self.position as u64)
        }
    }

    impl WavFile for MemoryFile {
        fn set_len(&mut self, length: u64) -> io::Result<()> {
            self.bytes.resize(length as usize, 0);
            Ok(())
        }
        fn sync_all(&mut self) -> io::Result<()> {
            self.syncs += 1;
            if self.fail_sync_always
                || self.fail_sync_on == Some(self.syncs)
                || self
                    .fail_sync_above_len
                    .is_some_and(|len| self.bytes.len() > len)
            {
                return Err(io::Error::other("simulated disk sync failure"));
            }
            self.synced_bytes.clone_from(&self.bytes);
            Ok(())
        }
    }

    fn spec(frames: u64) -> WavSpec {
        WavSpec {
            sample_rate: 44_100,
            channels: 2,
            expected_frames: frames,
        }
    }

    fn memory_store(frames: u64) -> WavStore<MemoryFile> {
        WavStore::from_file(
            PathBuf::from("recoverable.wav"),
            MemoryFile::default(),
            spec(frames),
        )
        .unwrap()
    }

    fn pcm16_memory_store(frames: u64) -> WavStore<MemoryFile> {
        WavStore::from_file_with_format(
            PathBuf::from("pcm16.wav"),
            MemoryFile::default(),
            spec(frames),
            PayloadFormat::Pcm16,
            Vec::new(),
        )
        .unwrap()
    }

    const TRAILER: &[u8] = b"LIST\x04\0\0\0INFO";

    fn with_trailer(frames: u64, trailer: &[u8]) -> Result<WavStore<MemoryFile>, WavError> {
        WavStore::from_file_with_format(
            PathBuf::from("pcm16.wav"),
            MemoryFile::default(),
            spec(frames),
            PayloadFormat::Pcm16,
            trailer.to_vec(),
        )
    }

    #[test]
    fn complete_syncs_trailer_and_riff_size_but_hashes_only_pcm() {
        let mut store = with_trailer(1, TRAILER).unwrap();
        store.append(&[0.5, -0.5]).unwrap();
        store.sync().unwrap();
        assert_eq!(store.file.synced_bytes.len(), 48);
        let checkpoint = store.durable_payload_digest().unwrap();

        assert_eq!(
            store.finish(FinishMode::Complete).outcome,
            WavOutcome::Complete
        );
        let bytes = &store.file.synced_bytes;
        assert_eq!(bytes, &store.file.bytes);
        assert_eq!(&bytes[48..], TRAILER);
        assert_eq!(read_u32(bytes, 4), bytes.len() as u32 - 8);
        assert_eq!(read_u32(bytes, 40), 4);
        assert_eq!(store.durable_payload_digest(), Some(checkpoint));
        assert_eq!(
            checkpoint.sha256,
            <[u8; 32]>::from(Sha256::digest(&bytes[44..48]))
        );
    }

    #[test]
    fn trailer_write_patch_or_sync_failure_leaves_checkpoint_recoverable() {
        for failed_write in [Some(48), Some(4), None] {
            let mut store = with_trailer(1, TRAILER).unwrap();
            store.append(&[0.5, -0.5]).unwrap();
            store.sync().unwrap();
            let checkpoint = store.file.synced_bytes.clone();
            if let Some(offset) = failed_write {
                store.file.short_write_at = Some((offset, 2));
            } else {
                store.file.fail_sync_above_len = Some(checkpoint.len());
            }
            let report = store.finish(FinishMode::Complete);
            assert_eq!(
                report.outcome,
                WavOutcome::Partial,
                "short write at {failed_write:?}"
            );
            assert!(report.error.unwrap().contains("trailer"));
            assert_eq!(report.durable_frames, 1);
            assert_eq!(store.file.synced_bytes, checkpoint);
            assert_eq!(store.file.bytes, checkpoint);
            assert!(store.durable_payload_digest().is_none());
        }
    }

    #[test]
    fn trailer_must_be_even_and_fit_the_projected_riff() {
        let boundary = (u64::from(u32::MAX) - 36) / 4;
        assert!(with_trailer(1, b"odd").is_err());
        assert!(with_trailer(boundary, TRAILER).is_err());
        assert!(with_trailer(boundary - 3, TRAILER).is_ok());
    }

    #[test]
    fn pcm16_matches_develop_quantization_and_hashes_the_actual_payload() {
        use crate::wav_validation::{validate_wav_and_hash, WavEncoding};
        let mut store = pcm16_memory_store(4);
        store.append(&[-1.2, 1.2, -1.0, 1.0]).unwrap();
        let first_sync = store.sync().unwrap();
        assert_eq!(first_sync.durable_frames, 2);
        store.append(&[-0.5, 0.5, -1.0 / 65_536.0, 0.0]).unwrap();
        assert_eq!(
            store.finish(FinishMode::Complete).outcome,
            WavOutcome::Complete
        );

        let expected = [-32768_i16, 32767, -32768, 32767, -16384, 16384, -1, 0];
        let bytes: Vec<u8> = expected.into_iter().flat_map(i16::to_le_bytes).collect();
        assert_eq!(&store.file.bytes[44..], bytes);
        let (info, digest) =
            validate_wav_and_hash(&mut io::Cursor::new(&store.file.bytes), 44_100).unwrap();
        assert_eq!(
            (info.encoding, info.bits_per_sample, info.frames),
            (WavEncoding::Pcm, 16, 4)
        );
        assert_eq!(store.durable_payload_digest().unwrap().sha256, digest);
    }

    #[test]
    fn nonfinite_block_keeps_synced_prefix_unchanged_in_both_encodings() {
        for new_store in [pcm16_memory_store, memory_store] {
            for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut store = new_store(3);
                store.append(&[0.5, -0.5]).unwrap();
                store.sync().unwrap();
                let synced = store.file.bytes.clone();
                assert!(store.append(&[0.125, 0.25, invalid, -1.0]).is_err());
                assert_eq!(store.file.bytes, synced);
                let report = store.finish(FinishMode::Complete);
                assert_eq!(report.outcome, WavOutcome::Partial);
                assert_eq!((report.received_frames, report.durable_frames), (1, 1));
                assert_eq!(store.file.bytes, synced);
            }
        }
    }

    #[test]
    fn pcm16_container_uses_encoded_byte_width_at_riff_boundary() {
        let boundary = (u64::from(u32::MAX) - (44 - 8)) / 4;
        assert_eq!(spec(boundary).pcm16_container(), Ok(WavContainer::Riff));
        assert_eq!(spec(boundary).pcm16_header_len(), Ok(44));
        assert_eq!(spec(boundary + 1).pcm16_container(), Ok(WavContainer::Rf64));
        assert_eq!(spec(boundary + 1).pcm16_header_len(), Ok(80));
    }

    fn read_u32(bytes: &[u8], index: usize) -> u32 {
        u32::from_le_bytes(bytes[index..index + 4].try_into().unwrap())
    }

    fn read_u64(bytes: &[u8], index: usize) -> u64 {
        u64::from_le_bytes(bytes[index..index + 8].try_into().unwrap())
    }

    #[test]
    fn conflicting_finish_mode_returns_an_error_without_rewriting_finalized_audio() {
        let mut complete = memory_store(1);
        complete.append(&[0.5, -0.5]).unwrap();
        let original = complete.finish(FinishMode::Complete);
        assert_eq!(original.outcome, WavOutcome::Complete);
        let bytes = complete.file.bytes.clone();
        assert_eq!(complete.finish(FinishMode::Complete), original);
        let conflict = complete.finish(FinishMode::Partial);
        assert_eq!(conflict.outcome, WavOutcome::Partial);
        assert!(conflict.error.unwrap().contains("conflicting"));
        assert_eq!(complete.report(), original);
        assert_eq!(complete.file.bytes, bytes);

        let mut partial = memory_store(2);
        partial.append(&[0.5, -0.5]).unwrap();
        let original = partial.finish(FinishMode::Partial);
        let conflict = partial.finish(FinishMode::Complete);
        assert_eq!(conflict.outcome, WavOutcome::Partial);
        assert!(conflict.error.unwrap().contains("conflicting"));
        assert_eq!(partial.report(), original);
    }

    #[test]
    fn streams_multichannel_frames_and_only_marks_synced_frames_durable() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = WavStore::create_unique(directory.path(), spec(3)).unwrap();
        let path = store.report().path;
        store.append(&[0.25, -0.5, 0.75, 1.0]).unwrap();
        let before = store.report();
        assert_eq!(
            (
                before.received_frames,
                before.written_frames,
                before.durable_frames
            ),
            (2, 2, 0)
        );
        assert_eq!(store.sync().unwrap().durable_frames, 2);
        store.append(&[-1.0, 0.125]).unwrap();
        let report = store.finish(FinishMode::Complete);
        assert_eq!(report.outcome, WavOutcome::Complete);
        assert_eq!(
            (
                report.received_frames,
                report.written_frames,
                report.durable_frames
            ),
            (3, 3, 3)
        );
        assert!(report.header_durable);
        let bytes = fs::read(path).unwrap();
        assert_eq!(bytes.len(), 58 + 3 * 2 * 4);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[38..42], b"fact");
        assert_eq!(&bytes[50..54], b"data");
        assert_eq!(read_u32(&bytes, 4), bytes.len() as u32 - 8);
        assert_eq!(read_u32(&bytes, 46), 3);
        assert_eq!(read_u32(&bytes, 54), 24);
        let samples: Vec<f32> = bytes[58..]
            .chunks_exact(4)
            .map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap()))
            .collect();
        assert_eq!(samples, [0.25, -0.5, 0.75, 1.0, -1.0, 0.125]);
    }

    #[cfg(windows)]
    #[test]
    fn anchored_writer_uses_the_same_exclusive_file_and_keeps_parent_locked() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap().join("audio");
        fs::create_dir(&directory).unwrap();
        let anchor = crate::anchored_wav::AnchoredDirectory::open(&directory).unwrap();
        let identity = anchor.identity().clone();
        let file = anchor.create_wav("TOKEN123.WAV", &identity).unwrap();
        let mut store = WavStore::from_anchored(file, spec(1)).unwrap();
        let moved = directory.with_file_name("moved");
        assert!(fs::rename(&directory, &moved).is_err());
        store.append(&[0.25, -0.5]).unwrap();
        assert_eq!(
            store.finish(FinishMode::Complete).outcome,
            WavOutcome::Complete
        );
        let digest = store.durable_payload_digest().unwrap();
        let path = store.report().path;
        assert!(path.to_string_lossy().starts_with(r"\\?\Volume{"));
        drop(store);
        let mut opened = File::open(path).unwrap();
        let (info, actual) =
            crate::wav_validation::validate_wav_and_hash(&mut opened, 44_100).unwrap();
        assert_eq!((digest.frames, digest.sha256), (info.frames, actual));
        assert!(directory.join("TOKEN123.WAV").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn anchored_writer_rejects_existing_bytes_and_rewinds_an_empty_handle() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let anchor = crate::anchored_wav::AnchoredDirectory::open(&directory).unwrap();
        let identity = anchor.identity().clone();
        let mut file = anchor.create_wav("NONEMPTY.WAV", &identity).unwrap();
        file.write_all(b"already written").unwrap();
        let error = match WavStore::from_anchored(file, spec(1)) {
            Ok(_) => panic!("preexisting bytes must be retained"),
            Err(error) => error,
        };
        assert!(error.path.is_some());
        assert_eq!(
            fs::read(directory.join("NONEMPTY.WAV")).unwrap(),
            b"already written"
        );

        let anchor = crate::anchored_wav::AnchoredDirectory::open(&directory).unwrap();
        let identity = anchor.identity().clone();
        let mut empty = anchor.create_wav("EMPTY.WAV", &identity).unwrap();
        empty.seek(SeekFrom::Start(42)).unwrap();
        let mut store = WavStore::from_anchored(empty, spec(1)).unwrap();
        store.append(&[0.25, -0.5]).unwrap();
        assert_eq!(
            store.finish(FinishMode::Complete).outcome,
            WavOutcome::Complete
        );
        drop(store);
        let bytes = fs::read(directory.join("EMPTY.WAV")).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(bytes.len(), 66);
    }

    #[test]
    fn short_write_keeps_path_and_recovers_only_whole_frames() {
        let mut store = memory_store(3);
        store.file.write_budget = Some(10); // one full stereo frame and half of the next
        let error = store.append(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6]).unwrap_err();
        assert_eq!(error.path, Some(PathBuf::from("recoverable.wav")));
        let report = store.finish(FinishMode::Complete);
        assert_eq!(report.outcome, WavOutcome::Partial);
        assert_eq!(
            (
                report.received_frames,
                report.written_frames,
                report.durable_frames
            ),
            (3, 1, 1)
        );
        assert!(report.header_durable);
        assert!(report.error.unwrap().contains("disk write failure"));
        assert_eq!(store.file.bytes.len(), 66);
        assert_eq!(read_u32(&store.file.bytes, 46), 1);
        assert_eq!(read_u32(&store.file.bytes, 54), 8);
        assert!(store.durable_payload_digest().is_none());
    }

    #[test]
    fn digest_tracks_only_synced_audio_payload_and_changes_with_samples() {
        let mut store = memory_store(3);
        store.append(&[0.25, -0.5, 0.75, 1.0]).unwrap();
        assert!(store.durable_payload_digest().is_none());
        store.sync().unwrap();
        let first = store.durable_payload_digest().unwrap();
        assert_eq!(first.frames, 2);
        assert_eq!(
            first.sha256,
            <[u8; 32]>::from(Sha256::digest(&store.file.bytes[58..]))
        );
        store.append(&[-1.0, 0.125]).unwrap();
        assert_eq!(store.durable_payload_digest(), Some(first));
        assert_eq!(
            store.finish(FinishMode::Complete).outcome,
            WavOutcome::Complete
        );
        let last = store.durable_payload_digest().unwrap();
        assert_eq!(last.frames, 3);
        assert_ne!(first.sha256, last.sha256);
        assert_eq!(
            last.sha256,
            <[u8; 32]>::from(Sha256::digest(&store.file.bytes[58..]))
        );
    }

    #[test]
    fn digest_handles_six_channel_frames_crossing_internal_write_chunks() {
        let spec = WavSpec {
            sample_rate: 48_000,
            channels: 6,
            expected_frames: 4_000,
        };
        let mut store =
            WavStore::from_file(PathBuf::from("six.wav"), MemoryFile::default(), spec).unwrap();
        let samples: Vec<f32> = (0..24_000).map(|value| value as f32 / 24_000.0).collect();
        store.append(&samples).unwrap();
        assert_eq!(
            store.finish(FinishMode::Complete).outcome,
            WavOutcome::Complete
        );
        let digest = store.durable_payload_digest().unwrap();
        assert_eq!(digest.frames, 4_000);
        assert_eq!(
            digest.sha256,
            <[u8; 32]>::from(Sha256::digest(&store.file.bytes[58..]))
        );
    }

    #[test]
    fn short_write_after_checkpoint_never_reuses_old_digest_for_truncated_prefix() {
        let mut store = memory_store(3);
        store.append(&[0.1, 0.2]).unwrap();
        store.sync().unwrap();
        assert_eq!(store.durable_payload_digest().unwrap().frames, 1);
        store.file.write_budget = Some(10);
        assert!(store.append(&[0.3, 0.4, 0.5, 0.6]).is_err());
        let partial = store.finish(FinishMode::Partial);
        assert_eq!(partial.durable_frames, 2);
        assert!(store.durable_payload_digest().is_none());
    }

    #[test]
    fn failed_header_sync_never_advances_durable_count_or_claims_completion() {
        let mut store = memory_store(2);
        store.append(&[1.0, 2.0, 3.0, 4.0]).unwrap();
        store.file.fail_sync_on = Some(store.file.syncs + 2);
        assert!(store.sync().is_err());
        let failed = store.report();
        assert_eq!(failed.durable_frames, 0);
        assert!(!failed.header_durable);
        assert!(store.durable_payload_digest().is_none());
        let recovered = store.finish(FinishMode::Complete);
        assert_eq!(recovered.outcome, WavOutcome::Partial);
        assert_eq!(recovered.durable_frames, 2);
        assert!(recovered.header_durable);
        assert!(recovered.error.unwrap().contains("sync failure"));
    }

    #[test]
    fn persistent_sync_failure_preserves_the_recovery_path_and_durable_prefix() {
        let mut store = memory_store(2);
        store.append(&[1.0, 2.0]).unwrap();
        store.sync().unwrap();
        store.append(&[3.0, 4.0]).unwrap();
        store.file.fail_sync_always = true;
        assert!(store.sync().is_err());
        let report = store.finish(FinishMode::Complete);
        assert_eq!(report.outcome, WavOutcome::Partial);
        assert_eq!((report.written_frames, report.durable_frames), (2, 1));
        assert_eq!(report.path, PathBuf::from("recoverable.wav"));
        assert!(report.error.unwrap().contains("sync failure"));
    }

    #[test]
    fn header_matches_scipy_ieee_float_wav_fixture() {
        // scipy.io.wavfile.write(44100, float32 stereo, 2 frames), first 58 bytes.
        let scipy = "52 49 46 46 42 00 00 00 57 41 56 45 66 6d 74 20 12 00 00 00 03 00 02 00 44 ac 00 00 20 62 05 00 08 00 20 00 00 00 66 61 63 74 04 00 00 00 02 00 00 00 64 61 74 61 10 00 00 00";
        let fixture: Vec<u8> = scipy
            .split_whitespace()
            .map(|byte| u8::from_str_radix(byte, 16).unwrap())
            .collect();
        assert_eq!(&header(spec(2), 2, PayloadFormat::Float32)[..], fixture);
    }

    #[test]
    fn incomplete_source_or_explicit_partial_cannot_report_complete() {
        let mut short = memory_store(3);
        short.append(&[1.0, 2.0]).unwrap();
        assert_eq!(
            short.finish(FinishMode::Complete).outcome,
            WavOutcome::Partial
        );
        let mut interrupted = memory_store(1);
        interrupted.append(&[1.0, 2.0]).unwrap();
        assert_eq!(
            interrupted.finish(FinishMode::Partial).outcome,
            WavOutcome::Partial
        );
    }

    #[test]
    fn invalid_or_excess_samples_fault_the_recording() {
        let mut malformed = memory_store(2);
        assert!(malformed.append(&[1.0]).is_err());
        assert_eq!(
            malformed.finish(FinishMode::Complete).outcome,
            WavOutcome::Partial
        );
        let mut excess = memory_store(1);
        assert!(excess.append(&[1.0, 2.0, 3.0, 4.0]).is_err());
        assert_eq!(
            excess.finish(FinishMode::Complete).outcome,
            WavOutcome::Partial
        );
    }

    #[test]
    fn rejects_invalid_formats_and_rf64_overflow_before_creating_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("too-large.wav");
        let oversized = WavSpec {
            expected_frames: u64::MAX,
            ..spec(1)
        };
        assert!(WavStore::create_new(&path, oversized).is_err());
        assert!(!path.exists());
        let overflow_file_length = WavSpec {
            sample_rate: 1,
            channels: 1,
            expected_frames: (u64::MAX - (RF64_HEADER_LEN - 8)) / 4,
        };
        assert!(overflow_file_length.validate().is_err());
        assert!(WavSpec {
            sample_rate: 0,
            ..spec(1)
        }
        .validate()
        .is_err());
        assert!(spec(0).validate().is_err());
        assert!(WavSpec {
            channels: u16::MAX,
            ..spec(1)
        }
        .validate()
        .is_err());
        assert!(WavSpec {
            sample_rate: u32::MAX,
            ..spec(1)
        }
        .validate()
        .is_err());
    }

    #[test]
    fn exclusively_creates_unique_files_and_never_overwrites_existing_data() {
        let directory = tempfile::tempdir().unwrap();
        let existing = directory.path().join("existing.wav");
        fs::write(&existing, b"do not overwrite").unwrap();
        let error = match WavStore::create_new(&existing, spec(1)) {
            Ok(_) => panic!("must not overwrite existing file"),
            Err(error) => error,
        };
        assert_eq!(error.path, None);
        assert_eq!(fs::read(&existing).unwrap(), b"do not overwrite");
        let first = WavStore::create_unique(directory.path(), spec(1)).unwrap();
        let second = WavStore::create_unique(directory.path(), spec(1)).unwrap();
        assert_ne!(first.report().path, second.report().path);
    }

    #[test]
    fn dropping_unfinished_store_best_effort_finalizes_a_partial_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("interrupted.wav");
        {
            let mut store = WavStore::create_new(&path, spec(3)).unwrap();
            store.append(&[0.5, -0.5]).unwrap();
        }
        let bytes = fs::read(path).unwrap();
        assert_eq!(bytes.len(), 66);
        assert_eq!(read_u32(&bytes, 46), 1);
        assert_eq!(read_u32(&bytes, 54), 8);
    }

    #[test]
    fn chooses_rf64_before_recording_and_can_finalize_a_short_partial_prefix() {
        let boundary = MAX_RIFF_DATA_BYTES / 8;
        assert!(!spec(boundary).is_rf64(PayloadFormat::Float32));
        assert!(spec(boundary + 1).is_rf64(PayloadFormat::Float32));
        assert_eq!(spec(boundary).container(), Ok(WavContainer::Riff));
        assert_eq!(spec(boundary).header_len(), Ok(RIFF_HEADER_LEN));
        assert_eq!(spec(boundary + 1).container(), Ok(WavContainer::Rf64));
        assert_eq!(spec(boundary + 1).header_len(), Ok(RF64_HEADER_LEN));
        let last_riff = header(spec(boundary), boundary, PayloadFormat::Float32);
        assert_eq!(&last_riff[..4], b"RIFF");
        assert_eq!(
            read_u32(&last_riff, 4) as u64,
            RIFF_HEADER_LEN - 8 + boundary * 8
        );
        assert_eq!(read_u32(&last_riff, 54) as u64, boundary * 8);
        let first_rf64 = header(spec(boundary + 1), boundary + 1, PayloadFormat::Float32);
        assert_eq!(&first_rf64[..4], b"RF64");
        assert_eq!(read_u64(&first_rf64, 28), (boundary + 1) * 8);
        let mut store = memory_store(boundary + 1);
        store.append(&[0.5, -0.5, 0.25, -0.25]).unwrap();
        let report = store.finish(FinishMode::Partial);
        assert_eq!((report.written_frames, report.durable_frames), (2, 2));
        assert_eq!(report.outcome, WavOutcome::Partial);
        let bytes = &store.file.bytes;
        assert_eq!(bytes.len(), RF64_HEADER_LEN as usize + 16);
        assert_eq!(&bytes[..4], b"RF64");
        assert_eq!(read_u32(bytes, 4), u32::MAX);
        assert_eq!(&bytes[12..16], b"ds64");
        assert_eq!(read_u64(bytes, 20), bytes.len() as u64 - 8);
        assert_eq!(read_u64(bytes, 28), 16);
        assert_eq!(read_u64(bytes, 36), 2);
        assert_eq!(read_u32(bytes, 90), u32::MAX);
    }

    #[test]
    fn rf64_checkpoints_report_only_durable_prefix() {
        let mut store = memory_store(MAX_RIFF_DATA_BYTES / 8 + 1);
        store.append(&[1.0, -1.0]).unwrap();
        let first = store.sync().unwrap();
        assert_eq!(
            (
                first.received_frames,
                first.written_frames,
                first.durable_frames
            ),
            (1, 1, 1)
        );
        assert_eq!(read_u64(&store.file.bytes, 36), 1);
        store.append(&[0.5, -0.5]).unwrap();
        assert_eq!(store.report().durable_frames, 1);
        let second = store.sync().unwrap();
        assert_eq!(second.durable_frames, 2);
        assert_eq!(read_u64(&store.file.bytes, 36), 2);
        assert_eq!(
            store.finish(FinishMode::Partial).outcome,
            WavOutcome::Partial
        );
    }

    #[derive(Default)]
    struct SparseFile {
        prefix: Vec<u8>,
        position: u64,
        length: u64,
    }
    impl Write for SparseFile {
        fn write(&mut self, input: &[u8]) -> io::Result<usize> {
            let end = self
                .position
                .checked_add(input.len() as u64)
                .ok_or_else(|| io::Error::other("overflow"))?;
            if self.position < 128 {
                let count = input.len().min((128 - self.position) as usize);
                let needed = self.position as usize + count;
                if self.prefix.len() < needed {
                    self.prefix.resize(needed, 0);
                }
                self.prefix[self.position as usize..needed].copy_from_slice(&input[..count]);
            }
            self.position = end;
            self.length = self.length.max(end);
            Ok(input.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Seek for SparseFile {
        fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
            let position = match offset {
                SeekFrom::Start(n) => n as i128,
                SeekFrom::Current(n) => self.position as i128 + n as i128,
                SeekFrom::End(n) => self.length as i128 + n as i128,
            };
            if !(0..=u64::MAX as i128).contains(&position) {
                return Err(io::Error::other("invalid seek"));
            }
            self.position = position as u64;
            Ok(self.position)
        }
    }
    impl WavFile for SparseFile {
        fn set_len(&mut self, length: u64) -> io::Result<()> {
            self.length = length;
            Ok(())
        }
        fn sync_all(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn simulated_large_rf64_keeps_64_bit_sizes_and_sample_count() {
        // Simulate streamed bytes without allocating/writing tens of GiB.
        let frames = u64::from(u32::MAX) + 1;
        let mut store = WavStore::from_file(
            PathBuf::from("large.wav"),
            SparseFile::default(),
            spec(frames),
        )
        .unwrap();
        store.received_frames = frames;
        store.written_bytes = frames * 8;
        store
            .file
            .set_len(RF64_HEADER_LEN + store.written_bytes)
            .unwrap();
        let report = store.finish(FinishMode::Complete);
        assert_eq!(report.outcome, WavOutcome::Complete);
        assert_eq!(report.durable_frames, frames);
        let bytes = &store.file.prefix;
        assert_eq!(&bytes[..4], b"RF64");
        assert_eq!(read_u64(bytes, 20), RF64_HEADER_LEN - 8 + frames * 8);
        assert_eq!(read_u64(bytes, 28), frames * 8);
        assert_eq!(read_u64(bytes, 36), frames);
        assert_eq!(read_u32(bytes, 82), u32::MAX);
        assert_eq!(read_u32(bytes, 90), u32::MAX);
    }
}
