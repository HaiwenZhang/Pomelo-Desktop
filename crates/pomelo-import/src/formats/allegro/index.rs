//! Compact record boundaries and string lookup, without materializing record ASTs.

use super::{header::BrdHeader, reader::Reader, record_scan::scan_record};
use crate::{ImportContext, ImportError, ImportOptions, TextEncoding, source::BrdSource};
use pomelo_core::task::{ImportProgress, ImportStage};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, hash_map::Entry};
use std::time::{Duration, Instant};

/// Record identity is independent of its position in the source file.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct RecordKey(pub u32);

/// Checked 64-bit source offset supporting boards larger than 4 GiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileOffset(pub u64);

#[derive(Debug, Clone, Copy)]
pub struct RecordSpan {
    pub offset: FileOffset,
    pub byte_length: u32,
    pub key: RecordKey,
    pub record_type: u8,
}

#[derive(Debug, Clone)]
pub struct IndexLimits {
    /// Conservative accounting limit for index entries plus decoded strings.
    pub max_index_bytes: u64,
    /// Bound a single decoded payload as well as cancellable string-table scans.
    pub max_text_bytes: usize,
}

impl Default for IndexLimits {
    fn default() -> Self {
        Self {
            max_index_bytes: crate::scaled_memory_budget(
                2,
                2 * 1024 * 1024 * 1024,
                8 * 1024 * 1024 * 1024,
            ),
            max_text_bytes: 16 * 1024 * 1024,
        }
    }
}

pub struct BrdIndex {
    pub encoding: TextEncoding,
    pub header: BrdHeader,
    pub strings: HashMap<u32, String>,
    pub object_offset: FileOffset,
    pub end_offset: FileOffset,
    records: Vec<RecordSpan>,
    /// Compact sorted `(key, record_index)` lookup table (8 B/entry vs ~32 B for a HashMap).
    by_key: Vec<(u32, u32)>,
    by_type: Vec<Vec<u32>>,
    accounted_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct IndexSummary {
    pub strings: usize,
    pub records: usize,
    pub keyed_records: usize,
    pub object_offset: u64,
    pub end_offset: u64,
    pub accounted_bytes: u64,
    pub by_type: BTreeMap<String, usize>,
}

impl BrdIndex {
    /// Validate every supported record boundary from an in-memory slice;
    /// errors retain source offsets and typed details.
    pub fn read(
        bytes: &[u8],
        options: &ImportOptions,
        limits: &IndexLimits,
        context: &ImportContext<'_>,
    ) -> Result<Self, ImportError> {
        if matches!(options.text_encoding, TextEncoding::Auto) {
            let mut reader = Reader::detecting(bytes);
            let sampling_options = ImportOptions {
                text_encoding: TextEncoding::Windows1252,
                ..options.clone()
            };
            let sampling_context = ImportContext {
                cancellation: context.cancellation,
                progress: &|_| {},
            };
            Self::read_with_reader(
                bytes.len() as u64,
                &sampling_options,
                limits,
                &sampling_context,
                &mut reader,
            )?;
            let resolved = ImportOptions {
                text_encoding: reader.detected_encoding(),
                ..options.clone()
            };
            return Self::read(bytes, &resolved, limits, context);
        }
        let mut reader = Reader::new(bytes, options.text_encoding);
        Self::read_with_reader(bytes.len() as u64, options, limits, context, &mut reader)
    }

    /// Validate every supported record boundary from either an in-memory buffer or a paged file.
    pub fn read_source(
        source: &BrdSource,
        options: &ImportOptions,
        limits: &IndexLimits,
        context: &ImportContext<'_>,
    ) -> Result<Self, ImportError> {
        if let Some(bytes) = source.as_slice() {
            return Self::read(bytes, options, limits, context);
        }
        if matches!(options.text_encoding, TextEncoding::Auto) {
            let mut reader = Reader::detecting_source(source);
            let sampling_options = ImportOptions {
                text_encoding: TextEncoding::Windows1252,
                ..options.clone()
            };
            let sampling_context = ImportContext {
                cancellation: context.cancellation,
                progress: &|_| {},
            };
            Self::read_with_reader(
                source.len(),
                &sampling_options,
                limits,
                &sampling_context,
                &mut reader,
            )?;
            let resolved = ImportOptions {
                text_encoding: reader.detected_encoding(),
                ..options.clone()
            };
            return Self::read_source(source, &resolved, limits, context);
        }
        let mut reader = Reader::from_source(source, options.text_encoding);
        Self::read_with_reader(source.len(), options, limits, context, &mut reader)
    }

    fn read_with_reader(
        source_len: u64,
        options: &ImportOptions,
        limits: &IndexLimits,
        context: &ImportContext<'_>,
        reader: &mut Reader<'_>,
    ) -> Result<Self, ImportError> {
        context.check_cancelled()?;
        if source_len > options.max_file_bytes {
            return Err(ImportError::ResourceLimit {
                actual: source_len,
                limit: options.max_file_bytes,
            });
        }
        let total_len = usize::try_from(source_len).map_err(|_| ImportError::ResourceLimit {
            actual: source_len,
            limit: usize::MAX as u64,
        })?;
        let header = BrdHeader::read_with_reader(reader)?;
        reader.seek(0x1200)?;
        let mut strings = HashMap::new();
        // Includes per-type Vec headers and growth slack, not just populated elements.
        let mut accounted_bytes = 0_u64;
        reserve_budget(&mut accounted_bytes, 2048, limits)?;
        let mut progress = Progress::new(context, total_len);
        progress.emit(reader.offset(), true)?;
        for _ in 0..header.string_count {
            context.check_cancelled()?;
            let offset = reader.offset();
            let key = reader.u32()?;
            let entry = match strings.entry(key) {
                Entry::Occupied(_) => return Err(ImportError::DuplicateString { key, offset }),
                Entry::Vacant(entry) => entry,
            };
            reserve_budget(&mut accounted_bytes, 128, limits)?;
            let remaining = limits.max_index_bytes - accounted_bytes;
            let max_text = limits
                .max_text_bytes
                .min((remaining / 3).min(usize::MAX as u64) as usize);
            let value = reader.bounded_cstring(max_text, context)?;
            reserve_budget(&mut accounted_bytes, 3 * value.len() as u64, limits)?;
            entry.insert(value);
            progress.emit(reader.offset(), false)?;
        }
        let object_offset = FileOffset(reader.offset() as u64);
        let mut index = Self {
            encoding: options.text_encoding,
            header,
            strings,
            object_offset,
            end_offset: object_offset,
            records: Vec::new(),
            by_key: Vec::new(),
            by_type: (0..=0x3e).map(|_| Vec::new()).collect(),
            accounted_bytes,
        };
        while reader.offset() < total_len {
            context.check_cancelled()?;
            let offset = reader.offset();
            if !offset.is_multiple_of(4) {
                return Err(ImportError::UnalignedRecord(offset));
            }
            let record_type = reader.record_type(index.header.version)?;
            if record_type == 0 {
                if index.header.version >= 180
                    && let Some(next) =
                        reader.scan_v180_zero_gap(|pos| progress.emit(pos, false))?
                {
                    reader.seek(next)?;
                    continue;
                }
                index.end_offset = FileOffset(offset as u64);
                finalize_key_index(&mut index)?;
                progress.emit(total_len, true)?;
                return Ok(index);
            }
            let key = scan_record(reader, record_type, &index.header, limits, context)?;
            let key = RecordKey(key.unwrap_or(0));
            // Allow Vec doubling slack across records, sorted by_key, and by_type indexes.
            reserve_budget(&mut index.accounted_bytes, 96, limits)?;
            let record_index =
                u32::try_from(index.records.len()).map_err(|_| ImportError::IndexLimit {
                    actual: index.records.len() as u64,
                    limit: u32::MAX as u64,
                })?;
            if key.0 != 0 {
                index.by_key.push((key.0, record_index));
            }
            index.by_type[usize::from(record_type)].push(record_index);
            index.records.push(RecordSpan {
                offset: FileOffset(offset as u64),
                byte_length: (reader.offset() - offset) as u32,
                key,
                record_type,
            });
            progress.emit(reader.offset(), false)?;
        }
        index.end_offset = FileOffset(reader.offset() as u64);
        finalize_key_index(&mut index)?;
        progress.emit(total_len, true)?;
        Ok(index)
    }

    pub fn records(&self) -> &[RecordSpan] {
        &self.records
    }

    pub fn record(&self, key: RecordKey) -> Option<&RecordSpan> {
        let pos = self.by_key.binary_search_by_key(&key.0, |&(k, _)| k).ok()?;
        let index = self.by_key[pos].1 as usize;
        self.records.get(index)
    }

    pub fn records_of_type(&self, record_type: u8) -> impl Iterator<Item = &RecordSpan> {
        self.by_type
            .get(usize::from(record_type))
            .into_iter()
            .flatten()
            .map(|&index| &self.records[index as usize])
    }

    pub fn summary(&self) -> IndexSummary {
        IndexSummary {
            strings: self.strings.len(),
            records: self.records.len(),
            keyed_records: self.by_key.len(),
            object_offset: self.object_offset.0,
            end_offset: self.end_offset.0,
            accounted_bytes: self.accounted_bytes,
            by_type: self
                .by_type
                .iter()
                .enumerate()
                .filter(|(_, entries)| !entries.is_empty())
                .map(|(kind, entries)| (format!("0x{kind:02x}"), entries.len()))
                .collect(),
        }
    }
}

fn finalize_key_index(index: &mut BrdIndex) -> Result<(), ImportError> {
    if !index.by_key.is_sorted() {
        index.by_key.sort_unstable();
    }
    let mut earliest_dup: Option<(u32, u32)> = None;
    for pair in index.by_key.windows(2) {
        if pair[0].0 == pair[1].0 {
            let dup_record = pair[1].1;
            if earliest_dup.is_none_or(|(_, best)| dup_record < best) {
                earliest_dup = Some((pair[1].0, dup_record));
            }
        }
    }
    if let Some((key, dup_record)) = earliest_dup {
        let offset = index.records[dup_record as usize].offset.0 as usize;
        return Err(ImportError::DuplicateRecord { key, offset });
    }
    index.by_key.shrink_to_fit();
    Ok(())
}

fn reserve_budget(
    accounted: &mut u64,
    additional: u64,
    limits: &IndexLimits,
) -> Result<(), ImportError> {
    let actual = accounted.saturating_add(additional);
    if actual > limits.max_index_bytes {
        return Err(ImportError::IndexLimit {
            actual,
            limit: limits.max_index_bytes,
        });
    }
    *accounted = actual;
    Ok(())
}

struct Progress<'a> {
    context: &'a ImportContext<'a>,
    total: usize,
    last: Instant,
    steps: u32,
}

impl<'a> Progress<'a> {
    fn new(context: &'a ImportContext<'a>, total: usize) -> Self {
        Self {
            context,
            total,
            last: Instant::now(),
            steps: 0,
        }
    }

    fn emit(&mut self, completed: usize, force: bool) -> Result<(), ImportError> {
        self.context.check_cancelled()?;
        self.steps = self.steps.wrapping_add(1);
        if force
            || (self.steps.is_multiple_of(1024)
                && self.last.elapsed() >= Duration::from_millis(100))
        {
            (self.context.progress)(ImportProgress {
                stage: ImportStage::Indexing,
                completed: completed as u64,
                total: Some(self.total as u64),
            });
            self.last = Instant::now();
            self.context.check_cancelled()?;
        }
        Ok(())
    }
}
