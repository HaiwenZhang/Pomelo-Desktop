//! Allegro numeric byte order, absolute four-byte string alignment, and paged sequential reads.

use crate::{
    ImportContext, ImportError, TextEncoding,
    source::{BrdSource, PagedFile},
};
use std::{borrow::Cow, cell::RefCell};

const SEQUENTIAL_WINDOW_BYTES: usize = 1024 * 1024;

/// Only text fields enter the detector; never feed record keys, padding or model payloads.
struct TextSample {
    detector: chardetng::EncodingDetector,
    utf8: bool,
    remaining: usize,
}

impl TextSample {
    fn new() -> Self {
        Self {
            detector: chardetng::EncodingDetector::new(),
            utf8: true,
            remaining: 1024 * 1024,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.utf8 &= std::str::from_utf8(bytes).is_ok();
        if !bytes.is_ascii() && self.remaining > 0 {
            let count = bytes.len().min(self.remaining).min(64 * 1024);
            self.detector.feed(&bytes[..count], false);
            // Text fields are independent strings, rather than pieces of one multibyte character.
            self.detector.feed(b" ", false);
            self.remaining -= count;
        }
    }

    fn encoding(&self) -> TextEncoding {
        if self.utf8 {
            return TextEncoding::Utf8;
        }
        match self.detector.guess(None, false) {
            encoding if encoding == encoding_rs::GBK => TextEncoding::Gbk,
            encoding if encoding == encoding_rs::BIG5 => TextEncoding::Big5,
            encoding if encoding == encoding_rs::SHIFT_JIS => TextEncoding::ShiftJis,
            _ => TextEncoding::Windows1252,
        }
    }
}

enum ReaderBacking<'a> {
    Slice {
        bytes: &'a [u8],
        base: usize,
        end: usize,
    },
    Paged {
        file: &'a PagedFile,
        window: Vec<u8>,
        window_start: usize,
        window_len: usize,
        total_len: usize,
    },
}

pub struct Reader<'a> {
    backing: ReaderBacking<'a>,
    offset: usize,
    encoding: TextEncoding,
    packed_flags: Option<(usize, u16)>,
    sample: Option<RefCell<TextSample>>,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8], encoding: TextEncoding) -> Self {
        Self {
            backing: ReaderBacking::Slice {
                bytes,
                base: 0,
                end: bytes.len(),
            },
            offset: 0,
            encoding,
            packed_flags: None,
            sample: None,
        }
    }

    /// Read a slice representing `[base_offset .. base_offset + bytes.len()]` of a larger file,
    /// preserving absolute file offsets and 4-byte alignment checks.
    pub(super) fn with_base_offset(
        bytes: &'a [u8],
        base_offset: usize,
        encoding: TextEncoding,
    ) -> Self {
        Self {
            backing: ReaderBacking::Slice {
                bytes,
                base: base_offset,
                end: base_offset.saturating_add(bytes.len()),
            },
            offset: base_offset,
            encoding,
            packed_flags: None,
            sample: None,
        }
    }

    pub(super) fn from_source(source: &'a BrdSource, encoding: TextEncoding) -> Self {
        match source {
            BrdSource::Memory(bytes) => Self::new(bytes, encoding),
            BrdSource::Paged(file) => Self {
                backing: ReaderBacking::Paged {
                    file,
                    window: vec![0u8; SEQUENTIAL_WINDOW_BYTES],
                    window_start: 0,
                    window_len: 0,
                    total_len: file.len() as usize,
                },
                offset: 0,
                encoding,
                packed_flags: None,
                sample: None,
            },
        }
    }

    pub(super) fn detecting_source(source: &'a BrdSource) -> Self {
        let mut reader = Self::from_source(source, TextEncoding::Windows1252);
        reader.sample = Some(RefCell::new(TextSample::new()));
        reader
    }

    pub(super) fn detecting(bytes: &'a [u8]) -> Self {
        let mut reader = Self::new(bytes, TextEncoding::Windows1252);
        reader.sample = Some(RefCell::new(TextSample::new()));
        reader
    }

    pub(super) fn detected_encoding(&self) -> TextEncoding {
        self.sample
            .as_ref()
            .map_or(self.encoding, |sample| sample.borrow().encoding())
    }

    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn length(&self) -> usize {
        match &self.backing {
            ReaderBacking::Slice { end, .. } => *end,
            ReaderBacking::Paged { total_len, .. } => *total_len,
        }
    }

    pub fn ensure(&self, count: usize) -> Result<(), ImportError> {
        let length = self.length();
        if self
            .offset
            .checked_add(count)
            .is_none_or(|end| end > length)
        {
            return Err(ImportError::OutOfBounds {
                offset: self.offset,
                requested: count,
                length,
            });
        }
        Ok(())
    }

    pub fn seek(&mut self, offset: usize) -> Result<(), ImportError> {
        let length = self.length();
        let min_offset = match &self.backing {
            ReaderBacking::Slice { base, .. } => *base,
            ReaderBacking::Paged { .. } => 0,
        };
        if offset < min_offset || offset > length {
            return Err(ImportError::OutOfBounds {
                offset,
                requested: 0,
                length,
            });
        }
        self.offset = offset;
        Ok(())
    }

    pub fn skip(&mut self, count: usize) -> Result<(), ImportError> {
        self.ensure(count)?;
        self.offset += count;
        Ok(())
    }

    fn read_byte_at(&mut self, pos: usize) -> Result<u8, ImportError> {
        let length = self.length();
        if pos >= length {
            return Err(ImportError::OutOfBounds {
                offset: pos,
                requested: 1,
                length,
            });
        }
        match &mut self.backing {
            ReaderBacking::Slice { bytes, base, .. } => Ok(bytes[pos - *base]),
            ReaderBacking::Paged {
                file,
                window,
                window_start,
                window_len,
                ..
            } => {
                if pos < *window_start || pos >= *window_start + *window_len {
                    let read = file.read_window(pos as u64, window)?;
                    *window_start = pos;
                    *window_len = read;
                    if read == 0 {
                        return Err(ImportError::OutOfBounds {
                            offset: pos,
                            requested: 1,
                            length,
                        });
                    }
                }
                Ok(window[pos - *window_start])
            }
        }
    }

    fn copy_into(&mut self, pos: usize, dest: &mut [u8]) -> Result<(), ImportError> {
        let count = dest.len();
        let length = self.length();
        if pos.checked_add(count).is_none_or(|end| end > length) {
            return Err(ImportError::OutOfBounds {
                offset: pos,
                requested: count,
                length,
            });
        }
        if count == 0 {
            return Ok(());
        }
        match &mut self.backing {
            ReaderBacking::Slice { bytes, base, .. } => {
                let start = pos - *base;
                dest.copy_from_slice(&bytes[start..start + count]);
                Ok(())
            }
            ReaderBacking::Paged {
                file,
                window,
                window_start,
                window_len,
                ..
            } => {
                if pos >= *window_start && pos + count <= *window_start + *window_len {
                    let start = pos - *window_start;
                    dest.copy_from_slice(&window[start..start + count]);
                    return Ok(());
                }
                if count <= window.len() {
                    let read = file.read_window(pos as u64, window)?;
                    *window_start = pos;
                    *window_len = read;
                    if read < count {
                        return Err(ImportError::OutOfBounds {
                            offset: pos,
                            requested: count,
                            length,
                        });
                    }
                    dest.copy_from_slice(&window[..count]);
                    Ok(())
                } else {
                    file.read_range(pos as u64, dest)
                }
            }
        }
    }

    fn read<const N: usize>(&mut self) -> Result<[u8; N], ImportError> {
        self.ensure(N)?;
        let mut result = [0; N];
        self.copy_into(self.offset, &mut result)?;
        self.offset += N;
        Ok(result)
    }

    /// V15 consumes one byte for the tag, then exposes the packed ten-bit flags.
    pub fn record_type(&mut self, version: u16) -> Result<u8, ImportError> {
        self.packed_flags = None;
        if version >= 160 {
            return Ok(self.u8()? as u8);
        }
        self.ensure(2)?;
        let mut raw = [0u8; 2];
        self.copy_into(self.offset, &mut raw)?;
        let tag = u16::from_le_bytes(raw);
        self.packed_flags = Some((self.offset + 1, tag & 0x3ff));
        self.offset += 1;
        Ok((tag >> 10) as u8)
    }

    /// Scan past aligned zero gaps permitted between V180+ record groups.
    /// Returns `Ok(Some(next_offset))` if a valid record tag follows on a 4-byte boundary.
    pub(super) fn scan_v180_zero_gap(
        &mut self,
        mut on_chunk: impl FnMut(usize) -> Result<(), ImportError>,
    ) -> Result<Option<usize>, ImportError> {
        let length = self.length();
        let mut next = self.offset;
        while next < length {
            let byte = self.read_byte_at(next)?;
            if byte != 0 {
                return Ok((next.is_multiple_of(4) && byte <= 0x3e).then_some(next));
            }
            if next.is_multiple_of(64 * 1024) {
                on_chunk(next)?;
            }
            next += 1;
        }
        Ok(None)
    }

    /// Logical byte values can exceed 255 for a packed V15 flags byte.
    pub fn u8(&mut self) -> Result<u16, ImportError> {
        let offset = self.offset;
        let raw = self.read::<1>()?[0];
        Ok(self
            .packed_flags
            .filter(|(position, _)| *position == offset)
            .map_or(u16::from(raw), |(_, flags)| flags))
    }

    pub fn u16(&mut self) -> Result<u16, ImportError> {
        Ok(u16::from_le_bytes(self.read()?))
    }
    pub fn i16(&mut self) -> Result<i16, ImportError> {
        Ok(i16::from_le_bytes(self.read()?))
    }
    pub fn u32(&mut self) -> Result<u32, ImportError> {
        Ok(u32::from_le_bytes(self.read()?))
    }
    pub fn i32(&mut self) -> Result<i32, ImportError> {
        Ok(i32::from_le_bytes(self.read()?))
    }

    pub(super) fn u16s(&mut self, count: usize) -> Result<Vec<u16>, ImportError> {
        self.fixed_array(count, 2, Self::u16)
    }
    pub(super) fn u32s(&mut self, count: usize) -> Result<Vec<u32>, ImportError> {
        self.fixed_array(count, 4, Self::u32)
    }
    pub(super) fn i32s(&mut self, count: usize) -> Result<Vec<i32>, ImportError> {
        self.fixed_array(count, 4, Self::i32)
    }
    fn fixed_array<T>(
        &mut self,
        count: usize,
        width: usize,
        read: fn(&mut Self) -> Result<T, ImportError>,
    ) -> Result<Vec<T>, ImportError> {
        // All fixed layouts declare at most 100 entries. Variable counts use a separate budget.
        if count > 100 {
            return Err(ImportError::InvalidRecord {
                offset: self.offset,
                field: "FIXED_ARRAY_COUNT",
                value: count as u64,
            });
        }
        self.ensure(count * width)?;
        (0..count).map(|_| read(self)).collect()
    }

    /// Two little-endian words, high word first, form one IEEE-754 double.
    pub fn float(&mut self) -> Result<f64, ImportError> {
        let high = u64::from(self.u32()?);
        let low = u64::from(self.u32()?);
        Ok(f64::from_bits((high << 32) | low))
    }

    pub fn fixed_string(&mut self, length: usize) -> Result<String, ImportError> {
        self.ensure(length)?;
        let start = self.offset;
        let value = match &self.backing {
            ReaderBacking::Slice { bytes, base, .. } => {
                let slice = &bytes[start - *base..start - *base + length];
                let end = slice.iter().position(|&byte| byte == 0).unwrap_or(length);
                self.decode(&slice[..end], start)?
            }
            ReaderBacking::Paged { .. } => {
                let mut buf = vec![0u8; length];
                self.copy_into(start, &mut buf)?;
                let end = buf.iter().position(|&byte| byte == 0).unwrap_or(length);
                self.decode(&buf[..end], start)?
            }
        };
        self.skip(length)?;
        self.align()?;
        Ok(value)
    }

    /// Borrow or read opaque bytes, retaining embedded NULs and absolute four-byte alignment.
    pub fn bytes(&mut self, length: usize) -> Result<Cow<'a, [u8]>, ImportError> {
        self.ensure(length)?;
        let start = self.offset;
        let out = match &self.backing {
            ReaderBacking::Slice { bytes, base, .. } => {
                Cow::Borrowed(&bytes[start - *base..start - *base + length])
            }
            ReaderBacking::Paged { .. } => {
                let mut buf = vec![0u8; length];
                self.copy_into(start, &mut buf)?;
                Cow::Owned(buf)
            }
        };
        self.skip(length)?;
        self.align()?;
        Ok(out)
    }

    pub fn cstring(&mut self) -> Result<String, ImportError> {
        let start = self.offset;
        let length = self.length();
        match &self.backing {
            ReaderBacking::Slice { bytes, base, .. } => {
                let base = *base;
                let end = (start..length)
                    .find(|&position| {
                        self.packed_flags
                            .filter(|(flag_position, _)| *flag_position == position)
                            .map_or(bytes[position - base] == 0, |(_, flags)| flags == 0)
                    })
                    .ok_or(ImportError::OutOfBounds {
                        offset: length,
                        requested: 1,
                        length,
                    })?;
                let value = self.decode(&bytes[start - base..end - base], start)?;
                self.offset = end + 1;
                self.align()?;
                Ok(value)
            }
            ReaderBacking::Paged { .. } => {
                let mut buf = Vec::new();
                let mut pos = start;
                while pos < length {
                    let byte = self.read_byte_at(pos)?;
                    let is_nul = self
                        .packed_flags
                        .filter(|(flag_position, _)| *flag_position == pos)
                        .map_or(byte == 0, |(_, flags)| flags == 0);
                    if is_nul {
                        let value = self.decode(&buf, start)?;
                        self.offset = pos + 1;
                        self.align()?;
                        return Ok(value);
                    }
                    buf.push(byte);
                    pos += 1;
                }
                Err(ImportError::OutOfBounds {
                    offset: length,
                    requested: 1,
                    length,
                })
            }
        }
    }

    /// String-table path: bounded allocation and cancellation during long byte scans.
    pub fn bounded_cstring(
        &mut self,
        max_bytes: usize,
        context: &ImportContext<'_>,
    ) -> Result<String, ImportError> {
        let start = self.offset;
        let length = self.length();
        let available = length - start;
        let budget = available.min(max_bytes.saturating_add(1));
        match &self.backing {
            ReaderBacking::Slice { bytes, base, .. } => {
                let base = *base;
                for chunk_start in (0..budget).step_by(64 * 1024) {
                    context.check_cancelled()?;
                    let chunk_end = budget.min(chunk_start + 64 * 1024);
                    if let Some(index) = bytes[start - base + chunk_start..start - base + chunk_end]
                        .iter()
                        .position(|&byte| byte == 0)
                    {
                        let end = start + chunk_start + index;
                        let value = self.decode(&bytes[start - base..end - base], start)?;
                        self.offset = end + 1;
                        self.align()?;
                        return Ok(value);
                    }
                }
            }
            ReaderBacking::Paged { .. } => {
                let mut buf = Vec::new();
                let mut scanned = 0usize;
                let mut chunk = [0u8; 4096];
                while scanned < budget {
                    if scanned.is_multiple_of(64 * 1024) {
                        context.check_cancelled()?;
                    }
                    let take = (budget - scanned).min(chunk.len());
                    self.copy_into(start + scanned, &mut chunk[..take])?;
                    if let Some(index) = chunk[..take].iter().position(|&byte| byte == 0) {
                        buf.extend_from_slice(&chunk[..index]);
                        let end = start + scanned + index;
                        let value = self.decode(&buf, start)?;
                        self.offset = end + 1;
                        self.align()?;
                        return Ok(value);
                    }
                    buf.extend_from_slice(&chunk[..take]);
                    scanned += take;
                }
            }
        }
        if available > max_bytes {
            Err(ImportError::IndexLimit {
                actual: max_bytes.saturating_add(1) as u64,
                limit: max_bytes as u64,
            })
        } else {
            Err(ImportError::OutOfBounds {
                offset: length,
                requested: 1,
                length,
            })
        }
    }

    pub(super) fn align(&mut self) -> Result<(), ImportError> {
        self.skip((4 - self.offset % 4) % 4)
    }

    fn decode(&self, bytes: &[u8], offset: usize) -> Result<String, ImportError> {
        if let Some(sample) = &self.sample {
            sample.borrow_mut().feed(bytes);
        }
        let selected = if matches!(self.encoding, TextEncoding::Auto) {
            // Header-only probes have no board-wide sample. Full imports resolve Auto in BrdIndex.
            let mut sample = TextSample::new();
            sample.feed(bytes);
            sample.encoding()
        } else {
            self.encoding
        };
        // Match TextDecoder's default UTF-8 BOM handling in the frozen Web reader.
        // Keep the original source offset for diagnostics and other code pages unchanged.
        let bytes = if matches!(selected, TextEncoding::Utf8) {
            bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes)
        } else {
            bytes
        };
        let encoding = match selected {
            TextEncoding::Auto => encoding_rs::UTF_8,
            TextEncoding::Utf8 => encoding_rs::UTF_8,
            TextEncoding::Gbk => encoding_rs::GBK,
            TextEncoding::ShiftJis => encoding_rs::SHIFT_JIS,
            TextEncoding::Big5 => encoding_rs::BIG5,
            TextEncoding::Windows1252 => encoding_rs::WINDOWS_1252,
        };
        encoding
            .decode_without_bom_handling_and_without_replacement(bytes)
            .map(|text| text.into_owned())
            .ok_or(ImportError::InvalidEncoding(offset))
    }
}
