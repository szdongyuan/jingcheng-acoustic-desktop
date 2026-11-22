//! Conservative, bounded inspection of an already-open recording before delete.
//!
//! This validates container structure, format, rate, complete nonzero frame
//! counts and readability of the audio payload using a fixed small buffer. It
//! cannot prove that sample values are correct or the file belongs to the
//! selected record. The caller must hold the same file identity without
//! write/delete sharing across validation and the eventual rename. Invalid or
//! unsupported files are kept. Full payload reads can be slow and must not run
//! during time-critical capture.
//!
//! RF64 extended-size tables are deliberately rejected: the existing deletion
//! recovery tool cannot automatically recover them. The project's RF64 files use
//! a zero-entry ds64 table and are supported.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use sha2::{Digest, Sha256};

const MAX_CHUNKS: usize = 4096;
const PAYLOAD_BUFFER_BYTES: usize = 64 * 1024;
const PCM_GUID: [u8; 16] = [1, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113];
const FLOAT_GUID: [u8; 16] = [3, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavContainer {
    Riff,
    Rf64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavEncoding {
    Pcm,
    IeeeFloat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavInfo {
    pub container: WavContainer,
    pub encoding: WavEncoding,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub frames: u64,
    pub data_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WavValidationError {
    message: String,
    read_os_error: Option<i32>,
}

impl WavValidationError {
    fn invalid(message: &str) -> Self {
        Self {
            message: message.into(),
            read_os_error: None,
        }
    }
    fn io(error: io::Error) -> Self {
        Self {
            message: format!("无法读取 WAV：{error}"),
            read_os_error: None,
        }
    }

    fn read_io(error: io::Error) -> Self {
        let read_os_error = error.raw_os_error();
        Self {
            message: format!("无法读取 WAV：{error}"),
            read_os_error,
        }
    }

    pub(crate) fn read_os_error(&self) -> Option<i32> {
        self.read_os_error
    }
}

impl fmt::Display for WavValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}
impl std::error::Error for WavValidationError {}

/// Validate an already-open WAV without allocating buffers based on its size.
/// The caller's seek position is restored on both success and validation error.
pub fn validate_wav<R: Read + Seek>(
    reader: &mut R,
    expected_sample_rate: u32,
) -> Result<WavInfo, WavValidationError> {
    validate_impl(reader, expected_sample_rate, false).map(|(info, _)| info)
}

/// Also compute SHA-256 of the exact audio data chunk while it is read.
/// This digest is useful only when compared with independently persisted
/// writer evidence; by itself it does not prove ownership or fidelity.
pub fn validate_wav_and_hash<R: Read + Seek>(
    reader: &mut R,
    expected_sample_rate: u32,
) -> Result<(WavInfo, [u8; 32]), WavValidationError> {
    let (info, digest) = validate_impl(reader, expected_sample_rate, true)?;
    Ok((info, digest.expect("hashing was requested")))
}

fn validate_impl<R: Read + Seek>(
    reader: &mut R,
    expected_sample_rate: u32,
    hash_payload: bool,
) -> Result<(WavInfo, Option<[u8; 32]>), WavValidationError> {
    if expected_sample_rate == 0 {
        return Err(WavValidationError::invalid("数据库采样率无效"));
    }
    let initial = reader.stream_position().map_err(WavValidationError::io)?;
    let mut hash = hash_payload.then(Sha256::new);
    let result = validate_inner(reader, expected_sample_rate, &mut hash)
        .map(|info| (info, hash.map(|hash| hash.finalize().into())));
    match reader.seek(SeekFrom::Start(initial)) {
        Ok(_) => result,
        Err(error) => Err(WavValidationError::io(error)),
    }
}

fn read<const N: usize, R: Read>(reader: &mut R) -> Result<[u8; N], WavValidationError> {
    let mut bytes = [0u8; N];
    reader
        .read_exact(&mut bytes)
        .map_err(WavValidationError::read_io)?;
    Ok(bytes)
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}
fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("fixed header"))
}
fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("fixed header"))
}

#[derive(Clone, Copy)]
struct Format {
    encoding: WavEncoding,
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
    block_align: u16,
}

fn parse_format<R: Read>(
    reader: &mut R,
    length: u64,
    expected_rate: u32,
) -> Result<Format, WavValidationError> {
    if length < 16 || length == 17 {
        return Err(WavValidationError::invalid("WAV 格式数据块不完整"));
    }
    let base = read::<16, _>(reader)?;
    let tag = u16_at(&base, 0);
    let channels = u16_at(&base, 2);
    let sample_rate = u32_at(&base, 4);
    let byte_rate = u32_at(&base, 8);
    let block_align = u16_at(&base, 12);
    let bits = u16_at(&base, 14);
    let extra = if length >= 18 {
        u16::from_le_bytes(read::<2, _>(reader)?)
    } else {
        0
    };
    if length >= 18 && u64::from(extra) > length - 18 {
        return Err(WavValidationError::invalid("WAV 格式扩展长度无效"));
    }
    let encoding = match tag {
        1 => WavEncoding::Pcm,
        3 => WavEncoding::IeeeFloat,
        0xfffe => {
            if extra < 22 || length < 40 {
                return Err(WavValidationError::invalid("WAV 扩展格式不完整"));
            }
            let extension = read::<22, _>(reader)?;
            let valid_bits = u16_at(&extension, 0);
            if valid_bits == 0 || valid_bits > bits {
                return Err(WavValidationError::invalid("WAV 有效位数无效"));
            }
            let guid = &extension[6..22];
            if guid == PCM_GUID {
                WavEncoding::Pcm
            } else if guid == FLOAT_GUID && valid_bits == bits {
                WavEncoding::IeeeFloat
            } else {
                return Err(WavValidationError::invalid("WAV 扩展编码不受支持"));
            }
        }
        _ => return Err(WavValidationError::invalid("WAV 编码不受支持")),
    };
    let supported_bits = match encoding {
        WavEncoding::Pcm => matches!(bits, 8 | 16 | 24 | 32 | 64),
        WavEncoding::IeeeFloat => matches!(bits, 32 | 64),
    };
    let expected_align = u32::from(channels).checked_mul(u32::from(bits / 8));
    if channels == 0
        || sample_rate == 0
        || !supported_bits
        || expected_align != Some(u32::from(block_align))
        || sample_rate.checked_mul(u32::from(block_align)) != Some(byte_rate)
    {
        return Err(WavValidationError::invalid(
            "WAV 采样格式、帧长度或字节率不一致",
        ));
    }
    if sample_rate != expected_rate {
        return Err(WavValidationError::invalid("WAV 采样率与数据库不一致"));
    }
    Ok(Format {
        encoding,
        channels,
        sample_rate,
        bits_per_sample: bits,
        block_align,
    })
}

fn validate_inner<R: Read + Seek>(
    reader: &mut R,
    expected_rate: u32,
    hash: &mut Option<Sha256>,
) -> Result<WavInfo, WavValidationError> {
    let size = reader
        .seek(SeekFrom::End(0))
        .map_err(WavValidationError::io)?;
    if size < 44 {
        return Err(WavValidationError::invalid("WAV 文件过短"));
    }
    reader
        .seek(SeekFrom::Start(0))
        .map_err(WavValidationError::io)?;
    let header = read::<12, _>(reader)?;
    if &header[8..12] != b"WAVE" {
        return Err(WavValidationError::invalid("文件不是 WAVE"));
    }
    let container = match &header[0..4] {
        b"RIFF" => WavContainer::Riff,
        b"RF64" => WavContainer::Rf64,
        _ => return Err(WavValidationError::invalid("文件不是 RIFF/RF64 WAV")),
    };
    let declared = u32_at(&header, 4);
    if container == WavContainer::Riff && u64::from(declared) + 8 != size {
        return Err(WavValidationError::invalid("RIFF 文件长度不一致"));
    }
    if container == WavContainer::Rf64 && declared != u32::MAX {
        return Err(WavValidationError::invalid("RF64 文件长度标志无效"));
    }

    let mut position = 12u64;
    let mut chunk_count = 0usize;
    let mut ds64: Option<(u64, u64)> = None; // data bytes, samples
    let mut format = None;
    let mut data_region = None;
    let mut fact_frames = None;
    while position < size {
        chunk_count += 1;
        if chunk_count > MAX_CHUNKS {
            return Err(WavValidationError::invalid("WAV 数据块数量过多"));
        }
        if size - position < 8 {
            return Err(WavValidationError::invalid("WAV 数据块头被截断"));
        }
        reader
            .seek(SeekFrom::Start(position))
            .map_err(WavValidationError::io)?;
        let chunk = read::<8, _>(reader)?;
        let kind = &chunk[0..4];
        let length32 = u32_at(&chunk, 4);
        if container == WavContainer::Rf64 && position == 12 && kind != b"ds64" {
            return Err(WavValidationError::invalid("RF64 必须先提供 ds64"));
        }
        let length = if length32 == u32::MAX {
            if container != WavContainer::Rf64 || kind != b"data" {
                return Err(WavValidationError::invalid("WAV 扩展块长度无法恢复"));
            }
            ds64.ok_or_else(|| WavValidationError::invalid("RF64 缺少 ds64"))?
                .0
        } else {
            u64::from(length32)
        };
        let start = position
            .checked_add(8)
            .ok_or_else(|| WavValidationError::invalid("WAV 长度溢出"))?;
        let end = start
            .checked_add(length)
            .ok_or_else(|| WavValidationError::invalid("WAV 长度溢出"))?;
        if end > size {
            return Err(WavValidationError::invalid("WAV 数据块被截断"));
        }
        match kind {
            b"ds64" => {
                if container != WavContainer::Rf64
                    || ds64.is_some()
                    || position != 12
                    || length < 28
                {
                    return Err(WavValidationError::invalid("RF64 ds64 数据块无效"));
                }
                let info = read::<28, _>(reader)?;
                let riff_size = u64_at(&info, 0);
                let data_size = u64_at(&info, 8);
                let sample_count = u64_at(&info, 16);
                let table_count = u32_at(&info, 24);
                if table_count != 0 || riff_size.checked_add(8) != Some(size) {
                    return Err(WavValidationError::invalid("RF64 长度或扩展表无法恢复"));
                }
                ds64 = Some((data_size, sample_count));
            }
            b"fmt " => {
                if format.is_some() {
                    return Err(WavValidationError::invalid("WAV 存在多个格式块"));
                }
                format = Some(parse_format(reader, length, expected_rate)?);
            }
            b"data" => {
                if data_region.is_some() || length == 0 {
                    return Err(WavValidationError::invalid("WAV 音频为空或存在多个数据块"));
                }
                if container == WavContainer::Rf64 && ds64.is_none_or(|value| value.0 != length) {
                    return Err(WavValidationError::invalid("RF64 音频长度与 ds64 不一致"));
                }
                data_region = Some((start, length));
            }
            b"fact" => {
                if fact_frames.is_some() || length < 4 {
                    return Err(WavValidationError::invalid("WAV fact 数据块无效"));
                }
                fact_frames = Some(u32::from_le_bytes(read::<4, _>(reader)?));
            }
            _ => {}
        }
        let padded = end
            .checked_add(length & 1)
            .ok_or_else(|| WavValidationError::invalid("WAV 填充长度溢出"))?;
        position = if padded <= size {
            padded
        } else if kind == b"data" && end == size {
            end
        }
        // Some legacy writers omit final data padding.
        else {
            return Err(WavValidationError::invalid("WAV 数据块填充被截断"));
        };
    }
    let format = format.ok_or_else(|| WavValidationError::invalid("WAV 缺少格式块"))?;
    let (data_start, data_bytes) =
        data_region.ok_or_else(|| WavValidationError::invalid("WAV 缺少音频数据"))?;
    if data_bytes % u64::from(format.block_align) != 0 {
        return Err(WavValidationError::invalid("WAV 包含不完整采样帧"));
    }
    let frames = data_bytes / u64::from(format.block_align);
    if frames == 0
        || fact_frames.is_some_and(|fact| {
            u64::from(fact) != frames
                && !(container == WavContainer::Rf64
                    && fact == u32::MAX
                    && frames > u64::from(u32::MAX))
        })
        || ds64.is_some_and(|(_, samples)| samples != frames)
    {
        return Err(WavValidationError::invalid("WAV 采样帧数不一致"));
    }
    // A seek over the payload would not detect unreadable sample sectors.
    reader
        .seek(SeekFrom::Start(data_start))
        .map_err(WavValidationError::io)?;
    let mut buffer = [0u8; PAYLOAD_BUFFER_BYTES];
    let mut left = data_bytes;
    while left != 0 {
        let count = left.min(buffer.len() as u64) as usize;
        reader
            .read_exact(&mut buffer[..count])
            .map_err(WavValidationError::read_io)?;
        if let Some(hash) = hash.as_mut() { hash.update(&buffer[..count]); }
        left -= count as u64;
    }
    Ok(WavInfo {
        container,
        encoding: format.encoding,
        channels: format.channels,
        sample_rate: format.sample_rate,
        bits_per_sample: format.bits_per_sample,
        frames,
        data_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn format(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
        let align = channels * (bits / 8);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&tag.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        bytes.extend_from_slice(&align.to_le_bytes());
        bytes.extend_from_slice(&bits.to_le_bytes());
        bytes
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
        let size = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&size.to_le_bytes());
        bytes
    }

    fn extensible(guid: [u8; 16], bits: u16, valid_bits: u16) -> Vec<u8> {
        let mut bytes = format(0xfffe, 2, 48_000, bits);
        bytes.extend_from_slice(&22u16.to_le_bytes());
        bytes.extend_from_slice(&valid_bits.to_le_bytes());
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&guid);
        bytes
    }

    fn rf64_header(data_bytes: u64, samples: u64, table: u32) -> Vec<u8> {
        let mut bytes = b"RF64\xff\xff\xff\xffWAVEds64".to_vec();
        bytes.extend_from_slice(&28u32.to_le_bytes());
        bytes.extend_from_slice(&(86u64 + data_bytes).to_le_bytes());
        bytes.extend_from_slice(&data_bytes.to_le_bytes());
        bytes.extend_from_slice(&samples.to_le_bytes());
        bytes.extend_from_slice(&table.to_le_bytes());
        let mut fmt = format(3, 2, 48_000, 32);
        fmt.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&chunk(b"fmt ", &fmt));
        bytes.extend_from_slice(&chunk(
            b"fact",
            &u32::try_from(samples).unwrap_or(u32::MAX).to_le_bytes(),
        ));
        bytes.extend_from_slice(b"data\xff\xff\xff\xff");
        assert_eq!(bytes.len(), 94);
        bytes
    }

    #[test]
    fn accepts_pcm_float_and_extensible_formats() {
        let pcm = riff(&[
            chunk(b"fmt ", &format(1, 2, 48_000, 16)),
            chunk(b"data", &[0; 8]),
        ]);
        let info = validate_wav(&mut Cursor::new(pcm), 48_000).unwrap();
        assert_eq!(
            (info.container, info.encoding, info.channels, info.frames),
            (WavContainer::Riff, WavEncoding::Pcm, 2, 2)
        );
        for (guid, encoding, bits, valid) in [
            (PCM_GUID, WavEncoding::Pcm, 24, 20),
            (FLOAT_GUID, WavEncoding::IeeeFloat, 32, 32),
        ] {
            let data = vec![0; usize::from(bits / 8) * 2 * 3];
            let wave = riff(&[
                chunk(b"fmt ", &extensible(guid, bits, valid)),
                chunk(b"data", &data),
            ]);
            let info = validate_wav(&mut Cursor::new(wave), 48_000).unwrap();
            assert_eq!(
                (info.encoding, info.frames, info.bits_per_sample),
                (encoding, 3, bits)
            );
        }
    }

    #[test]
    fn payload_hash_covers_only_audio_and_detects_same_size_sample_changes() {
        let payload = [0_u8, 1, 2, 3];
        let make = |data: &[u8]| riff(&[
            chunk(b"fmt ", &format(1, 1, 48_000, 16)),
            chunk(b"JUNK", b"metadata"),
            chunk(b"data", data),
        ]);
        let mut first = Cursor::new(make(&payload));
        first.set_position(5);
        let (info, digest) = validate_wav_and_hash(&mut first, 48_000).unwrap();
        assert_eq!(info.frames, 2);
        assert_eq!(first.position(), 5);
        assert_eq!(&digest[..], &Sha256::digest(payload)[..]);
        let (_, changed) = validate_wav_and_hash(&mut Cursor::new(make(&[0, 1, 2, 4])), 48_000).unwrap();
        assert_ne!(digest, changed);
    }

    #[test]
    fn accepts_real_scipy_float_header_and_legacy_unpadded_final_byte() {
        // scipy.io.wavfile.write float32 stereo, 44100 Hz, two frames.
        let header = "52 49 46 46 42 00 00 00 57 41 56 45 66 6d 74 20 12 00 00 00 03 00 02 00 44 ac 00 00 20 62 05 00 08 00 20 00 00 00 66 61 63 74 04 00 00 00 02 00 00 00 64 61 74 61 10 00 00 00";
        let mut bytes: Vec<u8> = header
            .split_whitespace()
            .map(|byte| u8::from_str_radix(byte, 16).unwrap())
            .collect();
        bytes.extend_from_slice(&[0; 16]);
        let info = validate_wav(&mut Cursor::new(bytes), 44_100).unwrap();
        assert_eq!((info.encoding, info.frames), (WavEncoding::IeeeFloat, 2));
        let mut odd = riff(&[
            chunk(b"fmt ", &format(1, 1, 16_000, 8)),
            chunk(b"data", &[42]),
        ]);
        odd.pop();
        let size = (odd.len() - 8) as u32;
        odd[4..8].copy_from_slice(&size.to_le_bytes());
        assert_eq!(
            validate_wav(&mut Cursor::new(odd), 16_000).unwrap().frames,
            1
        );
    }

    #[test]
    fn accepts_project_rf64_and_rejects_unrecoverable_extension_table() {
        let mut bytes = rf64_header(16, 2, 0);
        bytes.extend_from_slice(&[0; 16]);
        let info = validate_wav(&mut Cursor::new(bytes.clone()), 48_000).unwrap();
        assert_eq!(
            (info.container, info.frames, info.data_bytes),
            (WavContainer::Rf64, 2, 16)
        );
        bytes[44..48].copy_from_slice(&1u32.to_le_bytes());
        assert!(validate_wav(&mut Cursor::new(bytes), 48_000).is_err());
    }

    #[test]
    fn rejects_truncation_empty_audio_wrong_rate_and_partial_frames() {
        let valid = riff(&[
            chunk(b"fmt ", &format(1, 2, 48_000, 16)),
            chunk(b"data", &[0; 8]),
        ]);
        assert!(validate_wav(&mut Cursor::new(valid.clone()), 44_100).is_err());
        let mut truncated = valid.clone();
        truncated.pop();
        assert!(validate_wav(&mut Cursor::new(truncated), 48_000).is_err());
        let empty = riff(&[
            chunk(b"fmt ", &format(1, 2, 48_000, 16)),
            chunk(b"data", &[]),
        ]);
        assert!(validate_wav(&mut Cursor::new(empty), 48_000).is_err());
        let partial = riff(&[
            chunk(b"fmt ", &format(1, 2, 48_000, 16)),
            chunk(b"data", &[0; 3]),
        ]);
        assert!(validate_wav(&mut Cursor::new(partial), 48_000).is_err());
        assert!(validate_wav(&mut Cursor::new(valid), 0).is_err());
    }

    #[test]
    fn rejects_unknown_encoding_invalid_format_and_fact_mismatch() {
        let mut malformed = format(1, 1, 48_000, 16);
        malformed[8..12].copy_from_slice(&0u32.to_le_bytes());
        let unknown = format(7, 1, 48_000, 16);
        let mut bad_guid = extensible(PCM_GUID, 16, 16);
        bad_guid[24] ^= 1;
        for fmt in [malformed, unknown, bad_guid, extensible(FLOAT_GUID, 32, 24)] {
            let wave = riff(&[chunk(b"fmt ", &fmt), chunk(b"data", &[0; 8])]);
            assert!(validate_wav(&mut Cursor::new(wave), 48_000).is_err());
        }
        let fact_mismatch = riff(&[
            chunk(b"fmt ", &format(3, 1, 48_000, 32)),
            chunk(b"fact", &3u32.to_le_bytes()),
            chunk(b"data", &[0; 8]),
        ]);
        assert!(validate_wav(&mut Cursor::new(fact_mismatch), 48_000).is_err());
        let fact_zero = riff(&[
            chunk(b"fmt ", &format(3, 1, 48_000, 32)),
            chunk(b"fact", &0u32.to_le_bytes()),
            chunk(b"data", &[0; 8]),
        ]);
        assert!(validate_wav(&mut Cursor::new(fact_zero), 48_000).is_err());
        let mut rf64_zero = rf64_header(16, 0, 0);
        rf64_zero.extend_from_slice(&[0; 16]);
        assert!(validate_wav(&mut Cursor::new(rf64_zero), 48_000).is_err());
    }

    #[test]
    fn rejects_duplicate_chunks_bad_lengths_and_excessive_chunk_count() {
        let fmt = chunk(b"fmt ", &format(1, 1, 48_000, 16));
        let data = chunk(b"data", &[0; 2]);
        let duplicate = riff(&[fmt.clone(), data.clone(), data.clone()]);
        assert!(validate_wav(&mut Cursor::new(duplicate), 48_000).is_err());
        let mut oversized = riff(&[fmt.clone(), data.clone()]);
        oversized[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(validate_wav(&mut Cursor::new(oversized), 48_000).is_err());
        let mut many = vec![chunk(b"JUNK", &[]); MAX_CHUNKS];
        many.push(fmt);
        many.push(data);
        assert!(validate_wav(&mut Cursor::new(riff(&many)), 48_000).is_err());
    }

    #[test]
    fn restores_the_callers_position_after_success_and_failure() {
        let wave = riff(&[
            chunk(b"fmt ", &format(1, 1, 48_000, 16)),
            chunk(b"data", &[0; 2]),
        ]);
        let mut reader = Cursor::new(wave);
        reader.set_position(7);
        assert!(validate_wav(&mut reader, 48_000).is_ok());
        assert_eq!(reader.position(), 7);
        assert!(validate_wav(&mut reader, 44_100).is_err());
        assert_eq!(reader.position(), 7);
    }

    struct FailingPayload {
        inner: Cursor<Vec<u8>>,
        fail_at: u64,
        max_request: usize,
    }
    impl Read for FailingPayload {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            self.max_request = self.max_request.max(output.len());
            let position = self.inner.position();
            if position >= self.fail_at {
                return Err(io::Error::other("injected payload read failure"));
            }
            let count = output.len().min((self.fail_at - position) as usize);
            self.inner.read(&mut output[..count])
        }
    }
    impl Seek for FailingPayload {
        fn seek(&mut self, seek: SeekFrom) -> io::Result<u64> {
            self.inner.seek(seek)
        }
    }

    #[test]
    fn rejects_unreadable_audio_payload_and_restores_the_file_position() {
        let wave = riff(&[
            chunk(b"fmt ", &format(1, 1, 48_000, 16)),
            chunk(b"data", &vec![0; 200_000]),
        ]);
        let data_start = wave.windows(4).position(|value| value == b"data").unwrap() as u64 + 8;
        let mut reader = FailingPayload {
            inner: Cursor::new(wave.clone()),
            fail_at: data_start + 70_000,
            max_request: 0,
        };
        reader.inner.set_position(7);
        let error = validate_wav(&mut reader, 48_000).unwrap_err();
        assert!(error.to_string().contains("injected payload read failure"));
        assert!(reader.max_request <= PAYLOAD_BUFFER_BYTES);
        assert_eq!(reader.inner.position(), 7);
        assert_eq!(reader.inner.into_inner(), wave);
    }

    struct Sparse {
        header: Vec<u8>,
        size: u64,
        position: u64,
        bytes_read: u64,
        zeroed_buffer: Option<usize>,
    }
    impl Read for Sparse {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let count = (self.size.saturating_sub(self.position)).min(output.len() as u64) as usize;
            if self.position < self.header.len() as u64 {
                output[..count].fill(0);
                for (index, value) in output[..count].iter_mut().enumerate() {
                    let absolute = self.position + index as u64;
                    if absolute < self.header.len() as u64 {
                        *value = self.header[absolute as usize];
                    }
                }
                self.zeroed_buffer = None;
            } else if self.zeroed_buffer != Some(output.as_mut_ptr() as usize) {
                // The validator reuses one payload buffer without mutating it;
                // avoid physically filling gigabytes in this sparse simulation.
                output[..count].fill(0);
                self.zeroed_buffer = Some(output.as_mut_ptr() as usize);
            }
            self.position += count as u64;
            self.bytes_read += count as u64;
            Ok(count)
        }
    }
    impl Seek for Sparse {
        fn seek(&mut self, seek: SeekFrom) -> io::Result<u64> {
            let position = match seek {
                SeekFrom::Start(position) => i128::from(position),
                SeekFrom::End(offset) => i128::from(self.size) + i128::from(offset),
                SeekFrom::Current(offset) => i128::from(self.position) + i128::from(offset),
            };
            self.position = u64::try_from(position)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad seek"))?;
            Ok(self.position)
        }
    }

    #[test]
    fn reads_a_simulated_over_4gib_rf64_in_bounded_chunks() {
        let data_bytes = (1u64 << 32) + 8;
        let frames = data_bytes / 8;
        let mut file = Sparse {
            header: rf64_header(data_bytes, frames, 0),
            size: 94 + data_bytes,
            position: 11,
            bytes_read: 0,
            zeroed_buffer: None,
        };
        let info = validate_wav(&mut file, 48_000).unwrap();
        assert_eq!((info.container, info.frames), (WavContainer::Rf64, frames));
        assert_eq!(file.position, 11);
        assert!(
            file.bytes_read >= data_bytes,
            "all sample bytes must be read"
        );
    }
}
