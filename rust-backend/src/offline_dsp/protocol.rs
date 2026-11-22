//! Single-request protocol and pinned-WAV job for the private DSP child.
//!
//! The parent owns capture arbitration, process limits, cancellation by
//! terminating/reaping the child, and the pinned original file identity. The
//! only audio input is the inherited read-only handle. No path, database or
//! device is opened by this module. A successful measurement is not itself a
//! verdict or proof that the parent has verified the recording's digest.

use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};

use serde::{Deserialize, Serialize};

use crate::playback_wav::{Container, Encoding, WavInfo, WavStream, WavStreamError};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// Limit for estimated numerical workspaces, including the calibrated mono
/// input. This is not a process commit or system RAM limit: the supervising
/// Job Object must enforce a separate limit with process/allocator headroom.
pub const MAX_WORKSPACE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const DECODE_FRAMES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WavContainer {
    Riff,
    Rf64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WavEncoding {
    Pcm,
    Float,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WavGeometry {
    pub file_bytes: u64,
    pub container: WavContainer,
    pub encoding: WavEncoding,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub valid_bits_per_sample: u16,
    pub bytes_per_sample: u16,
    pub channel_mask: Option<u32>,
    pub frames: u64,
}

impl WavGeometry {
    pub fn from_info(info: WavInfo, file_bytes: u64) -> Self {
        Self {
            file_bytes,
            container: match info.container {
                Container::Riff => WavContainer::Riff,
                Container::Rf64 => WavContainer::Rf64,
            },
            encoding: match info.encoding {
                Encoding::Pcm => WavEncoding::Pcm,
                Encoding::Float => WavEncoding::Float,
            },
            sample_rate: info.sample_rate,
            channels: info.channels,
            bits_per_sample: info.bits_per_sample,
            valid_bits_per_sample: info.valid_bits_per_sample,
            bytes_per_sample: info.bytes_per_sample,
            channel_mask: info.channel_mask,
            frames: info.frames,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    ALeq,
    CLeq,
    VibrationSpectrum,
}

/// The parent selects `wav_column` and `source_channel` using its frozen
/// recording map. `gain_bits` is the effective finite, nonzero f64 multiplier;
/// use 1.0 for the legacy no-calibration/zero-sensitivity case. The child
/// cannot independently prove the supplied source-channel mapping or gain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u32,
    /// A 32-character ASCII hexadecimal token unique to this logical attempt.
    pub job_id: String,
    /// Numeric value of the *already inherited*, dedicated WAV handle. It is
    /// meaningful only inside the launched child and never a pathname.
    pub wav_handle: u64,
    pub geometry: WavGeometry,
    pub start_frame: u64,
    pub end_frame: u64,
    pub wav_column: u16,
    pub source_channel: u16,
    pub gain_bits: u64,
    pub kind: JobKind,
    pub memory_budget_bytes: u64,
}

impl Request {
    pub fn validate(&self) -> Result<(), Failure> {
        let gain = f64::from_bits(self.gain_bits);
        if self.version != PROTOCOL_VERSION
            || self.job_id.len() != 32
            || !self.job_id.bytes().all(|value| value.is_ascii_hexdigit())
            || self.wav_handle == 0
            || self.wav_handle == u64::MAX
            || self.geometry.file_bytes < 44
            || self.geometry.sample_rate == 0
            || self.geometry.channels == 0
            || self.geometry.channels > 256
            || self.wav_column >= self.geometry.channels
            || self.start_frame >= self.end_frame
            || self.end_frame > self.geometry.frames
            || !gain.is_finite()
            || gain == 0.0
            || self.memory_budget_bytes == 0
            || self.memory_budget_bytes > MAX_WORKSPACE_BYTES
        {
            return Err(Failure::InvalidRequest);
        }
        Ok(())
    }
}

/// JSON cannot represent IEEE infinities. Digital silence has a distinct
/// value so it cannot be confused with a missing/invalid result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Level {
    Finite { db: f64 },
    NegativeInfinity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    Capacity,
    NumericalInstability,
    AmbiguousSpectrum,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    InvalidRequest,
    InvalidWav,
    GeometryMismatch,
    SourceRead,
    NonFiniteSample,
    CalibrationOverflow,
    AllocationFailed,
    AlgorithmContract,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidRequest => "invalid DSP request",
            Self::InvalidWav => "invalid or unsupported WAV",
            Self::GeometryMismatch => "WAV geometry differs from the frozen request",
            Self::SourceRead => "WAV reading failed",
            Self::NonFiniteSample => "WAV contains a non-finite selected sample",
            Self::CalibrationOverflow => "calibration produced a non-finite sample",
            Self::AllocationFailed => "cannot allocate the DSP input buffer",
            Self::AlgorithmContract => "DSP result violated its contract",
        })
    }
}

impl std::fmt::Display for UnavailableReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Capacity => "the complete window exceeds the DSP resource budget",
            Self::NumericalInstability => "the complete-window result is numerically unstable",
            Self::AmbiguousSpectrum => "the complete-window spectrum is numerically ambiguous",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    Leq {
        level: Level,
    },
    Vibration {
        dominant_frequency_hz: Option<f64>,
        low_frequency_energy_share: f64,
    },
    Unavailable {
        reason: UnavailableReason,
    },
    Failed {
        reason: Failure,
    },
    Cancelled,
}

/// The full bounded request is echoed so the parent can bind a response to the
/// exact job, inherited handle, geometry, interval, column and gain bits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub request: Request,
    pub outcome: Outcome,
}

impl Response {
    pub fn validate_for(&self, expected: &Request) -> Result<(), Failure> {
        if &self.request != expected || expected.validate().is_err() {
            return Err(Failure::AlgorithmContract);
        }
        let frames = expected.end_frame - expected.start_frame;
        let within_budget = || {
            workspace(expected.kind, frames)
                .is_some_and(|bytes| bytes <= expected.memory_budget_bytes)
        };
        let valid = match (&self.outcome, expected.kind) {
            (
                Outcome::Leq {
                    level: Level::Finite { db },
                },
                JobKind::ALeq | JobKind::CLeq,
            ) => db.is_finite() && within_budget(),
            (
                Outcome::Leq {
                    level: Level::NegativeInfinity,
                },
                JobKind::ALeq | JobKind::CLeq,
            ) => within_budget(),
            (
                Outcome::Vibration {
                    dominant_frequency_hz,
                    low_frequency_energy_share,
                },
                JobKind::VibrationSpectrum,
            ) => {
                low_frequency_energy_share.is_finite()
                    && (0.0..=1.0).contains(low_frequency_energy_share)
                    && (dominant_frequency_hz.is_some() || *low_frequency_energy_share == 0.0)
                    && within_budget()
                    && dominant_frequency_hz.is_none_or(|value| {
                        // The legacy rfftfreq calculation can put the final
                        // bin one f64 ULP above mathematical Nyquist. Derive
                        // the exact same grid ceiling rather than clamping it.
                        let ceiling = (frames >= 2)
                            .then_some(frames)
                            .and_then(|frames| frames.checked_mul(4))
                            .and_then(u64::checked_next_power_of_two)
                            .map(|nfft| {
                                (nfft / 2) as f64
                                    * (1.0
                                        / (nfft as f64
                                            * (1.0 / f64::from(expected.geometry.sample_rate))))
                            });
                        value.is_finite()
                            && value > 0.0
                            && ceiling
                                .is_some_and(|ceiling| ceiling.is_finite() && value <= ceiling)
                    })
            }
            (Outcome::Unavailable { .. } | Outcome::Failed { .. } | Outcome::Cancelled, _) => true,
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err(Failure::AlgorithmContract)
        }
    }
}

/// Read one newline-terminated JSON value without allocating beyond the
/// message limit. Bytes after the first newline are not interpreted as a
/// second job; a child handles exactly one request in its lifetime.
fn read_line_bounded(reader: &mut impl BufRead) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "missing protocol newline",
            ));
        }
        let newline = bytes.iter().position(|&byte| byte == b'\n');
        let take = newline.unwrap_or(bytes.len());
        // Reserve one byte for the required newline, matching the launcher.
        if output
            .len()
            .checked_add(take)
            .is_none_or(|length| length >= MAX_MESSAGE_BYTES)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "protocol message exceeds limit",
            ));
        }
        output
            .try_reserve_exact(take)
            .map_err(|_| io::Error::other("cannot allocate protocol message"))?;
        output.extend_from_slice(&bytes[..take]);
        let consumed = take + usize::from(newline.is_some());
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(output);
        }
    }
}

pub fn read_request(reader: &mut impl BufRead) -> io::Result<Request> {
    let bytes = read_line_bounded(reader)?;
    let request: Request = serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid DSP request"))?;
    request
        .validate()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid DSP request"))?;
    Ok(request)
}

pub fn read_response(reader: &mut impl BufRead, expected: &Request) -> io::Result<Response> {
    let bytes = read_line_bounded(reader)?;
    let response: Response = serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid DSP response"))?;
    response.validate_for(expected).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "DSP response does not match request",
        )
    })?;
    Ok(response)
}

fn write_line<T: Serialize>(writer: &mut impl Write, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "cannot serialize DSP message"))?;
    if bytes.len() >= MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "protocol message exceeds limit",
        ));
    }
    writer.write_all(&bytes)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

pub fn write_request(writer: &mut impl Write, request: &Request) -> io::Result<()> {
    request
        .validate()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid DSP request"))?;
    write_line(writer, request)
}

pub fn write_response(writer: &mut impl Write, response: &Response) -> io::Result<()> {
    response
        .validate_for(&response.request)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid DSP response"))?;
    write_line(writer, response)
}

fn read_error(error: WavStreamError) -> Outcome {
    match error {
        WavStreamError::NonFiniteSample => Outcome::Failed {
            reason: Failure::NonFiniteSample,
        },
        WavStreamError::Io(_) => Outcome::Failed {
            reason: Failure::SourceRead,
        },
        _ => Outcome::Failed {
            reason: Failure::InvalidWav,
        },
    }
}

fn dsp_error(error: crate::dsp::DspError) -> Outcome {
    use crate::dsp::DspError;
    match error {
        DspError::Cancelled => Outcome::Cancelled,
        DspError::AllocationFailed => Outcome::Failed {
            reason: Failure::AllocationFailed,
        },
        DspError::NonFiniteSample => Outcome::Failed {
            reason: Failure::NonFiniteSample,
        },
        DspError::NumericalInstability => Outcome::Unavailable {
            reason: UnavailableReason::NumericalInstability,
        },
        DspError::InvalidFftSize => Outcome::Unavailable {
            reason: UnavailableReason::Capacity,
        },
        _ => Outcome::Failed {
            reason: Failure::AlgorithmContract,
        },
    }
}

fn vibration_error(error: crate::vibration::VibrationError) -> Outcome {
    use crate::vibration::VibrationError;
    match error {
        VibrationError::Cancelled => Outcome::Cancelled,
        VibrationError::AllocationFailed => Outcome::Failed {
            reason: Failure::AllocationFailed,
        },
        VibrationError::NonFiniteSample => Outcome::Failed {
            reason: Failure::NonFiniteSample,
        },
        VibrationError::AmbiguousSpectrum => Outcome::Unavailable {
            reason: UnavailableReason::AmbiguousSpectrum,
        },
        VibrationError::NumericalInstability => Outcome::Unavailable {
            reason: UnavailableReason::NumericalInstability,
        },
        VibrationError::InputTooLong | VibrationError::FftTooLarge => Outcome::Unavailable {
            reason: UnavailableReason::Capacity,
        },
        _ => Outcome::Failed {
            reason: Failure::AlgorithmContract,
        },
    }
}

fn workspace(kind: JobKind, frames: u64) -> Option<u64> {
    match kind {
        JobKind::ALeq | JobKind::CLeq => {
            crate::record_analysis::weighted_leq::isolated_workspace_bytes(frames)
        }
        JobKind::VibrationSpectrum => crate::vibration::isolated_frequency_workspace_bytes(frames),
    }
}

fn calculate(kind: JobKind, samples: &[f64], rate: f64, cancelled: &impl Fn() -> bool) -> Outcome {
    match kind {
        JobKind::ALeq | JobKind::CLeq => {
            let weighting = if kind == JobKind::ALeq { "A" } else { "C" };
            match crate::record_analysis::weighted_leq::compute_isolated(
                samples, rate, weighting, cancelled,
            ) {
                Ok(db) if db == f64::NEG_INFINITY => Outcome::Leq {
                    level: Level::NegativeInfinity,
                },
                Ok(db) if db.is_finite() => Outcome::Leq {
                    level: Level::Finite { db },
                },
                Ok(_) => Outcome::Failed {
                    reason: Failure::AlgorithmContract,
                },
                Err(error) => dsp_error(error),
            }
        }
        JobKind::VibrationSpectrum => {
            match crate::vibration::frequency_summary_isolated(samples, rate, cancelled) {
                Ok(Some(summary)) => Outcome::Vibration {
                    dominant_frequency_hz: summary.dominant_frequency_hz,
                    low_frequency_energy_share: summary.low_frequency_energy_share,
                },
                Ok(None) => Outcome::Failed {
                    reason: Failure::AlgorithmContract,
                },
                Err(error) => vibration_error(error),
            }
        }
    }
}

/// Execute one job from a caller-supplied, already pinned WAV source. The
/// parent must keep its identity/share guard alive and ensure this reader has
/// an independent file cursor. Each read is bounded to at most 64 KiB of WAV
/// data, gain is applied once, and no partial result is returned on error.
pub fn execute(
    request: Request,
    source: impl Read + Seek,
    cancelled: &impl Fn() -> bool,
) -> Response {
    execute_with(
        request,
        source,
        cancelled,
        workspace,
        |kind, samples, rate| calculate(kind, samples, rate, cancelled),
    )
}

fn execute_with<R, E, C>(
    request: Request,
    mut source: R,
    cancelled: &impl Fn() -> bool,
    estimate: E,
    compute: C,
) -> Response
where
    R: Read + Seek,
    E: FnOnce(JobKind, u64) -> Option<u64>,
    C: FnOnce(JobKind, &[f64], f64) -> Outcome,
{
    let outcome = (|| -> Outcome {
        if request.validate().is_err() {
            return Outcome::Failed {
                reason: Failure::InvalidRequest,
            };
        }
        if cancelled() {
            return Outcome::Cancelled;
        }
        let actual_size = match source.seek(SeekFrom::End(0)) {
            Ok(length) => length,
            Err(_) => {
                return Outcome::Failed {
                    reason: Failure::SourceRead,
                }
            }
        };
        if actual_size != request.geometry.file_bytes {
            return Outcome::Failed {
                reason: Failure::GeometryMismatch,
            };
        }
        let mut wav = match WavStream::open(source) {
            Ok(wav) => wav,
            Err(error) => return read_error(error),
        };
        if WavGeometry::from_info(wav.info(), actual_size) != request.geometry {
            return Outcome::Failed {
                reason: Failure::GeometryMismatch,
            };
        }
        let frames = request.end_frame - request.start_frame;
        let Some(workspace_bytes) = estimate(request.kind, frames) else {
            return Outcome::Unavailable {
                reason: UnavailableReason::Capacity,
            };
        };
        let Some(input_bytes) = frames.checked_mul(std::mem::size_of::<f64>() as u64) else {
            return Outcome::Unavailable {
                reason: UnavailableReason::Capacity,
            };
        };
        if workspace_bytes < input_bytes {
            return Outcome::Failed {
                reason: Failure::AlgorithmContract,
            };
        }
        if workspace_bytes > request.memory_budget_bytes {
            return Outcome::Unavailable {
                reason: UnavailableReason::Capacity,
            };
        }
        let Ok(count) = usize::try_from(frames) else {
            return Outcome::Unavailable {
                reason: UnavailableReason::Capacity,
            };
        };
        let mut samples = Vec::<f64>::new();
        if samples.try_reserve_exact(count).is_err() {
            return Outcome::Failed {
                reason: Failure::AllocationFailed,
            };
        }
        // The estimate includes count*f64; charge any unexpected Vec capacity
        // rounding as well. Allocator and process overhead remain Job limits.
        let extra = samples
            .capacity()
            .saturating_sub(count)
            .checked_mul(std::mem::size_of::<f64>())
            .and_then(|bytes| u64::try_from(bytes).ok());
        if extra
            .and_then(|bytes| workspace_bytes.checked_add(bytes))
            .is_none_or(|bytes| bytes > request.memory_budget_bytes)
        {
            return Outcome::Unavailable {
                reason: UnavailableReason::Capacity,
            };
        }
        if let Err(error) = wav.seek_frame(request.start_frame) {
            return read_error(error);
        }
        let gain = f64::from_bits(request.gain_bits);
        let mut block = [0.0_f64; DECODE_FRAMES];
        while wav.frames_read() < request.end_frame {
            if cancelled() {
                return Outcome::Cancelled;
            }
            let want = (request.end_frame - wav.frames_read()).min(DECODE_FRAMES as u64) as usize;
            let read = match wav.read_channel(request.wav_column, &mut block[..want]) {
                Ok(0) => {
                    return Outcome::Failed {
                        reason: Failure::SourceRead,
                    }
                }
                Ok(read) => read,
                Err(error) => return read_error(error),
            };
            for &raw in &block[..read] {
                let value = raw * gain;
                if !value.is_finite() {
                    return Outcome::Failed {
                        reason: Failure::CalibrationOverflow,
                    };
                }
                samples.push(value);
            }
        }
        if samples.len() != count {
            return Outcome::Failed {
                reason: Failure::AlgorithmContract,
            };
        }
        if cancelled() {
            return Outcome::Cancelled;
        }
        let result = compute(
            request.kind,
            &samples,
            f64::from(request.geometry.sample_rate),
        );
        if cancelled() {
            return Outcome::Cancelled;
        }
        result
    })();
    let response = Response { request, outcome };
    if response.request.validate().is_ok() && response.validate_for(&response.request).is_err() {
        Response {
            request: response.request,
            outcome: Outcome::Failed {
                reason: Failure::AlgorithmContract,
            },
        }
    } else {
        response
    }
}

/// Private CLI mode only. The launcher must whitelist this dedicated handle
/// and keep the original pinned file alive. The inherited handle is consumed
/// exactly once, after it has been checked as a non-standard disk handle.
#[cfg(windows)]
pub fn run_child() -> io::Result<()> {
    use std::fs::File;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_DISK};
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    let request = read_request(&mut io::BufReader::new(stdin.lock()))?;
    let raw = usize::try_from(request.wav_handle)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid WAV handle"))?;
    if raw == 0
        || raw == usize::MAX
        || [
            stdin.as_raw_handle(),
            stdout.as_raw_handle(),
            stderr.as_raw_handle(),
        ]
        .iter()
        .any(|&standard| standard as usize == raw)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid WAV handle",
        ));
    }
    let handle = raw as *mut std::ffi::c_void;
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WAV handle is not a disk file",
        ));
    }
    // SAFETY: the private launcher transfers ownership of exactly this
    // inherited handle to the child; it is distinct from standard handles.
    let source = unsafe { File::from_raw_handle(handle) };
    if !source.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WAV handle is not a regular file",
        ));
    }
    let response = execute(request, source, &|| false);
    write_response(&mut stdout.lock(), &response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::{Cursor, ErrorKind};

    fn wav(samples: &[f32], channels: u16, rf64: bool) -> Vec<u8> {
        assert!(!samples.is_empty() && samples.len() % usize::from(channels) == 0);
        let data_len = samples.len() as u64 * 4;
        let frames = samples.len() as u64 / u64::from(channels);
        let total = 44 + data_len + if rf64 { 36 } else { 0 };
        let mut out = Vec::new();
        out.extend_from_slice(if rf64 { b"RF64" } else { b"RIFF" });
        out.extend_from_slice(&(if rf64 { u32::MAX } else { (total - 8) as u32 }).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        if rf64 {
            out.extend_from_slice(b"ds64");
            out.extend_from_slice(&28u32.to_le_bytes());
            out.extend_from_slice(&(total - 8).to_le_bytes());
            out.extend_from_slice(&data_len.to_le_bytes());
            out.extend_from_slice(&frames.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&3u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&48_000u32.to_le_bytes());
        out.extend_from_slice(&(48_000u32 * u32::from(channels) * 4).to_le_bytes());
        out.extend_from_slice(&(channels * 4).to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(if rf64 { u32::MAX } else { data_len as u32 }).to_le_bytes());
        for sample in samples {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        assert_eq!(out.len() as u64, total);
        out
    }

    fn request(bytes: &[u8], kind: JobKind) -> Request {
        let info = WavStream::open(Cursor::new(bytes)).unwrap().info();
        Request {
            version: PROTOCOL_VERSION,
            job_id: "0123456789abcdef0123456789abcdef".into(),
            wav_handle: 42,
            geometry: WavGeometry::from_info(info, bytes.len() as u64),
            start_frame: 1,
            end_frame: info.frames,
            wav_column: 1,
            source_channel: 7,
            gain_bits: 2.0_f64.to_bits(),
            kind,
            memory_budget_bytes: 64 * 1024 * 1024,
        }
    }

    fn small_stereo() -> Vec<u8> {
        wav(&[99.0, 1.0, 98.0, -0.5, 97.0, 0.25, 96.0, -1.0], 2, false)
    }

    fn wav_f64(samples: &[f64], channels: u16) -> Vec<u8> {
        let data_len = samples.len() * 8;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36u32 + data_len as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&3u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&48_000u32.to_le_bytes());
        out.extend_from_slice(&(48_000u32 * u32::from(channels) * 8).to_le_bytes());
        out.extend_from_slice(&(channels * 8).to_le_bytes());
        out.extend_from_slice(&64u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data_len as u32).to_le_bytes());
        for sample in samples {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    #[test]
    fn typed_request_response_roundtrip_and_unambiguous_digital_silence() {
        let request = request(&small_stereo(), JobKind::ALeq);
        let mut encoded = Vec::new();
        write_request(&mut encoded, &request).unwrap();
        assert_eq!(read_request(&mut Cursor::new(&encoded)).unwrap(), request);
        let response = Response {
            request: request.clone(),
            outcome: Outcome::Leq {
                level: Level::NegativeInfinity,
            },
        };
        let mut bytes = Vec::new();
        write_response(&mut bytes, &response).unwrap();
        assert_eq!(
            read_response(&mut Cursor::new(&bytes), &request).unwrap(),
            response
        );
        assert!(String::from_utf8(bytes)
            .unwrap()
            .contains("negative_infinity"));
        let mut mismatched = response.clone();
        mismatched.request.source_channel += 1;
        assert!(mismatched.validate_for(&request).is_err());
        mismatched = response.clone();
        mismatched.request.gain_bits = (-2.0_f64).to_bits();
        assert!(mismatched.validate_for(&request).is_err());
        mismatched = response;
        mismatched.outcome = Outcome::Vibration {
            dominant_frequency_hz: Some(100.0),
            low_frequency_energy_share: 0.5,
        };
        assert!(mismatched.validate_for(&request).is_err());
    }

    #[test]
    fn bounded_framing_rejects_oversize_missing_newline_unknown_fields_and_bad_ids() {
        assert_eq!(
            read_request(&mut Cursor::new(vec![b'x'; MAX_MESSAGE_BYTES + 1]))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(
            read_request(&mut Cursor::new(b"{}".as_slice()))
                .unwrap_err()
                .kind(),
            ErrorKind::UnexpectedEof
        );
        let request = request(&small_stereo(), JobKind::ALeq);
        let mut json = serde_json::to_value(&request).unwrap();
        json["unexpected"] = serde_json::json!(true);
        let mut bytes = serde_json::to_vec(&json).unwrap();
        bytes.push(b'\n');
        assert_eq!(
            read_request(&mut Cursor::new(bytes)).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        for bad in ["", "not_hex_123456789012345678901234", "123"] {
            let mut invalid = request.clone();
            invalid.job_id = bad.into();
            assert!(invalid.validate().is_err());
        }
        let mut invalid = request;
        for gain in [0.0, -0.0, f64::NAN, f64::INFINITY] {
            invalid.gain_bits = gain.to_bits();
            assert!(invalid.validate().is_err());
        }
    }

    #[test]
    fn selects_exact_pinned_wav_column_window_and_applies_gain_once() {
        for rf64 in [false, true] {
            let samples = [99.0, 1.0, 98.0, -0.5, 97.0, 0.25, 96.0, -1.0];
            let bytes = wav(&samples, 2, rf64);
            let request = request(&bytes, JobKind::CLeq);
            let observed = Cell::new(false);
            let response = execute_with(
                request.clone(),
                Cursor::new(bytes),
                &|| false,
                |_, frames| Some(frames * 8),
                |kind, mono, rate| {
                    observed.set(true);
                    assert_eq!(kind, JobKind::CLeq);
                    assert_eq!(rate, 48_000.0);
                    assert_eq!(mono, &[-1.0, 0.5, -2.0]);
                    Outcome::Leq {
                        level: Level::Finite { db: 42.5 },
                    }
                },
            );
            assert!(observed.get());
            assert_eq!(response.request.source_channel, 7);
            assert_eq!(response.request.wav_column, 1);
            assert_eq!(response.request.start_frame, 1);
            assert_eq!(
                response.outcome,
                Outcome::Leq {
                    level: Level::Finite { db: 42.5 }
                }
            );
            response.validate_for(&request).unwrap();
        }
    }

    #[test]
    fn float64_samples_preserve_original_bits_with_identity_gain() {
        let selected = [
            f64::from_bits(1.0_f64.to_bits() + 1),
            -0.0,
            f64::MIN_POSITIVE,
        ];
        let bytes = wav_f64(&[9.0, selected[0], 8.0, selected[1], 7.0, selected[2]], 2);
        let mut request = request(&bytes, JobKind::ALeq);
        request.start_frame = 0;
        request.gain_bits = 1.0_f64.to_bits();
        let response = execute_with(
            request,
            Cursor::new(bytes),
            &|| false,
            |_, n| Some(n * 8),
            |_, samples, _| {
                assert_eq!(
                    samples
                        .iter()
                        .map(|value| value.to_bits())
                        .collect::<Vec<_>>(),
                    selected
                        .iter()
                        .map(|value| value.to_bits())
                        .collect::<Vec<_>>()
                );
                Outcome::Leq {
                    level: Level::Finite { db: 0.0 },
                }
            },
        );
        assert_eq!(
            response.outcome,
            Outcome::Leq {
                level: Level::Finite { db: 0.0 }
            }
        );
    }

    #[test]
    fn geometry_mismatch_capacity_and_nonfinite_never_run_algorithm() {
        let bytes = small_stereo();
        let request = request(&bytes, JobKind::ALeq);
        let never = |_: JobKind, _: &[f64], _: f64| -> Outcome { panic!("algorithm must not run") };
        let mut wrong = request.clone();
        wrong.geometry.file_bytes += 1;
        assert_eq!(
            execute_with(
                wrong,
                Cursor::new(&bytes),
                &|| false,
                |_, n| Some(n * 8),
                never
            )
            .outcome,
            Outcome::Failed {
                reason: Failure::GeometryMismatch
            }
        );
        let mut wrong = request.clone();
        wrong.geometry.channels = 3;
        assert_eq!(
            execute_with(
                wrong,
                Cursor::new(&bytes),
                &|| false,
                |_, n| Some(n * 8),
                never
            )
            .outcome,
            Outcome::Failed {
                reason: Failure::GeometryMismatch
            }
        );
        assert_eq!(
            execute_with(
                request.clone(),
                Cursor::new(&bytes),
                &|| false,
                |_, _| None,
                never
            )
            .outcome,
            Outcome::Unavailable {
                reason: UnavailableReason::Capacity
            }
        );
        assert_eq!(
            execute_with(
                request.clone(),
                Cursor::new(&bytes),
                &|| false,
                |_, n| Some(n * 8 - 1),
                never
            )
            .outcome,
            Outcome::Failed {
                reason: Failure::AlgorithmContract
            }
        );
        let mut malformed = bytes.clone();
        malformed[0] = b'X';
        assert_eq!(
            execute_with(
                request.clone(),
                Cursor::new(malformed),
                &|| false,
                |_, n| Some(n * 8),
                never
            )
            .outcome,
            Outcome::Failed {
                reason: Failure::InvalidWav
            }
        );
        let nonfinite = wav(&[0.0, 1.0, 0.0, f32::NAN], 2, false);
        let mut nonfinite_request = request.clone();
        nonfinite_request.geometry = WavGeometry::from_info(
            WavStream::open(Cursor::new(&nonfinite)).unwrap().info(),
            nonfinite.len() as u64,
        );
        nonfinite_request.start_frame = 0;
        nonfinite_request.end_frame = 2;
        assert_eq!(
            execute_with(
                nonfinite_request,
                Cursor::new(nonfinite),
                &|| false,
                |_, n| Some(n * 8),
                never
            )
            .outcome,
            Outcome::Failed {
                reason: Failure::NonFiniteSample
            }
        );
        let mut overflow = request;
        overflow.gain_bits = f64::MAX.to_bits();
        overflow.wav_column = 0;
        assert_eq!(
            execute_with(
                overflow,
                Cursor::new(bytes),
                &|| false,
                |_, n| Some(n * 8),
                never
            )
            .outcome,
            Outcome::Failed {
                reason: Failure::CalibrationOverflow
            }
        );
    }

    #[test]
    fn cancellation_discards_partial_decoding_before_calculation() {
        let bytes = wav(&vec![0.5; 2 * 10_000], 2, false);
        let request = request(&bytes, JobKind::CLeq);
        let checks = Cell::new(0);
        let cancelled = || {
            let next = checks.get() + 1;
            checks.set(next);
            next >= 3
        };
        let response = execute_with(
            request,
            Cursor::new(bytes),
            &cancelled,
            |_, frames| Some(frames * 8),
            |_, _, _| panic!("cancelled job must not calculate"),
        );
        assert_eq!(response.outcome, Outcome::Cancelled);
    }

    struct FailingReader {
        inner: Cursor<Vec<u8>>,
        fail_at: u64,
    }
    impl Read for FailingReader {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let position = self.inner.position();
            if position >= self.fail_at {
                return Err(io::Error::other("injected data read failure"));
            }
            let permitted = usize::try_from(self.fail_at - position)
                .unwrap_or(usize::MAX)
                .min(output.len());
            self.inner.read(&mut output[..permitted])
        }
    }
    impl Seek for FailingReader {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.inner.seek(position)
        }
    }

    #[test]
    fn source_failure_after_valid_header_does_not_publish_partial_result() {
        let bytes = small_stereo();
        let request = request(&bytes, JobKind::CLeq);
        // The header and file length remain valid; fail inside the selected
        // second interleaved frame so this exercises bounded body reading.
        let source = FailingReader {
            inner: Cursor::new(bytes),
            fail_at: 56,
        };
        let response = execute_with(
            request,
            source,
            &|| false,
            |_, n| Some(n * 8),
            |_, _, _| panic!("a failed body read must not run DSP"),
        );
        assert_eq!(
            response.outcome,
            Outcome::Failed {
                reason: Failure::SourceRead
            }
        );
    }

    #[test]
    fn cancellation_after_calculation_suppresses_the_finished_value() {
        let bytes = small_stereo();
        let request = request(&bytes, JobKind::CLeq);
        let cancelled = Cell::new(false);
        let response = execute_with(
            request,
            Cursor::new(bytes),
            &|| cancelled.get(),
            |_, n| Some(n * 8),
            |_, _, _| {
                cancelled.set(true);
                Outcome::Leq {
                    level: Level::Finite { db: 42.0 },
                }
            },
        );
        assert_eq!(response.outcome, Outcome::Cancelled);
    }

    #[test]
    fn malformed_result_numbers_and_stale_echoes_are_rejected() {
        let request = request(&small_stereo(), JobKind::VibrationSpectrum);
        for (frequency, share) in [
            (Some(f64::NAN), 0.0),
            (Some(24_001.0), 0.0),
            (Some(0.0), 0.0),
            (None, -0.01),
            (None, 1.01),
            (None, 0.5),
            (None, f64::INFINITY),
        ] {
            let response = Response {
                request: request.clone(),
                outcome: Outcome::Vibration {
                    dominant_frequency_hz: frequency,
                    low_frequency_energy_share: share,
                },
            };
            assert!(response.validate_for(&request).is_err());
            assert!(write_response(&mut Vec::new(), &response).is_err());
        }
        let mut stale = Response {
            request: request.clone(),
            outcome: Outcome::Unavailable {
                reason: UnavailableReason::Capacity,
            },
        };
        stale.request.end_frame -= 1;
        let mut bytes = Vec::new();
        write_response(&mut bytes, &stale).unwrap();
        assert!(read_response(&mut Cursor::new(bytes), &request).is_err());
    }

    #[test]
    fn vibration_response_accepts_the_exact_legacy_grid_endpoint_with_reciprocal_rounding() {
        let mut bytes = wav(&[0.0, 1.0, 0.0, -1.0], 2, false);
        bytes[24..28].copy_from_slice(&1002u32.to_le_bytes());
        bytes[28..32].copy_from_slice(&(1002u32 * 2 * 4).to_le_bytes());
        let mut request = request(&bytes, JobKind::VibrationSpectrum);
        request.start_frame = 0;
        request.gain_bits = 1.0_f64.to_bits();
        let ceiling = 4.0_f64 * (1.0_f64 / (8.0_f64 * (1.0_f64 / 1002.0_f64)));
        assert!(ceiling > 501.0);
        let response = execute(request.clone(), Cursor::new(&bytes), &|| false);
        assert!(matches!(&response.outcome, Outcome::Vibration {
            dominant_frequency_hz:Some(value), low_frequency_energy_share
        } if *value == ceiling && (0.0..=1.0).contains(low_frequency_energy_share)));
        response.validate_for(&request).unwrap();
        let mut above = response;
        above.outcome = Outcome::Vibration {
            dominant_frequency_hz: Some(f64::from_bits(ceiling.to_bits() + 1)),
            low_frequency_energy_share: 0.0,
        };
        assert!(above.validate_for(&request).is_err());
    }

    #[test]
    fn successful_response_cannot_claim_an_unsupported_workspace_budget() {
        let bytes = small_stereo();
        let mut request = request(&bytes, JobKind::VibrationSpectrum);
        request.memory_budget_bytes = 1;
        let response = Response {
            request: request.clone(),
            outcome: Outcome::Vibration {
                dominant_frequency_hz: None,
                low_frequency_energy_share: 0.0,
            },
        };
        assert!(response.validate_for(&request).is_err());
        let unavailable = Response {
            request: request.clone(),
            outcome: Outcome::Unavailable {
                reason: UnavailableReason::Capacity,
            },
        };
        unavailable.validate_for(&request).unwrap();
    }

    #[test]
    fn production_helpers_match_direct_calculated_spectrum_and_silence() {
        let zeros = wav(&[0.0; 32], 2, false);
        let weighted = execute(request(&zeros, JobKind::ALeq), Cursor::new(&zeros), &|| {
            false
        });
        assert_eq!(
            weighted.outcome,
            Outcome::Leq {
                level: Level::NegativeInfinity
            }
        );
        let vibration = execute(
            request(&zeros, JobKind::VibrationSpectrum),
            Cursor::new(&zeros),
            &|| false,
        );
        assert_eq!(
            vibration.outcome,
            Outcome::Vibration {
                dominant_frequency_hz: None,
                low_frequency_energy_share: 0.0
            }
        );
    }

    #[test]
    fn actual_weighted_and_vibration_jobs_use_the_exact_selected_calibrated_window() {
        let mut interleaved = Vec::new();
        for index in 0..1300 {
            interleaved.push(99.0_f32);
            interleaved.push((((index * 7919) % 65521) as f32 - 32760.0) / 32768.0);
        }
        let bytes = wav(&interleaved, 2, false);
        for kind in [JobKind::ALeq, JobKind::CLeq, JobKind::VibrationSpectrum] {
            let mut request = request(&bytes, kind);
            request.start_frame = 117;
            request.end_frame = 1170;
            request.gain_bits = (-0.75_f64).to_bits();
            let expected: Vec<f64> = interleaved
                .chunks_exact(2)
                .skip(117)
                .take(1053)
                .map(|frame| f64::from(frame[1]) * -0.75)
                .collect();
            let direct = calculate(kind, &expected, 48_000.0, &|| false);
            let response = execute(request.clone(), Cursor::new(&bytes), &|| false);
            assert_eq!(response.outcome, direct, "{kind:?}");
            response.validate_for(&request).unwrap();
        }
    }
}
