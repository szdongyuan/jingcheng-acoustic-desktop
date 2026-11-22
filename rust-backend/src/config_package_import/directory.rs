//! Bounds the central directory before the ZIP parser allocates its index.

use std::cell::Cell;
use std::io::{self, Read, Seek, SeekFrom};

use super::{check_cancelled, invalid, Result, MAX_ENTRIES, MAX_EXPANDED_BYTES};

const MAX_CENTRAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = MAX_EXPANDED_BYTES + 128 * 1024 * 1024;
const EOCD_LEN: usize = 22;
const ZIP64_LOCATOR_LEN: u64 = 20;
const CENTRAL_HEADER_LEN: usize = 46;
const MAX_METADATA_SEARCH_BYTES: u64 = 128 * 1024;

const EOCD_MAGIC: &[u8; 4] = b"PK\x05\x06";
const ZIP64_EOCD_MAGIC: &[u8; 4] = b"PK\x06\x06";

#[derive(Clone, Copy)]
pub(super) struct Directory {
    pub start: u64,
    pub count: usize,
    eocd: u64,
    zip64_eocd: Option<u64>,
}

struct Footer {
    start: u64,
    size: u64,
    end: u64,
    count: u64,
    eocd: u64,
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn footer(source: &mut (impl Read + Seek)) -> Result<Footer> {
    let length = source.seek(SeekFrom::End(0))?;
    if !(EOCD_LEN as u64..=MAX_ARCHIVE_BYTES).contains(&length) {
        return Err(invalid("ZIP 文件大小超出限制"));
    }
    let tail_len = length.min((EOCD_LEN + usize::from(u16::MAX)) as u64) as usize;
    let tail_start = length - tail_len as u64;
    let mut tail = vec![0; tail_len];
    source.seek(SeekFrom::Start(tail_start))?;
    source.read_exact(&mut tail)?;
    let index = (0..=tail_len - EOCD_LEN)
        .rev()
        .find(|&index| {
            &tail[index..index + 4] == EOCD_MAGIC
                && index + EOCD_LEN + usize::from(u16_at(&tail, index + 20)) == tail_len
        })
        .ok_or_else(|| invalid("ZIP 中央目录尾记录缺失"))?;
    let record = &tail[index..index + EOCD_LEN];
    let end = tail_start + index as u64;
    let count = u16_at(record, 10);
    let size = u32_at(record, 12);
    let start = u32_at(record, 16);
    if u16_at(record, 4) != 0 || u16_at(record, 6) != 0 || u16_at(record, 8) != count {
        return Err(invalid("不支持分卷 ZIP"));
    }
    if let Some(locator_start) = end.checked_sub(ZIP64_LOCATOR_LEN) {
        source.seek(SeekFrom::Start(locator_start))?;
        let mut locator = [0; ZIP64_LOCATOR_LEN as usize];
        source.read_exact(&mut locator)?;
        if &locator[..4] == b"PK\x06\x07" {
            return zip64_footer(source, &locator, locator_start, count, size, start);
        }
    }
    if count == u16::MAX || size == u32::MAX || start == u32::MAX {
        return Err(invalid("ZIP64 中央目录尾记录缺失"));
    }
    Ok(Footer {
        start: u64::from(start),
        size: u64::from(size),
        end,
        count: u64::from(count),
        eocd: end,
    })
}

fn zip64_footer(
    source: &mut (impl Read + Seek),
    locator: &[u8],
    locator_start: u64,
    count: u16,
    size: u32,
    start: u32,
) -> Result<Footer> {
    const RECORD_LEN: u64 = 56;
    let end = u64_at(locator, 8);
    if u32_at(locator, 4) != 0
        || u32_at(locator, 16) != 1
        || end
            .checked_add(RECORD_LEN)
            .is_none_or(|position| position > locator_start)
        || locator_start.saturating_sub(end) > MAX_METADATA_SEARCH_BYTES
    {
        return Err(invalid("ZIP64 中央目录定位记录无效"));
    }
    source.seek(SeekFrom::Start(end))?;
    let mut record = [0; RECORD_LEN as usize];
    source.read_exact(&mut record)?;
    let footer = Footer {
        start: u64_at(&record, 48),
        size: u64_at(&record, 40),
        count: u64_at(&record, 32),
        end,
        eocd: locator_start + ZIP64_LOCATOR_LEN,
    };
    if &record[..4] != ZIP64_EOCD_MAGIC
        || u64_at(&record, 4).checked_add(12) != Some(locator_start - end)
        || u32_at(&record, 16) != 0
        || u32_at(&record, 20) != 0
        || u64_at(&record, 24) != footer.count
        || (count != u16::MAX && u64::from(count) != footer.count)
        || (size != u32::MAX && u64::from(size) != footer.size)
        || (start != u32::MAX && u64::from(start) != footer.start)
    {
        return Err(invalid("ZIP64 中央目录尾记录无效"));
    }
    Ok(footer)
}

pub(super) fn inspect(
    source: &mut (impl Read + Seek),
    cancelled: &dyn Fn() -> bool,
) -> Result<Directory> {
    let Footer {
        start,
        size,
        end,
        count,
        eocd,
    } = footer(source)?;
    if count > MAX_ENTRIES as u64
        || size > MAX_CENTRAL_BYTES
        || count * CENTRAL_HEADER_LEN as u64 > size
        || start.checked_add(size) != Some(end)
    {
        return Err(invalid("ZIP 中央目录超出限制或长度不一致"));
    }
    let mut position = start;
    for _ in 0..count {
        check_cancelled(cancelled)?;
        let mut header = [0; CENTRAL_HEADER_LEN];
        if end - position < CENTRAL_HEADER_LEN as u64 {
            return Err(invalid("ZIP 中央目录条目不完整"));
        }
        source.seek(SeekFrom::Start(position))?;
        source.read_exact(&mut header)?;
        if &header[..4] != b"PK\x01\x02" || u16_at(&header, 34) != 0 {
            return Err(invalid("ZIP 中央目录条目无效"));
        }
        let attributes = u32_at(&header, 38);
        if attributes & 0x400 != 0 || (attributes >> 16) & 0o170000 == 0o120000 {
            return Err(invalid("ZIP 包含链接、特殊文件或 Windows 重解析点"));
        }
        let name_len = u64::from(u16_at(&header, 28));
        let entry_len = CENTRAL_HEADER_LEN as u64
            + name_len
            + u64::from(u16_at(&header, 30))
            + u64::from(u16_at(&header, 32));
        if name_len == 0 || entry_len > end - position {
            return Err(invalid("ZIP 中央目录条目长度无效"));
        }
        position += entry_len;
    }
    if position != end {
        return Err(invalid("ZIP 中央目录条目数不一致"));
    }
    Ok(Directory {
        start,
        count: count as usize,
        eocd,
        zip64_eocd: (end != eocd).then_some(end),
    })
}

/// During index construction, only the verified end records may be parsed.
/// The ZIP library can otherwise retry earlier record signatures after an
/// invalid index, allocating from an unverified entry count on each retry.
pub(super) struct CheckedReader<'a, R> {
    source: R,
    directory: Directory,
    indexing: &'a Cell<bool>,
    cancelled: &'a dyn Fn() -> bool,
}

impl Directory {
    pub fn check_index<'a, R>(
        self,
        source: R,
        indexing: &'a Cell<bool>,
        cancelled: &'a dyn Fn() -> bool,
    ) -> CheckedReader<'a, R> {
        CheckedReader {
            source,
            directory: self,
            indexing,
            cancelled,
        }
    }
}

impl<R: Read> Read for CheckedReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.indexing.get() && (self.cancelled)() {
            return Err(io::Error::other(
                "cancelled while indexing configuration package",
            ));
        }
        self.source.read(buffer)
    }
}

impl<R: Read + Seek> Seek for CheckedReader<'_, R> {
    fn seek(&mut self, destination: SeekFrom) -> io::Result<u64> {
        let position = self.source.seek(destination)?;
        if !self.indexing.get()
            || position == self.directory.eocd
            || Some(position) == self.directory.zip64_eocd
        {
            return Ok(position);
        }
        if position
            < self
                .directory
                .start
                .saturating_sub(MAX_METADATA_SEARCH_BYTES)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ZIP index search outside checked bounds",
            ));
        }
        let mut marker = [0; 4];
        match self.source.read_exact(&mut marker) {
            Ok(()) if &marker == EOCD_MAGIC || &marker == ZIP64_EOCD_MAGIC => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unverified ZIP end record",
                ));
            }
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {}
            Err(error) => return Err(error),
        }
        self.source.seek(SeekFrom::Start(position))
    }
}
