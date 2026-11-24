//! Bounded, sequential WAV decoding for an offline playback worker.
//!
//! This module accepts an already-open `Read + Seek`; it never opens a path,
//! accesses a database, chooses an output device, or claims playback finished.
//! The caller must keep file identity/content stable and run disk reads off
//! capture and audio callbacks under the application's resource arbiter.
//!
//! RIFF and RF64 (zero-entry ds64 table) PCM integer containers of 1–8 bytes
//! and IEEE float32/64 are supported, including WAVEFORMATEXTENSIBLE. RIFX,
//! compressed codecs and RF64 extended size tables fail explicitly. Integer
//! samples are normalized to f64 for audio output; 64-bit integer conversion
//! can lose low bits. Float samples are not clipped. Non-finite float samples
//! fail instead of entering an output stream.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};

const MAX_CHUNKS: usize = 4096;
pub(crate) const MAX_CHANNELS: u16 = 256;
pub const MAX_READ_BYTES: usize = 64 * 1024;
const PCM_GUID: [u8; 16] = [1, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113];
const FLOAT_GUID: [u8; 16] = [3, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113];

#[derive(Debug)]
pub enum WavStreamError {
    Io(io::Error),
    Invalid(&'static str),
    Unsupported(&'static str),
    NonFiniteSample,
    InvalidOutputBuffer,
    ReaderFailed,
}
impl fmt::Display for WavStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "WAV read failed: {error}"),
            Self::Invalid(message) => write!(f, "invalid WAV: {message}"),
            Self::Unsupported(message) => write!(f, "unsupported WAV: {message}"),
            Self::NonFiniteSample => f.write_str("WAV contains a non-finite sample"),
            Self::InvalidOutputBuffer => {
                f.write_str("output buffer must contain whole nonempty frames")
            }
            Self::ReaderFailed => {
                f.write_str("WAV reader previously failed; reopen before retrying")
            }
        }
    }
}
impl std::error::Error for WavStreamError {}
impl From<io::Error> for WavStreamError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
type Result<T> = std::result::Result<T, WavStreamError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Riff,
    Rf64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Pcm,
    Float,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavInfo {
    pub container: Container,
    pub encoding: Encoding,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub valid_bits_per_sample: u16,
    pub bytes_per_sample: u16,
    pub channel_mask: Option<u32>,
    pub frames: u64,
}

struct Format {
    encoding: Encoding,
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
    valid_bits_per_sample: u16,
    bytes_per_sample: u16,
    channel_mask: Option<u32>,
    block_align: u16,
}

fn fixed<const N: usize>(reader: &mut impl Read) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}
fn le_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}
fn le_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("fixed header"))
}
fn le_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("fixed header"))
}

fn parse_format(reader: &mut impl Read, length: u64) -> Result<Format> {
    if length < 16 || length == 17 {
        return Err(WavStreamError::Invalid("incomplete fmt chunk"));
    }
    let base = fixed::<16>(reader)?;
    let tag = le_u16(&base, 0);
    let channels = le_u16(&base, 2);
    let sample_rate = le_u32(&base, 4);
    let byte_rate = le_u32(&base, 8);
    let block_align = le_u16(&base, 12);
    let bits = le_u16(&base, 14);
    let extra = if length >= 18 {
        u16::from_le_bytes(fixed::<2>(reader)?)
    } else {
        0
    };
    if length >= 18 && u64::from(extra) > length - 18 {
        return Err(WavStreamError::Invalid("invalid fmt extension length"));
    }
    if channels == 0 || sample_rate == 0 || block_align == 0 || block_align % channels != 0 {
        return Err(WavStreamError::Invalid(
            "invalid rate, channels or block alignment",
        ));
    }
    if channels > MAX_CHANNELS {
        return Err(WavStreamError::Unsupported("too many channels"));
    }
    let bytes_per_sample = block_align / channels;
    if !(1..=8).contains(&bytes_per_sample)
        || bits == 0
        || u32::from(bits) > u32::from(bytes_per_sample) * 8
    {
        return Err(WavStreamError::Unsupported(
            "unsupported PCM sample container",
        ));
    }
    if tag == 0xfffe && (bits % 8 != 0 || u32::from(bytes_per_sample) * 8 != u32::from(bits)) {
        return Err(WavStreamError::Invalid(
            "extensible container width mismatch",
        ));
    }
    if sample_rate.checked_mul(u32::from(block_align)) != Some(byte_rate) {
        return Err(WavStreamError::Invalid("inconsistent WAV byte rate"));
    }
    let (encoding, valid_bits, channel_mask) = match tag {
        1 => (Encoding::Pcm, bits, None),
        3 => (Encoding::Float, bits, None),
        0xfffe => {
            if extra < 22 || length < 40 {
                return Err(WavStreamError::Invalid("incomplete extensible fmt"));
            }
            let extension = fixed::<22>(reader)?;
            let valid = le_u16(&extension, 0);
            if valid == 0 || valid > bits {
                return Err(WavStreamError::Invalid("invalid valid-bits field"));
            }
            let encoding = if extension[6..22] == PCM_GUID {
                Encoding::Pcm
            } else if extension[6..22] == FLOAT_GUID {
                Encoding::Float
            } else {
                return Err(WavStreamError::Unsupported("unknown extensible subformat"));
            };
            (encoding, valid, Some(le_u32(&extension, 2)))
        }
        _ => return Err(WavStreamError::Unsupported("compressed or unknown format")),
    };
    match encoding {
        Encoding::Pcm if (bits <= 8) != (bytes_per_sample == 1) => {
            return Err(WavStreamError::Unsupported("unsupported PCM alignment"))
        }
        Encoding::Float
            if !matches!((bits, bytes_per_sample), (32, 4) | (64, 8)) || valid_bits != bits =>
        {
            return Err(WavStreamError::Unsupported(
                "unsupported floating-point format",
            ));
        }
        _ => {}
    }
    Ok(Format {
        encoding,
        sample_rate,
        channels,
        bits_per_sample: bits,
        valid_bits_per_sample: valid_bits,
        bytes_per_sample,
        channel_mask,
        block_align,
    })
}

pub struct WavRawLayout {
    pub info: WavInfo,
    pub fmt_bytes: Vec<u8>,
    pub data_start: u64,
    pub data_bytes: u64,
}

pub struct WavStream<R> {
    source: R,
    info: WavInfo,
    data_start: u64,
    block_align: usize,
    pcm_scale: f64,
    restore_develop_pcm16: bool,
    nonzero_padding_seen: bool,
    frames_read: u64,
    failed: bool,
    scratch: Vec<u8>,
}

impl<R: Read + Seek> WavStream<R> {
    /// Inspect bounded headers without scanning or allocating the audio body.
    pub fn open(source: R) -> Result<Self> {
        Self::open_with_layout(source, false).map(|(stream, _)| stream)
    }

    pub fn open_raw_layout(source: R) -> Result<(Self, WavRawLayout)> {
        let (stream, layout) = Self::open_with_layout(source, true)?;
        Ok((stream, layout.expect("raw layout requested")))
    }

    fn open_with_layout(mut source: R, keep_fmt: bool) -> Result<(Self, Option<WavRawLayout>)> {
        let size = source.seek(SeekFrom::End(0))?;
        if size < 44 {
            return Err(WavStreamError::Invalid("file is too short"));
        }
        source.seek(SeekFrom::Start(0))?;
        let header = fixed::<12>(&mut source)?;
        if &header[8..12] != b"WAVE" {
            return Err(WavStreamError::Invalid("not a WAVE file"));
        }
        let container = match &header[..4] {
            b"RIFF" => Container::Riff,
            b"RF64" => Container::Rf64,
            b"RIFX" => return Err(WavStreamError::Unsupported("big-endian RIFX")),
            _ => return Err(WavStreamError::Invalid("not a RIFF/RF64 file")),
        };
        let declared = le_u32(&header, 4);
        if container == Container::Riff && u64::from(declared) + 8 != size {
            return Err(WavStreamError::Invalid("RIFF file length mismatch"));
        }
        if container == Container::Rf64 && declared != u32::MAX {
            return Err(WavStreamError::Invalid("RF64 size marker missing"));
        }
        let (mut position, mut chunks) = (12u64, 0usize);
        let mut ds64: Option<(u64, u64)> = None;
        let mut format: Option<Format> = None;
        let mut fmt_bytes: Option<Vec<u8>> = None;
        let mut data: Option<(u64, u64)> = None;
        let mut fact: Option<u32> = None;
        while position < size {
            chunks += 1;
            if chunks > MAX_CHUNKS {
                return Err(WavStreamError::Unsupported("too many chunks"));
            }
            if size - position < 8 {
                return Err(WavStreamError::Invalid("truncated chunk header"));
            }
            source.seek(SeekFrom::Start(position))?;
            let chunk = fixed::<8>(&mut source)?;
            let kind = &chunk[..4];
            let raw_length = le_u32(&chunk, 4);
            if container == Container::Rf64 && position == 12 && kind != b"ds64" {
                return Err(WavStreamError::Invalid("RF64 ds64 must be first"));
            }
            let length = if raw_length == u32::MAX {
                if container != Container::Rf64 || kind != b"data" {
                    return Err(WavStreamError::Unsupported(
                        "extended size for non-data chunk",
                    ));
                }
                ds64.ok_or(WavStreamError::Invalid("RF64 ds64 missing"))?.0
            } else {
                u64::from(raw_length)
            };
            let start = position
                .checked_add(8)
                .ok_or(WavStreamError::Invalid("chunk offset overflow"))?;
            let end = start
                .checked_add(length)
                .ok_or(WavStreamError::Invalid("chunk length overflow"))?;
            if end > size {
                return Err(WavStreamError::Invalid("truncated chunk"));
            }
            match kind {
                b"ds64" => {
                    if container != Container::Rf64
                        || ds64.is_some()
                        || position != 12
                        || length < 28
                    {
                        return Err(WavStreamError::Invalid("invalid ds64 chunk"));
                    }
                    let info = fixed::<28>(&mut source)?;
                    let riff_size = le_u64(&info, 0);
                    let data_size = le_u64(&info, 8);
                    let sample_count = le_u64(&info, 16);
                    let table_count = le_u32(&info, 24);
                    if riff_size.checked_add(8) != Some(size) {
                        return Err(WavStreamError::Invalid("RF64 file length mismatch"));
                    }
                    if table_count != 0 {
                        return Err(WavStreamError::Unsupported("RF64 extended size table"));
                    }
                    ds64 = Some((data_size, sample_count));
                }
                b"fmt " => {
                    if format.is_some() {
                        return Err(WavStreamError::Invalid("multiple fmt chunks"));
                    }
                    if keep_fmt {
                        let read_len = usize::try_from(length.min(65553))
                            .map_err(|_| WavStreamError::Invalid("invalid fmt chunk size"))?;
                        let mut buf = vec![0u8; read_len];
                        source.read_exact(&mut buf)?;
                        let mut cursor = std::io::Cursor::new(&buf);
                        format = Some(parse_format(&mut cursor, length)?);
                        fmt_bytes = Some(buf);
                    } else {
                        format = Some(parse_format(&mut source, length)?);
                    }
                }
                b"data" => {
                    if data.is_some() || length == 0 {
                        return Err(WavStreamError::Invalid("empty or duplicate data chunk"));
                    }
                    if container == Container::Rf64 && ds64.is_none_or(|entry| entry.0 != length) {
                        return Err(WavStreamError::Invalid("RF64 data length mismatch"));
                    }
                    data = Some((start, length));
                }
                b"fact" => {
                    if fact.is_some() || length < 4 {
                        return Err(WavStreamError::Invalid("invalid fact chunk"));
                    }
                    fact = Some(u32::from_le_bytes(fixed::<4>(&mut source)?));
                }
                _ => {}
            }
            let padded = end
                .checked_add(length & 1)
                .ok_or(WavStreamError::Invalid("chunk padding overflow"))?;
            position = if padded <= size {
                padded
            } else if kind == b"data" && end == size {
                end
            } else {
                return Err(WavStreamError::Invalid("truncated chunk padding"));
            };
        }
        let format = format.ok_or(WavStreamError::Invalid("fmt chunk missing"))?;
        let (data_start, data_bytes) = data.ok_or(WavStreamError::Invalid("data chunk missing"))?;
        if data_bytes % u64::from(format.block_align) != 0 {
            return Err(WavStreamError::Invalid("partial audio frame"));
        }
        let frames = data_bytes / u64::from(format.block_align);
        if frames == 0
            || fact.is_some_and(|value| {
                u64::from(value) != frames
                    && !(container == Container::Rf64
                        && value == u32::MAX
                        && frames > u64::from(u32::MAX))
            })
            || ds64.is_some_and(|entry| entry.1 != frames)
        {
            return Err(WavStreamError::Invalid("inconsistent frame count"));
        }
        source.seek(SeekFrom::Start(data_start))?;
        let pcm_scale = if format.bytes_per_sample == 1 {
            1.0 / 128.0
        } else {
            2.0_f64.powi(-((usize::from(format.bytes_per_sample) * 8 - 1) as i32))
        };
        let info = WavInfo {
            container,
            encoding: format.encoding,
            sample_rate: format.sample_rate,
            channels: format.channels,
            bits_per_sample: format.bits_per_sample,
            valid_bits_per_sample: format.valid_bits_per_sample,
            bytes_per_sample: format.bytes_per_sample,
            channel_mask: format.channel_mask,
            frames,
        };
        let layout = keep_fmt.then(|| WavRawLayout {
            info,
            fmt_bytes: fmt_bytes.expect("fmt parsed"),
            data_start,
            data_bytes,
        });
        Ok((
            Self {
                source,
                info,
                data_start,
                block_align: usize::from(format.block_align),
                pcm_scale,
                restore_develop_pcm16: false,
                nonzero_padding_seen: false,
                frames_read: 0,
                failed: false,
                scratch: Vec::new(),
            },
            layout,
        ))
    }

    pub fn info(&self) -> WavInfo {
        self.info
    }

    /// The develop captured-WAV writer quantizes positive and negative PCM16
    /// against different full scales. Restore that convention only for its
    /// verified recording path, including independent prefix decoders.
    pub(crate) fn restore_develop_pcm16_scale(&mut self) -> Result<()> {
        if self.info.encoding != Encoding::Pcm
            || self.info.bits_per_sample != 16
            || self.info.valid_bits_per_sample != 16
            || self.info.bytes_per_sample != 2
        {
            return Err(WavStreamError::Unsupported(
                "develop recording must be PCM16",
            ));
        }
        self.restore_develop_pcm16 = true;
        Ok(())
    }

    #[cfg(windows)]
    pub(crate) fn get_ref(&self) -> &R {
        &self.source
    }

    /// Borrow original file bytes and restore the decoder's exact cursor.
    #[cfg(windows)]
    pub(crate) fn with_raw_source<T>(&mut self, action: impl FnOnce(&mut R) -> T) -> Result<T> {
        if self.failed {
            return Err(WavStreamError::ReaderFailed);
        }
        let position = self.source.stream_position()?;
        let result = action(&mut self.source);
        if let Err(error) = self.source.seek(SeekFrom::Start(position)) {
            self.failed = true;
            return Err(error.into());
        }
        Ok(result)
    }

    pub fn frames_read(&self) -> u64 {
        self.frames_read
    }

    /// Set the sequential decoder's position to a frame in this data chunk.
    /// EOF is a valid position. A failed seek poisons the reader like a failed read.
    pub(crate) fn seek_frame(&mut self, frame: u64) -> Result<()> {
        if self.failed {
            return Err(WavStreamError::ReaderFailed);
        }
        if frame > self.info.frames {
            return Err(WavStreamError::Invalid("frame position beyond audio data"));
        }
        // Header validation proved this complete data chunk is inside the file.
        let offset = self.data_start + frame * self.block_align as u64;
        if let Err(error) = self.source.seek(SeekFrom::Start(offset)) {
            self.failed = true;
            return Err(WavStreamError::Io(error));
        }
        self.frames_read = frame;
        Ok(())
    }

    /// Run an optional prefix scan on this pinned source. Its decoder has
    /// its own fault state, and the original sequential position is restored.
    pub(crate) fn with_prefix_cursor<T>(
        &mut self,
        scan: impl FnOnce(&mut WavStream<&mut R>) -> T,
    ) -> Result<T> {
        let previous_frame = self.frames_read;
        self.seek_frame(0)?;
        let result = scan(&mut WavStream {
            source: &mut self.source,
            info: self.info,
            data_start: self.data_start,
            block_align: self.block_align,
            pcm_scale: self.pcm_scale,
            restore_develop_pcm16: self.restore_develop_pcm16,
            nonzero_padding_seen: false,
            frames_read: 0,
            failed: false,
            scratch: Vec::new(),
        });
        self.seek_frame(previous_frame)?;
        Ok(result)
    }
    /// True once a successfully decoded PCM sample contained nonzero bits
    /// below its declared precision. Samples are still preserved exactly as
    /// SciPy reads them; this is a diagnostic, not a mask or a failure.
    pub fn nonzero_padding_seen(&self) -> bool {
        self.nonzero_padding_seen
    }

    /// Decode at most 64 KiB of interleaved data. Returns whole frames, or 0
    /// only at EOF. A read/decode failure poisons the reader; reopen to retry.
    /// The output is unchanged on an error and is not clipped or reordered.
    pub fn read_frames(&mut self, output: &mut [f64]) -> Result<usize> {
        self.read_samples(output, None)
    }

    /// Decode one original WAV column, retaining the same bounded read size
    /// and frame cursor as interleaved reads.
    pub(crate) fn read_channel(&mut self, channel: u16, output: &mut [f64]) -> Result<usize> {
        if channel >= self.info.channels {
            return Err(WavStreamError::Invalid("channel index outside WAV data"));
        }
        self.read_samples(output, Some(usize::from(channel)))
    }

    fn read_samples(&mut self, output: &mut [f64], channel: Option<usize>) -> Result<usize> {
        if self.failed {
            return Err(WavStreamError::ReaderFailed);
        }
        let channels = usize::from(self.info.channels);
        let output_channels = if channel.is_some() { 1 } else { channels };
        if output.is_empty() || output.len() % output_channels != 0 {
            return Err(WavStreamError::InvalidOutputBuffer);
        }
        let remaining = self.info.frames - self.frames_read;
        if remaining == 0 {
            return Ok(0);
        }
        let frames = (output.len() / output_channels)
            .min(MAX_READ_BYTES / self.block_align)
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let count = frames * self.block_align;
        if self.scratch.len() < count {
            self.scratch.resize(count, 0);
        }
        if let Err(error) = self.source.read_exact(&mut self.scratch[..count]) {
            self.failed = true;
            return Err(WavStreamError::Io(error));
        }
        let bytes_per_sample = usize::from(self.info.bytes_per_sample);
        let raw_samples = self.scratch[..count]
            .chunks_exact(bytes_per_sample)
            .skip(channel.unwrap_or(0))
            .step_by(channels / output_channels);
        if self.info.encoding == Encoding::Float
            && raw_samples
                .clone()
                .any(|sample| !decode_float(sample).is_finite())
        {
            self.failed = true;
            return Err(WavStreamError::NonFiniteSample);
        }
        let padding_bits = bytes_per_sample * 8 - usize::from(self.info.valid_bits_per_sample);
        if self.info.encoding == Encoding::Pcm && padding_bits > 0 {
            self.nonzero_padding_seen |= raw_samples
                .clone()
                .any(|sample| has_nonzero_padding(sample, padding_bits));
        }
        for (out, sample) in output.iter_mut().zip(raw_samples) {
            let value = match self.info.encoding {
                Encoding::Float => decode_float(sample),
                Encoding::Pcm => decode_pcm(sample, self.pcm_scale),
            };
            *out = if self.restore_develop_pcm16 && value > 0.0 {
                (value * 32768.0) / 32767.0
            } else {
                value
            };
        }
        self.frames_read += frames as u64;
        Ok(frames)
    }
}

fn has_nonzero_padding(bytes: &[u8], padding_bits: usize) -> bool {
    let full_bytes = padding_bits / 8;
    let remainder = padding_bits % 8;
    bytes[..full_bytes].iter().any(|byte| *byte != 0)
        || (remainder != 0 && bytes[full_bytes] & ((1u8 << remainder) - 1) != 0)
}

fn decode_float(bytes: &[u8]) -> f64 {
    match bytes.len() {
        4 => f64::from(f32::from_le_bytes(
            bytes.try_into().expect("validated float width"),
        )),
        8 => f64::from_le_bytes(bytes.try_into().expect("validated float width")),
        _ => unreachable!("validated float width"),
    }
}

fn decode_pcm(bytes: &[u8], scale: f64) -> f64 {
    if bytes.len() == 1 {
        return (f64::from(bytes[0]) - 128.0) * scale;
    }
    let mut signed = [if bytes[bytes.len() - 1] & 0x80 != 0 {
        0xff
    } else {
        0
    }; 8];
    signed[..bytes.len()].copy_from_slice(bytes);
    (i64::from_le_bytes(signed) as f64) * scale
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::io::Cursor;

    fn unhex(text: &str) -> Vec<u8> {
        text.as_bytes()
            .chunks_exact(2)
            .map(|pair| {
                let digits = std::str::from_utf8(pair).unwrap();
                u8::from_str_radix(digits, 16).unwrap()
            })
            .collect()
    }
    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut bytes = kind.to_vec();
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(data);
        if data.len() % 2 != 0 {
            bytes.push(0);
        }
        bytes
    }
    fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = b"RIFF\0\0\0\0WAVE".to_vec();
        for chunk in chunks {
            bytes.extend_from_slice(chunk);
        }
        let length = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&length.to_le_bytes());
        bytes
    }
    fn format(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
        let align = channels * (bits / 8);
        let mut data = Vec::new();
        data.extend_from_slice(&tag.to_le_bytes());
        data.extend_from_slice(&channels.to_le_bytes());
        data.extend_from_slice(&rate.to_le_bytes());
        data.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        data.extend_from_slice(&align.to_le_bytes());
        data.extend_from_slice(&bits.to_le_bytes());
        data
    }

    #[test]
    fn streams_real_scipy_wavs_without_reordering_or_trimming_frames() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/playback_wav_reference.json"
        ))
        .unwrap();
        for case in fixture.as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let mut reader = WavStream::open(Cursor::new(unhex(case["hex"].as_str().unwrap())))
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            let info = reader.info();
            assert_eq!(
                u64::from(info.sample_rate),
                case["sample_rate"].as_u64().unwrap(),
                "{name}"
            );
            assert_eq!(
                u64::from(info.channels),
                case["channels"].as_u64().unwrap(),
                "{name}"
            );
            assert_eq!(info.frames, case["frames"].as_u64().unwrap(), "{name}");
            if name == "rf64_float32" {
                assert_eq!(info.container, Container::Rf64);
            }
            if name == "extensible_pcm24_20valid" {
                assert_eq!(
                    (info.valid_bits_per_sample, info.channel_mask),
                    (20, Some(3))
                );
            }
            let mut output = vec![12345.0; usize::from(info.channels) * 2];
            let mut actual = Vec::new();
            loop {
                output.fill(12345.0);
                let frames = reader
                    .read_frames(&mut output)
                    .unwrap_or_else(|error| panic!("{name}: {error}"));
                if frames == 0 {
                    break;
                }
                let used = frames * usize::from(info.channels);
                actual.extend_from_slice(&output[..used]);
                assert!(output[used..].iter().all(|value| *value == 12345.0));
            }
            let expected = case["samples"].as_array().unwrap();
            assert_eq!(actual.len(), expected.len(), "{name}");
            for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
                let expected = expected.as_f64().unwrap();
                assert_eq!(
                    actual.to_bits(),
                    expected.to_bits(),
                    "{name}[{index}]: {actual:?} != {expected:?}"
                );
            }
            assert_eq!(reader.frames_read(), info.frames);
        }
    }

    #[test]
    fn rejects_bad_lengths_formats_and_partial_frames() {
        let fmt = chunk(b"fmt ", &format(1, 2, 48000, 16));
        let data = chunk(b"data", &[0; 8]);
        let valid = riff(&[fmt.clone(), data.clone()]);
        for length in [0, 11, valid.len() - 1] {
            assert!(WavStream::open(Cursor::new(valid[..length].to_vec())).is_err());
        }
        let missing_fmt = riff(&[data.clone()]);
        let duplicate_fmt = riff(&[fmt.clone(), fmt.clone(), data.clone()]);
        let duplicate_data = riff(&[fmt.clone(), data.clone(), data.clone()]);
        let partial_frame = riff(&[fmt.clone(), chunk(b"data", &[0; 3])]);
        let empty = riff(&[fmt.clone(), chunk(b"data", &[])]);
        let mut bad_rate = format(1, 2, 48000, 16);
        bad_rate[8..12].copy_from_slice(&0u32.to_le_bytes());
        let bad_rate = riff(&[chunk(b"fmt ", &bad_rate), data.clone()]);
        let bad_fact = riff(&[
            fmt.clone(),
            chunk(b"fact", &7u32.to_le_bytes()),
            data.clone(),
        ]);
        for bytes in [
            missing_fmt,
            duplicate_fmt,
            duplicate_data,
            partial_frame,
            empty,
            bad_rate,
            bad_fact,
        ] {
            assert!(WavStream::open(Cursor::new(bytes)).is_err());
        }
        let mut rifx = valid.clone();
        rifx[..4].copy_from_slice(b"RIFX");
        assert!(matches!(
            WavStream::open(Cursor::new(rifx)),
            Err(WavStreamError::Unsupported(_))
        ));
        let unsupported = riff(&[chunk(b"fmt ", &format(7, 2, 48000, 16)), data]);
        assert!(matches!(
            WavStream::open(Cursor::new(unsupported)),
            Err(WavStreamError::Unsupported(_))
        ));
        let mut many = vec![chunk(b"JUNK", &[]); MAX_CHUNKS];
        many.push(fmt);
        many.push(chunk(b"data", &[0; 4]));
        assert!(matches!(
            WavStream::open(Cursor::new(riff(&many))),
            Err(WavStreamError::Unsupported(_))
        ));
    }

    #[test]
    fn extensible_requires_container_width_while_plain_pcm_can_use_fewer_bits() {
        for (container_bits, declared_bits, valid_bits) in [(24_u16, 20_u16, 20_u16), (32, 16, 16)]
        {
            let mut ext = format(0xfffe, 1, 48000, container_bits);
            ext[14..16].copy_from_slice(&declared_bits.to_le_bytes());
            ext.extend_from_slice(&22u16.to_le_bytes());
            ext.extend_from_slice(&valid_bits.to_le_bytes());
            ext.extend_from_slice(&1u32.to_le_bytes());
            ext.extend_from_slice(&PCM_GUID);
            let bytes = riff(&[
                chunk(b"fmt ", &ext),
                chunk(b"data", &vec![0; usize::from(container_bits / 8)]),
            ]);
            assert!(matches!(
                WavStream::open(Cursor::new(bytes)),
                Err(WavStreamError::Invalid(_))
            ));
        }
        let mut plain = format(1, 1, 48000, 24);
        plain[14..16].copy_from_slice(&20u16.to_le_bytes());
        let bytes = riff(&[chunk(b"fmt ", &plain), chunk(b"data", &[0, 0, 0])]);
        let mut reader = WavStream::open(Cursor::new(bytes)).unwrap();
        assert_eq!(
            (
                reader.info().bits_per_sample,
                reader.info().bytes_per_sample
            ),
            (20, 3)
        );
        assert_eq!(reader.read_frames(&mut [42.0]).unwrap(), 1);
    }

    #[test]
    fn nonzero_padding_is_reported_but_samples_are_not_masked() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/playback_wav_reference.json"
        ))
        .unwrap();
        let case = fixture
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["name"] == "extensible_pcm24_20valid")
            .unwrap();
        let original = unhex(case["hex"].as_str().unwrap());
        let mut clean = WavStream::open(Cursor::new(original.clone())).unwrap();
        assert!(!clean.nonzero_padding_seen());
        assert_eq!(clean.read_frames(&mut [0.0; 6]).unwrap(), 3);
        assert!(!clean.nonzero_padding_seen());
        let mut altered = original;
        let data_start = altered
            .windows(4)
            .position(|window| window == b"data")
            .unwrap()
            + 8;
        altered[data_start] |= 1;
        let mut reader = WavStream::open(Cursor::new(altered)).unwrap();
        assert!(!reader.nonzero_padding_seen());
        let mut output = [0.0; 2];
        assert_eq!(reader.read_frames(&mut output).unwrap(), 1);
        assert_eq!(output[0], -8388607.0 / 8388608.0);
        assert!(reader.nonzero_padding_seen());
        assert_eq!(reader.read_frames(&mut output).unwrap(), 1);
        assert!(reader.nonzero_padding_seen());
    }

    struct FailingSource {
        inner: Cursor<Vec<u8>>,
        fail_at: u64,
    }
    impl Read for FailingSource {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let pos = self.inner.position();
            if pos >= self.fail_at {
                return Err(io::Error::other("injected read failure"));
            }
            let n = output.len().min((self.fail_at - pos) as usize);
            self.inner.read(&mut output[..n])
        }
    }
    impl Seek for FailingSource {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.inner.seek(position)
        }
    }

    #[test]
    fn read_failures_and_nonfinite_samples_are_terminal_and_do_not_change_output() {
        let fmt = chunk(b"fmt ", &format(1, 1, 48000, 16));
        let bytes = riff(&[fmt, chunk(b"data", &[0; 20])]);
        let data_start = bytes
            .windows(4)
            .position(|window| window == b"data")
            .unwrap() as u64
            + 8;
        let mut reader = WavStream::open(FailingSource {
            inner: Cursor::new(bytes),
            fail_at: data_start + 3,
        })
        .unwrap();
        let mut output = [42.0; 8];
        assert!(matches!(
            reader.read_frames(&mut output),
            Err(WavStreamError::Io(_))
        ));
        assert_eq!(output, [42.0; 8]);
        assert_eq!(reader.frames_read(), 0);
        assert!(matches!(
            reader.read_frames(&mut output),
            Err(WavStreamError::ReaderFailed)
        ));
        let floats = [1.0_f32, f32::NAN, -1.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        let bytes = riff(&[
            chunk(b"fmt ", &format(3, 1, 48000, 32)),
            chunk(b"data", &floats),
        ]);
        let mut reader = WavStream::open(Cursor::new(bytes)).unwrap();
        assert!(matches!(
            reader.read_frames(&mut output),
            Err(WavStreamError::NonFiniteSample)
        ));
        assert_eq!(output, [42.0; 8]);
        assert_eq!(reader.frames_read(), 0);
        assert!(matches!(
            reader.read_frames(&mut output),
            Err(WavStreamError::ReaderFailed)
        ));
    }

    #[test]
    fn optional_prefix_failure_leaves_original_cursor_and_other_columns_readable() {
        let samples = [f32::NAN, 0.25, 0.5, 0.75, 1.0, -1.0];
        let floats = samples
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        let bytes = riff(&[
            chunk(b"fmt ", &format(3, 2, 48000, 32)),
            chunk(b"data", &floats),
        ]);
        let mut reader = WavStream::open(Cursor::new(bytes)).unwrap();
        reader.seek_frame(1).unwrap();
        assert!(matches!(
            reader
                .with_prefix_cursor(|prefix| prefix.read_channel(0, &mut [0.0; 1]))
                .unwrap(),
            Err(WavStreamError::NonFiniteSample)
        ));
        reader
            .with_prefix_cursor(|prefix| {
                let mut column = [0.0; 2];
                assert_eq!(prefix.read_channel(1, &mut column).unwrap(), 2);
                assert_eq!(column, [0.25, 0.75]);
            })
            .unwrap();
        assert_eq!(reader.frames_read(), 1);
        let mut original = [0.0; 2];
        reader.read_frames(&mut original).unwrap();
        assert_eq!(original, [0.5, 0.75]);
    }

    struct SparseSource {
        header: Vec<u8>,
        len: u64,
        position: u64,
        max_read: usize,
    }
    impl Read for SparseSource {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            self.max_read = self.max_read.max(output.len());
            let count = output
                .len()
                .min(usize::try_from(self.len - self.position.min(self.len)).unwrap_or(usize::MAX));
            for (offset, value) in output[..count].iter_mut().enumerate() {
                let index = self.position + offset as u64;
                *value = usize::try_from(index)
                    .ok()
                    .and_then(|index| self.header.get(index))
                    .copied()
                    .unwrap_or(0);
            }
            self.position += count as u64;
            Ok(count)
        }
    }
    impl Seek for SparseSource {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            let next = match position {
                SeekFrom::Start(value) => i128::from(value),
                SeekFrom::Current(value) => i128::from(self.position) + i128::from(value),
                SeekFrom::End(value) => i128::from(self.len) + i128::from(value),
            };
            self.position = u64::try_from(next).map_err(|_| io::Error::other("invalid seek"))?;
            Ok(self.position)
        }
    }

    #[test]
    fn rf64_over_four_gib_is_inspected_and_read_in_bounded_chunks() {
        let frames = (u64::from(u32::MAX) / 2) + 2;
        let data_size = frames * 2;
        let total_size = 80 + data_size;
        let mut header = b"RF64\xff\xff\xff\xffWAVEds64".to_vec();
        header.extend_from_slice(&28u32.to_le_bytes());
        header.extend_from_slice(&(total_size - 8).to_le_bytes());
        header.extend_from_slice(&data_size.to_le_bytes());
        header.extend_from_slice(&frames.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        header.extend_from_slice(&chunk(b"fmt ", &format(1, 1, 48000, 16)));
        header.extend_from_slice(b"data\xff\xff\xff\xff");
        assert_eq!(header.len(), 80);
        let source = SparseSource {
            header,
            len: total_size,
            position: 0,
            max_read: 0,
        };
        let mut reader = WavStream::open(source).unwrap();
        assert_eq!(reader.info().frames, frames);
        assert!(reader.source.max_read < 64);
        let mut output = vec![42.0; 100_000];
        let read = reader.read_frames(&mut output).unwrap();
        assert_eq!(read, MAX_READ_BYTES / 2);
        assert!(output[..read].iter().all(|value| *value == 0.0));
        assert!(output[read..].iter().all(|value| *value == 42.0));
        assert!(reader.source.max_read <= MAX_READ_BYTES);
        assert_eq!(reader.frames_read(), read as u64);
    }

    #[test]
    fn output_buffer_must_hold_whole_frames_without_poisoning_reader() {
        let bytes = riff(&[
            chunk(b"fmt ", &format(1, 2, 48000, 16)),
            chunk(b"data", &[0; 8]),
        ]);
        let mut reader = WavStream::open(Cursor::new(bytes)).unwrap();
        assert!(matches!(
            reader.read_frames(&mut []),
            Err(WavStreamError::InvalidOutputBuffer)
        ));
        assert!(matches!(
            reader.read_frames(&mut [0.0; 3]),
            Err(WavStreamError::InvalidOutputBuffer)
        ));
        assert_eq!(reader.read_frames(&mut [0.0; 2]).unwrap(), 1);
    }

    #[test]
    fn integer_containers_preserve_sign_and_frame_order_from_two_to_eight_bytes() {
        for width in 2usize..=8 {
            let values = [-1_i64, 0, 1];
            let mut payload = Vec::new();
            for value in values {
                payload.extend_from_slice(&value.to_le_bytes()[..width]);
            }
            let bytes = riff(&[
                chunk(b"fmt ", &format(1, 1, 48000, (width * 8) as u16)),
                chunk(b"data", &payload),
            ]);
            let mut reader = WavStream::open(Cursor::new(bytes)).unwrap();
            let mut output = [42.0; 3];
            assert_eq!(reader.read_frames(&mut output).unwrap(), 3);
            let scale = 2.0_f64.powi((width * 8 - 1) as i32);
            assert_eq!(output, [-1.0 / scale, 0.0, 1.0 / scale], "width={width}");
        }
    }

    struct FragmentedSource(Cursor<Vec<u8>>);
    impl Read for FragmentedSource {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let limit = output.len().min(3);
            self.0.read(&mut output[..limit])
        }
    }
    impl Seek for FragmentedSource {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.0.seek(position)
        }
    }

    #[test]
    fn short_underlying_reads_still_return_complete_interleaved_frames() {
        let data = [0u8, 0, 128, 255, 255, 127, 1, 0, 0, 255, 255, 255];
        let bytes = riff(&[
            chunk(b"fmt ", &format(1, 2, 32000, 24)),
            chunk(b"data", &data),
        ]);
        let mut reader = WavStream::open(FragmentedSource(Cursor::new(bytes))).unwrap();
        let mut output = [42.0; 4];
        assert_eq!(reader.read_frames(&mut output).unwrap(), 2);
        assert_eq!(
            output,
            [
                -1.0,
                8388607.0 / 8388608.0,
                1.0 / 8388608.0,
                -1.0 / 8388608.0
            ]
        );
        assert_eq!(reader.read_frames(&mut output).unwrap(), 0);
    }
}
