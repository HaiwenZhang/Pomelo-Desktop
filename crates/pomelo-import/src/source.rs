//! Bounded file probes, streaming hashing, and out-of-core paged source access.

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read},
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use pomelo_core::task::{ImportProgress, ImportStage};

use crate::{
    ImportContext, ImportError, ImportOptions,
    formats::allegro::header::{BrdHeader, HEADER_BYTES},
};

/// Files larger than this threshold stay on disk behind a bounded 64 MiB LRU page cache
/// instead of being copied into one giant heap `Vec<u8>`.
pub const DEFAULT_PAGED_THRESHOLD: u64 = 128 * 1024 * 1024;

const PAGE_SIZE: usize = 256 * 1024;
const MAX_CACHED_PAGES: usize = 256; // 256 * 256 KiB = 64 MiB resident cap

struct PageSlot {
    page_index: u64,
    last_used: u64,
    data: Vec<u8>,
}

struct PageCache {
    slots: Vec<PageSlot>,
    by_page: HashMap<u64, usize>,
    tick: u64,
}

impl PageCache {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            by_page: HashMap::new(),
            tick: 0,
        }
    }

    fn get_or_load<'a>(
        &'a mut self,
        file: &File,
        file_len: u64,
        page_index: u64,
    ) -> io::Result<&'a [u8]> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(&slot_idx) = self.by_page.get(&page_index) {
            self.slots[slot_idx].last_used = tick;
            return Ok(&self.slots[slot_idx].data);
        }
        let page_start = page_index.saturating_mul(PAGE_SIZE as u64);
        let to_read = (file_len.saturating_sub(page_start)).min(PAGE_SIZE as u64) as usize;
        if self.slots.len() < MAX_CACHED_PAGES {
            let mut data = vec![0u8; to_read];
            read_exact_at(file, page_start, &mut data)?;
            let slot_idx = self.slots.len();
            self.slots.push(PageSlot {
                page_index,
                last_used: tick,
                data,
            });
            self.by_page.insert(page_index, slot_idx);
            return Ok(&self.slots[slot_idx].data);
        }
        let evict_idx = self
            .slots
            .iter()
            .enumerate()
            .min_by_key(|(_, slot)| slot.last_used)
            .map_or(0, |(idx, _)| idx);
        let old_page = self.slots[evict_idx].page_index;
        self.by_page.remove(&old_page);
        let slot = &mut self.slots[evict_idx];
        slot.data.resize(to_read, 0);
        read_exact_at(file, page_start, &mut slot.data)?;
        slot.page_index = page_index;
        slot.last_used = tick;
        self.by_page.insert(page_index, evict_idx);
        Ok(&self.slots[evict_idx].data)
    }
}

/// Safe, zero-`unsafe` out-of-core reader backed by positioned file I/O and a 64 MiB LRU cache.
pub struct PagedFile {
    file: File,
    len: u64,
    cache: Mutex<PageCache>,
}

impl PagedFile {
    pub fn open(path: &Path, limit: u64) -> Result<Self, ImportError> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        if len > limit {
            return Err(ImportError::ResourceLimit { actual: len, limit });
        }
        Ok(Self {
            file,
            len,
            cache: Mutex::new(PageCache::new()),
        })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Read an arbitrary byte range through the 64 MiB LRU page cache.
    pub fn read_range(&self, offset: u64, out: &mut [u8]) -> Result<(), ImportError> {
        let requested = out.len();
        let end = offset.checked_add(requested as u64);
        if end.is_none_or(|end| end > self.len) {
            return Err(ImportError::OutOfBounds {
                offset: offset as usize,
                requested,
                length: self.len as usize,
            });
        }
        if requested == 0 {
            return Ok(());
        }
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut written = 0usize;
        while written < requested {
            let pos = offset + written as u64;
            let page_index = pos / PAGE_SIZE as u64;
            let in_page = (pos % PAGE_SIZE as u64) as usize;
            let page = cache.get_or_load(&self.file, self.len, page_index)?;
            let copy_len = (page.len().saturating_sub(in_page)).min(requested - written);
            if copy_len == 0 {
                return Err(ImportError::OutOfBounds {
                    offset: pos as usize,
                    requested: requested - written,
                    length: self.len as usize,
                });
            }
            out[written..written + copy_len].copy_from_slice(&page[in_page..in_page + copy_len]);
            written += copy_len;
        }
        Ok(())
    }

    /// Direct sequential window read (bypasses the random-access LRU cache so full-file scans
    /// do not thrash cache slots).
    pub fn read_window(&self, offset: u64, buf: &mut [u8]) -> Result<usize, ImportError> {
        if offset >= self.len {
            return Ok(0);
        }
        let avail = (self.len - offset).min(buf.len() as u64) as usize;
        read_exact_at(&self.file, offset, &mut buf[..avail])?;
        Ok(avail)
    }

    /// Stream SHA-256 over the file in 1 MiB chunks without retaining the file in memory.
    pub fn content_sha256(&self, context: &ImportContext<'_>) -> Result<[u8; 32], ImportError> {
        use sha2::{Digest, Sha256};
        context.check_cancelled()?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1024 * 1024];
        let mut offset = 0u64;
        while offset < self.len {
            context.check_cancelled()?;
            let read = self.read_window(offset, &mut buf)?;
            if read == 0 {
                break;
            }
            hasher.update(&buf[..read]);
            offset += read as u64;
        }
        context.check_cancelled()?;
        Ok(hasher.finalize().into())
    }
}

/// Source backing for an Allegro board: small files stay in memory, large files (128 MiB–5+ GiB)
/// stream out-of-core through a bounded 64 MiB page cache.
pub enum BrdSource {
    Memory(Vec<u8>),
    Paged(PagedFile),
}

impl BrdSource {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self::Memory(bytes)
    }

    pub fn open_path(
        path: &Path,
        options: &ImportOptions,
        context: &ImportContext<'_>,
    ) -> Result<Self, ImportError> {
        Self::open_path_with_threshold(path, options, DEFAULT_PAGED_THRESHOLD, context)
    }

    pub fn open_path_with_threshold(
        path: &Path,
        options: &ImportOptions,
        paged_threshold: u64,
        context: &ImportContext<'_>,
    ) -> Result<Self, ImportError> {
        context.check_cancelled()?;
        let expected = std::fs::metadata(path)?.len();
        if expected > options.max_file_bytes {
            return Err(ImportError::ResourceLimit {
                actual: expected,
                limit: options.max_file_bytes,
            });
        }
        if expected > paged_threshold {
            let paged = PagedFile::open(path, options.max_file_bytes)?;
            (context.progress)(ImportProgress {
                stage: ImportStage::Reading,
                completed: paged.len(),
                total: Some(paged.len()),
            });
            return Ok(Self::Paged(paged));
        }
        Ok(Self::Memory(read_path(path, options, context)?))
    }

    pub fn len(&self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            Self::Paged(file) => file.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn as_slice(&self) -> Option<&[u8]> {
        match self {
            Self::Memory(bytes) => Some(bytes),
            Self::Paged(_) => None,
        }
    }

    pub fn content_sha256(&self, context: &ImportContext<'_>) -> Result<[u8; 32], ImportError> {
        match self {
            Self::Memory(bytes) => content_sha256(bytes, context),
            Self::Paged(file) => file.content_sha256(context),
        }
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading paged board source",
                ));
            }
            Ok(n) => {
                offset += n as u64;
                buf = &mut buf[n..];
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading paged board source",
                ));
            }
            Ok(n) => {
                offset += n as u64;
                buf = &mut buf[n..];
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Hash the same owned source bytes that the database parses, without rereading
/// a path that could have changed. Cancellation is checked every 1 MiB.
pub fn content_sha256(bytes: &[u8], context: &ImportContext<'_>) -> Result<[u8; 32], ImportError> {
    use sha2::{Digest, Sha256};
    context.check_cancelled()?;
    let mut hash = Sha256::new();
    for chunk in bytes.chunks(1024 * 1024) {
        context.check_cancelled()?;
        hash.update(chunk);
    }
    context.check_cancelled()?;
    Ok(hash.finalize().into())
}

/// Own one byte buffer. Metadata and streaming growth both obey the input budget.
/// Cancellation is checked between 1 MiB reads and after the final progress callback.
pub fn read_path(
    path: &Path,
    options: &ImportOptions,
    context: &ImportContext<'_>,
) -> Result<Vec<u8>, ImportError> {
    context.check_cancelled()?;
    let mut file = File::open(path)?;
    let expected = file.metadata()?.len();
    let limit = options.max_file_bytes;
    if expected > limit {
        return Err(ImportError::ResourceLimit {
            actual: expected,
            limit,
        });
    }
    // Do not reserve the full, untrusted metadata length before actually reading it.
    let mut bytes = Vec::new();
    let mut chunk = vec![0; 1024 * 1024];
    let mut last = Instant::now();
    (context.progress)(ImportProgress {
        stage: ImportStage::Reading,
        completed: 0,
        total: Some(expected),
    });
    loop {
        context.check_cancelled()?;
        let count = file.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        let actual = bytes.len() as u64 + count as u64;
        if actual > limit {
            return Err(ImportError::ResourceLimit { actual, limit });
        }
        if actual > bytes.capacity() as u64 {
            // Grow only after a successful read. Metadata caps spare capacity
            // near EOF, but never truncates a file that grew after the stat.
            let growth_limit = if actual <= expected { expected } else { limit };
            let target = actual.max(
                (bytes.capacity() as u64)
                    .saturating_mul(2)
                    .min(growth_limit)
                    .min(limit),
            );
            bytes.reserve_exact(target as usize - bytes.len());
        }
        bytes.extend_from_slice(&chunk[..count]);
        if last.elapsed() >= Duration::from_millis(100) {
            (context.progress)(ImportProgress {
                stage: ImportStage::Reading,
                completed: bytes.len() as u64,
                total: Some(expected.max(bytes.len() as u64)),
            });
            last = Instant::now();
        }
    }
    (context.progress)(ImportProgress {
        stage: ImportStage::Reading,
        completed: bytes.len() as u64,
        total: Some(bytes.len() as u64),
    });
    context.check_cancelled()?;
    Ok(bytes)
}

#[derive(Debug)]
pub struct HeaderProbe {
    pub bytes: u64,
    pub header: BrdHeader,
}

pub fn probe_path(path: &Path, options: &ImportOptions) -> Result<HeaderProbe, ImportError> {
    let mut file = File::open(path)?;
    let bytes = file.metadata()?.len();
    if bytes > options.max_file_bytes {
        return Err(ImportError::ResourceLimit {
            actual: bytes,
            limit: options.max_file_bytes,
        });
    }
    let mut prefix = vec![
        0;
        usize::try_from(bytes.min(HEADER_BYTES as u64)).map_err(|_| {
            ImportError::ResourceLimit {
                actual: bytes,
                limit: options.max_file_bytes,
            }
        })?
    ];
    file.read_exact(&mut prefix)?;
    Ok(HeaderProbe {
        bytes,
        header: BrdHeader::read(&prefix, options.text_encoding)?,
    })
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;
    #[test]
    fn fingerprint_matches_known_digest_and_observes_cancellation() {
        let token = pomelo_core::task::CancellationToken::default();
        let context = ImportContext {
            cancellation: &token,
            progress: &|_| {},
        };
        let digest = content_sha256(b"abc", &context).unwrap();
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(digest, content_sha256(b"abd", &context).unwrap());
        token.cancel();
        assert!(matches!(
            content_sha256(&[], &context),
            Err(ImportError::Cancelled)
        ));
    }

    #[test]
    fn paged_file_reads_across_page_boundaries_and_matches_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paged.bin");
        // 600 KiB spans 3 pages (256 KiB each).
        let payload: Vec<u8> = (0..(600 * 1024usize))
            .map(|i| ((i * 31 + 17) & 0xff) as u8)
            .collect();
        std::fs::write(&path, &payload).unwrap();
        let token = pomelo_core::task::CancellationToken::default();
        let context = ImportContext {
            cancellation: &token,
            progress: &|_| {},
        };
        let options = ImportOptions::default();
        let source = BrdSource::open_path_with_threshold(&path, &options, 1024, &context).unwrap();
        assert!(matches!(source, BrdSource::Paged(_)));
        assert_eq!(source.len(), payload.len() as u64);
        assert_eq!(
            source.content_sha256(&context).unwrap(),
            content_sha256(&payload, &context).unwrap()
        );
        let BrdSource::Paged(paged) = source else {
            unreachable!()
        };
        // Read spanning across the 256 KiB boundary.
        let mut cross = vec![0u8; 4096];
        paged.read_range(256 * 1024 - 123, &mut cross).unwrap();
        assert_eq!(
            &cross[..],
            &payload[256 * 1024 - 123..256 * 1024 - 123 + 4096]
        );
    }
}
