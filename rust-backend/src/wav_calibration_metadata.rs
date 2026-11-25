//! Universal RIFF LIST/INFO microphone calibration metadata.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::{fmt, str};

use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::develop_analysis_inputs::frozen_channel_calibrations;

pub const MIC_CALIBRATION_PREFIX: &str = "mic_calibration=";
pub const MAX_RIFF_SIZE: u64 = 0xFFFF_FFFF;
pub const MAX_CALIBRATION_COMMENT_SIZE: usize = 1024 * 1024;
pub const MAX_CHUNKS: usize = 4096;

const RIFF_HEADER_BYTES: u64 = 12;
const CHUNK_HEADER_BYTES: u64 = 8;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecordedChannelCalibration {
    pub wav_channel_index: usize,
    pub v2pa_factor: Option<f64>,
    pub standard_spl: Option<f64>,
    pub calibrated: bool,
    pub physical_input_channel: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WavCalibrationMetadata {
    pub recorded_channels: Vec<RecordedChannelCalibration>,
}

#[derive(Debug)]
pub enum WavCalibrationError {
    Io(io::Error),
    Json(serde_json::Error),
    Utf8(str::Utf8Error),
    Invalid(&'static str),
    RiffSize,
    CommentTooLarge,
    TooManyChunks,
    UnsupportedBackend,
}

impl fmt::Display for WavCalibrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "WAV calibration I/O: {error}"),
            Self::Json(error) => write!(f, "Invalid WAV calibration JSON: {error}"),
            Self::Utf8(error) => write!(f, "Invalid WAV calibration UTF-8: {error}"),
            Self::Invalid(reason) => f.write_str(reason),
            Self::RiffSize => f.write_str("WAV size does not fit a RIFF header"),
            Self::CommentTooLarge => f.write_str("WAV calibration comment exceeds 1 MiB"),
            Self::TooManyChunks => f.write_str("WAV chunk scan exceeds 4096 chunks"),
            Self::UnsupportedBackend => {
                f.write_str("Hardware-specific WAV calibration is unsupported")
            }
        }
    }
}

impl std::error::Error for WavCalibrationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Utf8(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for WavCalibrationError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl WavCalibrationMetadata {
    fn validate(&self, writing: bool) -> Result<(), WavCalibrationError> {
        if self.recorded_channels.is_empty() {
            return Err(WavCalibrationError::Invalid(
                "recorded_channels must not be empty",
            ));
        }
        let mut seen = BTreeSet::new();
        for channel in &self.recorded_channels {
            if !seen.insert(channel.wav_channel_index) {
                return Err(WavCalibrationError::Invalid("Duplicate wav_channel_index"));
            }
            if writing && channel.physical_input_channel.is_none() {
                return Err(WavCalibrationError::Invalid(
                    "Writing WAV calibration requires physical_input_channel",
                ));
            }
            match (channel.calibrated, channel.v2pa_factor) {
                (true, Some(factor)) if factor.is_finite() && factor > 0.0 => {}
                (false, None) => {}
                _ => return Err(WavCalibrationError::Invalid("v2pa_factor must be positive and finite for calibrated channels, null otherwise")),
            }
            if channel.standard_spl.is_some_and(|spl| !spl.is_finite()) {
                return Err(WavCalibrationError::Invalid(
                    "standard_spl must be finite or null",
                ));
            }
        }
        Ok(())
    }

    /// Compact universal JSON preceded by the comment prefix and followed by NUL.
    pub fn to_comment_payload(&self) -> Result<Vec<u8>, WavCalibrationError> {
        self.validate(true)?;
        let mut payload = MIC_CALIBRATION_PREFIX.as_bytes().to_vec();
        serde_json::to_writer(&mut payload, self).map_err(WavCalibrationError::Json)?;
        payload.push(0);
        if payload.len() > MAX_CALIBRATION_COMMENT_SIZE {
            return Err(WavCalibrationError::CommentTooLarge);
        }
        Ok(payload)
    }

    /// Encode the trailer only. Callers must include it in the RIFF size.
    pub fn encode_info_list_chunk(&self) -> Result<Vec<u8>, WavCalibrationError> {
        let payload = self.to_comment_payload()?;
        let padding = payload.len() % 2;
        let list_size = 4 + CHUNK_HEADER_BYTES as usize + payload.len() + padding;
        let mut chunk = Vec::with_capacity(CHUNK_HEADER_BYTES as usize + list_size);
        chunk.extend_from_slice(b"LIST");
        chunk.extend_from_slice(&(list_size as u32).to_le_bytes());
        chunk.extend_from_slice(b"INFOICMT");
        chunk.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        chunk.extend_from_slice(&payload);
        if padding != 0 {
            chunk.push(0);
        }
        Ok(chunk)
    }
}

/// Compute the little-endian RIFF size field's value from the completed length.
pub fn riff_size_for_total_file(total_file_bytes: u64) -> Result<u32, WavCalibrationError> {
    total_file_bytes
        .checked_sub(CHUNK_HEADER_BYTES)
        .filter(|size| (4..=MAX_RIFF_SIZE).contains(size))
        .map(|size| size as u32)
        .ok_or(WavCalibrationError::RiffSize)
}

/// Parse just the JSON body, with the RIFF prefix and NUL terminator removed.
pub fn parse_comment_json(text: &str) -> Result<WavCalibrationMetadata, WavCalibrationError> {
    use WavCalibrationError::Invalid;

    let raw: Value = serde_json::from_str(text).map_err(WavCalibrationError::Json)?;
    let object = raw
        .as_object()
        .ok_or(Invalid("WAV calibration must be an object"))?;
    if object
        .get("backend")
        .is_some_and(|backend| !backend.is_null())
    {
        return Err(WavCalibrationError::UnsupportedBackend);
    }
    let channels = object
        .get("recorded_channels")
        .and_then(Value::as_array)
        .ok_or(Invalid("recorded_channels must be an array"))?;
    let mut recorded_channels = Vec::with_capacity(channels.len());
    for channel in channels {
        let channel = channel
            .as_object()
            .ok_or(Invalid("Recorded channel must be an object"))?;
        let wav_channel_index = channel
            .get("wav_channel_index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
            .ok_or(Invalid("Invalid wav_channel_index"))?;
        let calibrated = channel
            .get("calibrated")
            .and_then(Value::as_bool)
            .ok_or(Invalid("calibrated must be a boolean"))?;
        let physical_input_channel = match channel.get("physical_input_channel") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .and_then(|index| u16::try_from(index).ok())
                    .ok_or(Invalid("Invalid physical_input_channel"))?,
            ),
        };
        recorded_channels.push(RecordedChannelCalibration {
            wav_channel_index,
            calibrated,
            v2pa_factor: required_nullable_number(channel, "v2pa_factor")?,
            standard_spl: required_nullable_number(channel, "standard_spl")?,
            physical_input_channel,
        });
    }
    let metadata = WavCalibrationMetadata { recorded_channels };
    metadata.validate(false)?;
    Ok(metadata)
}

fn required_nullable_number(
    channel: &Map<String, Value>,
    key: &'static str,
) -> Result<Option<f64>, WavCalibrationError> {
    match channel.get(key) {
        Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_f64()
            .map(Some)
            .ok_or(WavCalibrationError::Invalid(key)),
        _ => Err(WavCalibrationError::Invalid(key)),
    }
}

/// Scan declared RIFF chunks without reading the PCM payload. The last valid
/// calibration comment wins, but any malformed calibration comment fails the scan.
pub fn read_from_reader<R: Read + Seek + ?Sized>(
    reader: &mut R,
) -> Result<Option<WavCalibrationMetadata>, WavCalibrationError> {
    reader.seek(SeekFrom::Start(0))?;
    let header = read_bytes::<12, _>(reader)?;
    if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
        return Err(WavCalibrationError::Invalid("Not a RIFF/WAVE file"));
    }
    let riff_end = u64::from(u32::from_le_bytes(header[4..8].try_into().unwrap())) + 8;
    if riff_end < RIFF_HEADER_BYTES || riff_end > reader.seek(SeekFrom::End(0))? {
        return Err(WavCalibrationError::Invalid(
            "Declared RIFF size is out of bounds",
        ));
    }
    reader.seek(SeekFrom::Start(RIFF_HEADER_BYTES))?;

    let mut remaining = MAX_CHUNKS;
    let mut last = None;
    scan_chunks(
        reader,
        RIFF_HEADER_BYTES,
        riff_end,
        &mut remaining,
        |reader, chunk, remaining| {
            if &chunk.id == b"LIST" {
                if chunk.size < 4 {
                    return Err(WavCalibrationError::Invalid(
                        "LIST is missing its form type",
                    ));
                }
                if &read_bytes::<4, _>(reader)? == b"INFO" {
                    scan_chunks(
                        reader,
                        chunk.start + 4,
                        chunk.end,
                        remaining,
                        |reader, subchunk, _| {
                            if &subchunk.id == b"ICMT" {
                                if let Some(metadata) = read_comment(reader, subchunk.size)? {
                                    last = Some(metadata);
                                }
                            }
                            Ok(())
                        },
                    )?;
                }
            }
            Ok(())
        },
    )?;
    Ok(last)
}

struct Chunk {
    id: [u8; 4],
    size: u64,
    start: u64,
    end: u64,
}

// The visitor starts at each payload and may read only the parts it needs.
// The shared budget covers both outer chunks and INFO subchunks.
fn scan_chunks<R: Read + Seek + ?Sized>(
    reader: &mut R,
    mut offset: u64,
    end: u64,
    remaining: &mut usize,
    mut visit: impl FnMut(&mut R, Chunk, &mut usize) -> Result<(), WavCalibrationError>,
) -> Result<(), WavCalibrationError> {
    while offset < end {
        *remaining = remaining
            .checked_sub(1)
            .ok_or(WavCalibrationError::TooManyChunks)?;
        if end - offset < CHUNK_HEADER_BYTES {
            return Err(WavCalibrationError::Invalid("Incomplete WAV chunk header"));
        }
        let id = read_bytes::<4, _>(reader)?;
        let size = u64::from(u32::from_le_bytes(read_bytes::<4, _>(reader)?));
        // offset and size can each be at most u32::MAX + 8, so these sums fit u64.
        let start = offset + CHUNK_HEADER_BYTES;
        let payload_end = start + size;
        let padded_end = payload_end + size % 2;
        if padded_end > end {
            return Err(WavCalibrationError::Invalid(
                "WAV chunk payload or padding exceeds its container",
            ));
        }
        visit(
            reader,
            Chunk {
                id,
                size,
                start,
                end: payload_end,
            },
            remaining,
        )?;
        reader.seek(SeekFrom::Start(payload_end))?;
        if payload_end != padded_end && read_bytes::<1, _>(reader)? != [0] {
            return Err(WavCalibrationError::Invalid(
                "WAV chunk has nonzero padding",
            ));
        }
        offset = padded_end;
    }
    Ok(())
}

fn read_bytes<const N: usize, R: Read + ?Sized>(reader: &mut R) -> io::Result<[u8; N]> {
    let mut buffer = [0; N];
    reader.read_exact(&mut buffer)?;
    Ok(buffer)
}

fn read_comment<R: Read + ?Sized>(
    reader: &mut R,
    size: u64,
) -> Result<Option<WavCalibrationMetadata>, WavCalibrationError> {
    const PREFIX_BYTES: usize = MIC_CALIBRATION_PREFIX.len();
    if size < PREFIX_BYTES as u64
        || read_bytes::<PREFIX_BYTES, _>(reader)? != MIC_CALIBRATION_PREFIX.as_bytes()
    {
        return Ok(None);
    }
    if size > MAX_CALIBRATION_COMMENT_SIZE as u64 {
        return Err(WavCalibrationError::CommentTooLarge);
    }
    let mut body = vec![0; size as usize - PREFIX_BYTES];
    reader.read_exact(&mut body)?;
    let json = str::from_utf8(&body)
        .map_err(WavCalibrationError::Utf8)?
        .trim_end_matches('\0');
    parse_comment_json(json).map(Some)
}

pub fn build_capture_metadata(
    channel_order: &[u16],
    calibration_snapshot: &Value,
) -> Result<WavCalibrationMetadata, String> {
    if channel_order.is_empty() {
        return Err("No recorded channels for WAV calibration".into());
    }
    let calibration =
        frozen_channel_calibrations(calibration_snapshot).map_err(|error| error.to_string())?;
    let recorded_channels = channel_order
        .iter()
        .copied()
        .enumerate()
        .map(|(wav_channel_index, physical)| {
            let frozen = calibration.get(&physical);
            let v2pa_factor = frozen.and_then(|channel| channel.v2pa_factor);
            RecordedChannelCalibration {
                wav_channel_index,
                physical_input_channel: Some(physical),
                v2pa_factor,
                standard_spl: v2pa_factor
                    .and_then(|_| frozen.and_then(|channel| channel.standard_spl)),
                calibrated: v2pa_factor.is_some(),
            }
        })
        .collect();
    Ok(WavCalibrationMetadata { recorded_channels })
}

pub fn build_single_channel_metadata(
    physical_input_channel: u16,
    calibration_snapshot: &Value,
) -> Result<WavCalibrationMetadata, String> {
    build_capture_metadata(&[physical_input_channel], calibration_snapshot)
}

#[derive(Debug, PartialEq)]
pub struct ImportedWavCalibration {
    pub calibration: Value,
    pub uncalibrated_config_channels: Vec<u16>,
}

/// Resolve a validated `(wav_channel, config_channel)` mapping. Database
/// lookup is lazy, and the existing DB entry is kept verbatim on fallback.
/// Uncalibrated channels are reported separately for the caller's warnings.
pub fn resolve_imported_wav_calibration<E>(
    wav: &Result<Option<WavCalibrationMetadata>, WavCalibrationError>,
    channel_mapping: &[(u16, u16)],
    enabled: bool,
    mut db_entry: impl FnMut(u16) -> Result<Option<Value>, E>,
) -> Result<ImportedWavCalibration, E> {
    let mut calibration = Map::new();
    let mut uncalibrated_config_channels = Vec::new();
    if enabled {
        let mut by_wav_channel = BTreeMap::new();
        if let Ok(Some(wav)) = wav {
            by_wav_channel.extend(
                wav.recorded_channels
                    .iter()
                    .map(|channel| (channel.wav_channel_index, channel.v2pa_factor)),
            );
        }
        for &(wav_channel, config_channel) in channel_mapping {
            let entry = match by_wav_channel.get(&usize::from(wav_channel)) {
                Some(factor) => factor.map(|factor| json!({"deviation_value": factor})),
                None => db_entry(config_channel)?,
            };
            if let Some(entry) = entry {
                calibration.insert(format!("In{}", u32::from(config_channel) + 1), entry);
            } else {
                uncalibrated_config_channels.push(config_channel);
            }
        }
    }
    Ok(ImportedWavCalibration {
        calibration: Value::Object(calibration),
        uncalibrated_config_channels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{playback_wav::WavStream, wav_validation::validate_wav_and_hash};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::io::Cursor;

    // Exact LIST chunks emitted by SpeakerAnomalyDetection's Python writers
    // (develop 02f666a07fd8cf3700ec6bc5d0ab776f1eedf0aa and
    // develop_miwu a397fff1ee0c1e22d291cfbcc840aadb0b5ef073).
    const DEVELOP: &[u8] = b"LIST\xe6\0\0\0INFOICMT\xd9\0\0\0mic_calibration={\"recorded_channels\":[\
        {\"wav_channel_index\":0,\"v2pa_factor\":1.0023744672545722,\"standard_spl\":94.0,\"calibrated\":true},\
        {\"wav_channel_index\":1,\"v2pa_factor\":null,\"standard_spl\":null,\"calibrated\":false}]}\0\0";
    const MIWU: &[u8] = b"LIST\x1c\x01\0\0INFOICMT\x0f\x01\0\0mic_calibration={\"recorded_channels\":[\
        {\"wav_channel_index\":0,\"v2pa_factor\":1.0023744672545722,\"standard_spl\":94.0,\"calibrated\":true,\"physical_input_channel\":2},\
        {\"wav_channel_index\":1,\"v2pa_factor\":null,\"standard_spl\":null,\"calibrated\":false,\"physical_input_channel\":0}]}\0\0";
    const UNCALIBRATED: &str = r#"{"recorded_channels":[{"wav_channel_index":1,"v2pa_factor":null,"standard_spl":null,"calibrated":false}]}"#;
    const PCM: &[u8] = b"\0\0\x01\0\xfe\xff\x03\0";

    fn pcm_wav() -> Vec<u8> {
        let mut file = b"RIFF,\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data\x08\0\0\0".to_vec();
        file.extend_from_slice(PCM);
        file
    }

    // Deliberately independent fixture construction for reader tests.
    fn fixture(chunks: &[&[u8]]) -> Vec<u8> {
        let mut file = pcm_wav();
        for chunk in chunks {
            file.extend_from_slice(chunk);
        }
        let riff_len = (file.len() - 8) as u32;
        file[4..8].copy_from_slice(&riff_len.to_le_bytes());
        file
    }

    fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut chunk = id.to_vec();
        chunk.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        chunk.extend_from_slice(payload);
        if payload.len() % 2 != 0 {
            chunk.push(0);
        }
        chunk
    }

    fn info(subchunks: &[&[u8]]) -> Vec<u8> {
        let mut contents = b"INFO".to_vec();
        for subchunk in subchunks {
            contents.extend_from_slice(subchunk);
        }
        chunk(b"LIST", &contents)
    }

    fn mic_comment(json: &str) -> Vec<u8> {
        chunk(b"ICMT", format!("mic_calibration={json}\0").as_bytes())
    }

    fn read(bytes: Vec<u8>) -> Result<Option<WavCalibrationMetadata>, WavCalibrationError> {
        read_from_reader(&mut Cursor::new(bytes))
    }

    fn reference_metadata() -> WavCalibrationMetadata {
        WavCalibrationMetadata {
            recorded_channels: vec![
                RecordedChannelCalibration {
                    wav_channel_index: 0,
                    physical_input_channel: Some(2),
                    v2pa_factor: Some(1.0023744672545722),
                    standard_spl: Some(94.0),
                    calibrated: true,
                },
                RecordedChannelCalibration {
                    wav_channel_index: 1,
                    physical_input_channel: Some(0),
                    v2pa_factor: None,
                    standard_spl: None,
                    calibrated: false,
                },
            ],
        }
    }

    #[test]
    fn reads_pinned_universal_python_fixtures_and_writes_identical_miwu_bytes() {
        let expected = reference_metadata();
        let mut legacy_expected = expected.clone();
        for channel in &mut legacy_expected.recorded_channels {
            channel.physical_input_channel = None;
        }
        assert_eq!(
            read(fixture(&[DEVELOP])).unwrap(),
            Some(legacy_expected.clone())
        );
        assert!(legacy_expected.to_comment_payload().is_err());
        assert_eq!(read(fixture(&[MIWU])).unwrap(), Some(expected.clone()));
        // Exact parity with the Python writer is independent of the Rust reader.
        assert_eq!(expected.encode_info_list_chunk().unwrap(), MIWU);
    }

    #[test]
    fn round_trip_patches_riff_size_preserves_pcm_and_seeks_from_nonzero_cursor() {
        let mut metadata = reference_metadata();
        for (channel, parity) in [(2, 1), (12, 0)] {
            metadata.recorded_channels[0].physical_input_channel = Some(channel);
            let payload = metadata.to_comment_payload().unwrap();
            assert!(payload.starts_with(b"mic_calibration="));
            assert_eq!(payload.len() % 2, parity);
            assert_eq!(&payload[payload.len() - 2..], b"}\0");
            let trailer = metadata.encode_info_list_chunk().unwrap();
            assert_eq!(&trailer[..4], b"LIST");
            assert_eq!(&trailer[8..16], b"INFOICMT");
            assert_eq!(&trailer[4..8], &((trailer.len() - 8) as u32).to_le_bytes());
            assert_eq!(&trailer[16..20], &(payload.len() as u32).to_le_bytes());
            assert_eq!(&trailer[20..20 + payload.len()], payload);
            assert_eq!(&trailer[20 + payload.len()..], &vec![0; parity]);

            let original = pcm_wav();
            let wav = append_trailer_to_wav(original.clone(), &trailer).unwrap();
            assert_eq!(&wav[4..8], &((wav.len() - 8) as u32).to_le_bytes());
            let mut cursor = Cursor::new(wav);
            cursor.set_position(46);
            #[cfg(windows)]
            let reader: &mut dyn crate::record_analysis::imported::OriginalWavReader = &mut cursor;
            #[cfg(not(windows))]
            let reader = &mut cursor;
            assert_eq!(read_from_reader(reader).unwrap(), Some(metadata.clone()));
            let (info, digest) = validate_wav_and_hash(&mut cursor, 48000).unwrap();
            assert_eq!(info.frames, 2);
            assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(PCM)));
            assert_eq!(
                digest,
                validate_wav_and_hash(&mut Cursor::new(original), 48000)
                    .unwrap()
                    .1
            );
            cursor.set_position(0);
            assert_eq!(WavStream::open(cursor).unwrap().info().frames, 2);
        }
    }

    #[test]
    fn skips_unrelated_tags_keeps_last_valid_and_rejects_any_corrupt_mic_comment() {
        let valid = mic_comment(UNCALIBRATED);
        let other_tag = chunk(b"INAM", b"test\0");
        let other_comment = chunk(b"ICMT", b"unrelated\xff\0");
        let mixed = info(&[&other_tag, &other_comment, &valid]);
        let mut file = fixture(&[DEVELOP, &mixed]);
        file.extend_from_slice(MIWU); // bytes beyond the declared RIFF never count
        assert_eq!(
            read(file).unwrap(),
            Some(parse_comment_json(UNCALIBRATED).unwrap())
        );
        assert_eq!(
            read(fixture(&[&info(&[&other_tag, &other_comment])])).unwrap(),
            None
        );
        assert_eq!(
            read(fixture(&[&info(&[&valid, &MIWU[12..], &other_comment])])).unwrap(),
            Some(reference_metadata())
        );
        for bad in [
            mic_comment("{broken"),
            chunk(b"ICMT", b"mic_calibration=\xff\0"),
        ] {
            assert!(read(fixture(&[&info(&[&bad, &valid]), MIWU])).is_err());
            assert!(read(fixture(&[MIWU, &info(&[&bad])])).is_err());
        }
    }

    #[test]
    fn riff_and_nested_chunk_bounds_and_padding_are_strict() {
        let odd = chunk(b"JUNK", b"x");
        assert_eq!(read(fixture(&[&odd])).unwrap(), None);
        let mut bad_pad = odd.clone();
        *bad_pad.last_mut().unwrap() = 1;
        for bad in [
            &bad_pad[..],
            &odd[..odd.len() - 1],
            b"JUNK\xff\xff\xff\xff",
            b"oops",
        ] {
            assert!(read(fixture(&[bad])).is_err());
            assert!(read(fixture(&[&info(&[bad])])).is_err());
        }
        let mut beyond_eof = fixture(&[MIWU]);
        beyond_eof.pop();
        assert!(read(beyond_eof).is_err());
        for (offset, bytes) in [(0, b"RF64"), (8, b"AVI "), (4, b"\x03\0\0\0")] {
            let mut bad_header = pcm_wav();
            bad_header[offset..offset + 4].copy_from_slice(bytes);
            assert!(read(bad_header).is_err());
        }
        assert_eq!(
            riff_size_for_total_file(MAX_RIFF_SIZE + 8).unwrap(),
            u32::MAX
        );
        for size in [0, 11, MAX_RIFF_SIZE + 9, u64::MAX] {
            assert!(riff_size_for_total_file(size).is_err());
        }
    }

    #[test]
    fn bounds_chunk_traversal_including_info_subchunks() {
        let empty = chunk(b"JUNK", b"");
        let at_limit = vec![empty.as_slice(); MAX_CHUNKS - 2]; // plus fmt and data
        assert_eq!(read(fixture(&at_limit)).unwrap(), None);
        assert!(matches!(
            read(fixture(&[&at_limit[..], &[empty.as_slice()]].concat())),
            Err(WavCalibrationError::TooManyChunks)
        ));
        assert!(matches!(
            read(fixture(&[&info(&at_limit)])),
            Err(WavCalibrationError::TooManyChunks)
        ));
    }

    #[test]
    fn comment_size_cap_counts_prefix_and_terminator_but_ignores_unrelated_comments() {
        let mut body = UNCALIBRATED.to_string();
        body.push_str(
            &" ".repeat(
                MAX_CALIBRATION_COMMENT_SIZE - MIC_CALIBRATION_PREFIX.len() - 1 - body.len(),
            ),
        );
        assert!(read(fixture(&[&info(&[&mic_comment(&body)])]))
            .unwrap()
            .is_some());
        body.push(' ');
        assert!(matches!(
            read(fixture(&[&info(&[&mic_comment(&body)]), MIWU])),
            Err(WavCalibrationError::CommentTooLarge)
        ));
        let other = chunk(b"ICMT", &vec![b'x'; MAX_CALIBRATION_COMMENT_SIZE + 1]);
        assert_eq!(
            read(fixture(&[&info(&[&other]), MIWU])).unwrap(),
            Some(reference_metadata())
        );

        let metadata = WavCalibrationMetadata {
            recorded_channels: (0..20_000)
                .map(|wav_channel_index| RecordedChannelCalibration {
                    wav_channel_index,
                    physical_input_channel: Some(0),
                    v2pa_factor: None,
                    standard_spl: None,
                    calibrated: false,
                })
                .collect(),
        };
        assert!(matches!(
            metadata.to_comment_payload(),
            Err(WavCalibrationError::CommentTooLarge)
        ));
    }

    #[test]
    fn distinguishes_missing_keys_from_null_and_enforces_strict_json_types() {
        let base: Value = serde_json::from_str(UNCALIBRATED).unwrap();
        let entry = &base["recorded_channels"][0];
        let mut optional_fields = base.clone();
        optional_fields["backend"] = Value::Null;
        optional_fields["recorded_channels"][0]["physical_input_channel"] = Value::Null;
        optional_fields["recorded_channels"][0]["standard_spl"] = json!(-2.0);
        let parsed = parse_comment_json(&optional_fields.to_string()).unwrap();
        assert_eq!(parsed.recorded_channels[0].physical_input_channel, None);
        assert_eq!(parsed.recorded_channels[0].standard_spl, Some(-2.0));
        for field in [
            "wav_channel_index",
            "calibrated",
            "v2pa_factor",
            "standard_spl",
        ] {
            let mut test = base.clone();
            test["recorded_channels"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(
                parse_comment_json(&test.to_string()).is_err(),
                "missing {field}"
            );
        }
        for (field, invalid) in [
            (
                "wav_channel_index",
                vec![json!(null), json!(true), json!(-1), json!(1.0), json!("1")],
            ),
            (
                "physical_input_channel",
                vec![json!(true), json!(-1), json!(1.0), json!("1"), json!(65536)],
            ),
            ("calibrated", vec![json!(null), json!(0), json!("false")]),
            (
                "v2pa_factor",
                vec![json!(1.0), json!(0), json!(false), json!("1")],
            ),
            ("standard_spl", vec![json!(true), json!("94.0")]),
        ] {
            for value in invalid {
                let mut test = base.clone();
                test["recorded_channels"][0][field] = value;
                assert!(parse_comment_json(&test.to_string()).is_err(), "{test}");
            }
        }
        let mut calibrated = base.clone();
        calibrated["recorded_channels"][0]["calibrated"] = json!(true);
        for factor in [json!(null), json!(0), json!(-1), json!(false), json!("1.0")] {
            calibrated["recorded_channels"][0]["v2pa_factor"] = factor;
            assert!(
                parse_comment_json(&calibrated.to_string()).is_err(),
                "{calibrated}"
            );
        }
        for bad in [
            json!([]),
            json!({}),
            json!({"recorded_channels": []}),
            json!({"recorded_channels": [false]}),
            json!({"recorded_channels": [entry, entry]}),
        ] {
            assert!(parse_comment_json(&bad.to_string()).is_err(), "{bad}");
        }
        assert!(parse_comment_json(
            &UNCALIBRATED.replace("\"standard_spl\":null", "\"standard_spl\":1e999")
        )
        .is_err());
        let mut invalid_write = reference_metadata();
        invalid_write.recorded_channels[1].v2pa_factor = Some(1.0);
        assert!(invalid_write.to_comment_payload().is_err());
        invalid_write.recorded_channels[1].v2pa_factor = None;
        invalid_write.recorded_channels[0].standard_spl = Some(f64::NAN);
        assert!(invalid_write.to_comment_payload().is_err());
    }

    #[test]
    fn builds_channel_metadata_in_capture_order_and_zero_based_for_mono() {
        let snapshot = json!({
            "hardware_id": 3, "calibration_revision": 4,
            "channels": [[0, false, 0, 94.0], [2, true, 1, 94.0], [3, true, 1, 401.0]],
            "channel_standard_spls": [[0, 114.0], [2, 94.0], [3, 114.0]]
        });
        let channels = build_capture_metadata(&[2, 0, 3, 1], &snapshot)
            .unwrap()
            .recorded_channels;
        assert_eq!(
            channels
                .iter()
                .map(|ch| (ch.wav_channel_index, ch.physical_input_channel))
                .collect::<Vec<_>>(),
            [(0, Some(2)), (1, Some(0)), (2, Some(3)), (3, Some(1))]
        );
        let factor = 20e-6 * 10.0_f64.powf(94.0 / 20.0);
        assert!(channels[0].calibrated);
        assert_eq!(channels[0].v2pa_factor, Some(factor));
        assert_eq!(channels[0].standard_spl, Some(94.0));
        assert!(channels[1..]
            .iter()
            .all(|ch| !ch.calibrated && ch.v2pa_factor.is_none() && ch.standard_spl.is_none()));
        assert_eq!(
            build_single_channel_metadata(2, &snapshot)
                .unwrap()
                .recorded_channels,
            [channels[0].clone()]
        );
        assert!(build_capture_metadata(&[], &snapshot).is_err());
        assert!(build_capture_metadata(&[0], &json!({"channels": false})).is_err());
        assert!(
            !build_single_channel_metadata(2, &json!({"kind":"NONE"}))
                .unwrap()
                .recorded_channels[0]
                .calibrated
        );
    }

    fn db_entry(index: u16) -> Option<Value> {
        (index != 3).then(|| json!({"deviation_value": f64::from(index) + 4.0}))
    }

    #[test]
    fn import_resolution_uses_wav_columns_and_only_queries_db_for_fallback() {
        let wav = read(fixture(&[MIWU]));
        let mapping = [(0, 1), (1, 0), (2, 2), (3, 3)];
        let mut looked_up = Vec::new();
        let resolved = resolve_imported_wav_calibration(&wav, &mapping, true, |index| {
            looked_up.push(index);
            Ok::<_, ()>(db_entry(index))
        })
        .unwrap();
        assert_eq!(looked_up, [2, 3]);
        assert_eq!(
            resolved.calibration,
            json!({"In2":{"deviation_value":1.0023744672545722}, "In3":{"deviation_value":6.0}})
        );
        assert_eq!(resolved.uncalibrated_config_channels, [0, 3]);
        assert!(resolve_imported_wav_calibration(&wav, &mapping[..2], true, |_| Err(())).is_ok());
        assert_eq!(
            resolve_imported_wav_calibration(&wav, &mapping, true, |_| Err(())),
            Err(())
        );
        let disabled =
            resolve_imported_wav_calibration(&wav, &mapping, false, |_| Err(())).unwrap();
        assert_eq!(disabled.calibration, json!({}));
        assert!(disabled.uncalibrated_config_channels.is_empty());
    }

    #[test]
    fn missing_corrupt_and_nonuniversal_metadata_fall_back_to_db() {
        let nonuniversal = mic_comment(&UNCALIBRATED.replacen('{', r#"{"backend":"vkinging","#, 1));
        let hardware_specific = read(fixture(&[&info(&[&nonuniversal]), MIWU]));
        assert!(matches!(
            hardware_specific,
            Err(WavCalibrationError::UnsupportedBackend)
        ));
        let corrupt = read(fixture(&[&info(&[&mic_comment("{")])]));
        assert!(corrupt.is_err());
        for wav in [hardware_specific, corrupt, read(pcm_wav())] {
            let resolved =
                resolve_imported_wav_calibration(&wav, &[(0, 1), (1, 0)], true, |index| {
                    Ok::<_, ()>(db_entry(index))
                })
                .unwrap();
            assert_eq!(
                resolved.calibration,
                json!({"In1":{"deviation_value":4.0}, "In2":{"deviation_value":5.0}})
            );
            assert!(resolved.uncalibrated_config_channels.is_empty());
        }
    }
}

#[cfg(test)]
pub(crate) fn append_trailer_to_wav(
    mut wav: Vec<u8>,
    trailer: &[u8],
) -> Result<Vec<u8>, WavCalibrationError> {
    if !wav.starts_with(b"RIFF") || wav.get(8..12) != Some(b"WAVE") {
        return Err(WavCalibrationError::Invalid("Not a RIFF/WAVE file"));
    }
    let total = (wav.len() as u64)
        .checked_add(trailer.len() as u64)
        .ok_or(WavCalibrationError::RiffSize)?;
    let size = riff_size_for_total_file(total)?;
    wav.extend_from_slice(trailer);
    wav[4..8].copy_from_slice(&size.to_le_bytes());
    Ok(wav)
}
