//! Segment record framing and checksum validation.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

use super::Chunk;

/// Framing before each payload: u32 length, u32 items, u32 CRC-32C.
pub(super) const HEADER_LEN: usize = 12;
/// Read buffer for checking segments at open; payloads stream through it.
pub(super) const COUNT_BUFFER: usize = 64 * 1024;

/// Write a header and payload; a failed write may leave a torn record.
pub(super) fn write_record(file: &mut impl Write, record: &[u8], items: u32) -> io::Result<()> {
    let len = u32::try_from(record.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "record length exceeds u32"))?;
    let mut header = [0; HEADER_LEN];
    header[..4].copy_from_slice(&len.to_le_bytes());
    header[4..8].copy_from_slice(&items.to_le_bytes());
    let crc = crc32c(&[&header[4..8], record]);
    header[8..].copy_from_slice(&crc.to_le_bytes());
    file.write_all(&header)?;
    file.write_all(record)
}

/// Count the items of the records in a segment of `size` bytes, up to the
/// first torn or corrupt one, so a damaged header cannot inflate the count.
/// Payloads are checksummed as they stream past, never held whole.
pub(super) fn count_items(path: &Path, size: u64) -> u64 {
    let Ok(file) = File::open(path) else {
        return 0;
    };
    let mut reader = BufReader::with_capacity(COUNT_BUFFER, file);
    let mut header = [0u8; HEADER_LEN];
    let (mut pos, mut count) = (0u64, 0u64);
    while size - pos >= HEADER_LEN as u64 && reader.read_exact(&mut header).is_ok() {
        let (len, items, crc) = parse_header(&header);
        let end = pos + HEADER_LEN as u64 + u64::from(len);
        if end > size {
            break;
        }
        let mut actual = crc32c(&[&header[4..8]]);
        let mut left = len as usize;
        while left > 0 {
            let piece = match reader.fill_buf() {
                Ok(buf) if !buf.is_empty() => &buf[..buf.len().min(left)],
                _ => return count,
            };
            actual = crc32c::crc32c_append(actual, piece);
            let n = piece.len();
            reader.consume(n);
            left -= n;
        }
        if actual != crc {
            break;
        }
        pos = end;
        count += u64::from(items);
    }
    count
}

/// Split a header into (payload length, items, CRC-32C).
fn parse_header(header: &[u8; HEADER_LEN]) -> (u32, u32, u32) {
    let field =
        |i: usize| u32::from_le_bytes([header[i], header[i + 1], header[i + 2], header[i + 3]]);
    (field(0), field(4), field(8))
}

/// Add records from `reader`, positioned at `chunk.end` of a segment of
/// `size` bytes, to `chunk` until the body would exceed `max_bytes` (the
/// first record is always taken) or the segment ends. Returns true if it
/// stopped at a torn or corrupt record.
pub(super) fn read_records(
    reader: &mut impl Read,
    size: u64,
    chunk: &mut Chunk,
    max_bytes: usize,
) -> io::Result<bool> {
    while chunk.end < size {
        let mut header = [0; HEADER_LEN];
        match reader.read_exact(&mut header) {
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(true),
            result => result?,
        }
        let (len, items, crc) = parse_header(&header);
        if chunk.records != 0
            && (max_bytes == 0
                || chunk
                    .body
                    .len()
                    .checked_add(len as usize)
                    .is_none_or(|total| total > max_bytes))
        {
            break;
        }
        let start = chunk.body.len();
        // Bounded by what the segment holds, so a corrupt length cannot make
        // this allocate more.
        let left = size.saturating_sub(chunk.end + HEADER_LEN as u64);
        chunk
            .body
            .reserve((len as usize).min(usize::try_from(left).unwrap_or(usize::MAX)));
        reader
            .by_ref()
            .take(u64::from(len))
            .read_to_end(&mut chunk.body)?;
        let payload = &chunk.body[start..];
        if payload.len() != len as usize || crc32c(&[&header[4..8], payload]) != crc {
            chunk.body.truncate(start);
            return Ok(true);
        }
        chunk.items += u64::from(items);
        chunk.records += 1;
        chunk.end += HEADER_LEN as u64 + u64::from(len);
    }
    Ok(false)
}

/// CRC-32C (Castagnoli) of the concatenated `parts`.
pub(super) fn crc32c(parts: &[&[u8]]) -> u32 {
    parts
        .iter()
        .fold(0, |crc, part| crc32c::crc32c_append(crc, part))
}
