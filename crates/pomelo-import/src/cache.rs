//! Sharded, selective, streaming-compressed disk cache for copper polygon triangulations.
//!
//! Format (`PTRI` v2, `.ptri2` files):
//! - 8-byte header magic: `PTRI\0\0\0\x02`
//! - Fast-deflate compressed payload stream:
//!   - `zone_count: u32` (LE)
//!   - Per zone: `outer_count: u32`, `index_count: u32`, Delta + ZigZag + LEB128 varint
//!     triangle indices, `chunk_count: u32`, and `CopperChunk` records.
//! - 32-byte trailer: SHA-256 digest of the compressed payload bytes `[8..len - 32]`.
//!
//! Both reads and writes stream incrementally with zero giant intermediate buffers,
//! supporting 500 MB–5+ GB boards without monolithic file caps or memory spikes.

use flate2::{Compression, read::DeflateDecoder, write::DeflateEncoder};
use pomelo_core::{
    copper::{CopperChunk, CopperMesh, PendingCopperMesh},
    model::{Bounds, Point},
};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

const MAGIC_V2: [u8; 8] = *b"PTRI\0\0\0\x02";
const HEADER_BYTES: usize = 8;
const TRAILER_BYTES: usize = 32;
const KEY_DOMAIN_V2: &[u8] = b"pomelo-ptri-v2";
const MAX_SHARD_COMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
const MIN_CACHEABLE_VERTICES: usize = 128;
const GIANT_ZONE_VERTICES: usize = 32_768;
const SHARD_TARGET_VERTICES: usize = 65_536;
const SHARD_MAX_ZONES: usize = 256;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Default maximum disk budget for cached triangulation shards (2 GiB).
pub const DEFAULT_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct CachedZoneTriangles {
    pub outer_count: u32,
    pub indices: Vec<u32>,
    pub hole_chunks: Vec<CopperChunk>,
}

/// One independently cached group of zone jobs within a completion batch.
#[derive(Debug, Clone)]
pub struct CacheShard {
    pub key: [u8; 32],
    pub job_indices: Vec<usize>,
}

#[derive(Debug, Clone)]
pub struct TriangulationCache {
    root: PathBuf,
    max_bytes: u64,
}

impl TriangulationCache {
    pub fn new(root: PathBuf) -> Self {
        Self::with_max_bytes(root, DEFAULT_MAX_BYTES)
    }

    pub fn with_max_bytes(root: PathBuf, max_bytes: u64) -> Self {
        Self { root, max_bytes }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Filter out tiny hole-free polygons (< 128 vertices) that triangulate in microseconds
    /// in RAM, avoiding unnecessary disk metadata and fragmentation.
    pub fn is_cacheable(mesh: &PendingCopperMesh) -> bool {
        let (vertices, ring_offsets, _) = mesh.triangulation_input();
        vertices.len() >= MIN_CACHEABLE_VERTICES || ring_offsets.len() > 2
    }

    /// Partition cacheable pending meshes into bounded, content-hashed shards.
    /// Giant zones (e.g. multi-million-index power/ground planes) receive dedicated shards
    /// so they load, validate, and persist independently in parallel.
    pub fn plan_shards(&self, pending: &[Option<&PendingCopperMesh>]) -> Vec<CacheShard> {
        let mut cacheable: Vec<(usize, usize)> = Vec::new();
        for (idx, maybe_mesh) in pending.iter().enumerate() {
            if let Some(mesh) = maybe_mesh
                && Self::is_cacheable(mesh)
            {
                let (vertices, _, _) = mesh.triangulation_input();
                cacheable.push((idx, vertices.len()));
            }
        }
        if cacheable.is_empty() {
            return Vec::new();
        }
        let hashes: Vec<[u8; 32]> = if cacheable.len() >= 16 {
            cacheable
                .par_iter()
                .map(|&(idx, _)| hash_pending_mesh(pending[idx].expect("cacheable mesh present")))
                .collect()
        } else {
            cacheable
                .iter()
                .map(|&(idx, _)| hash_pending_mesh(pending[idx].expect("cacheable mesh present")))
                .collect()
        };

        let mut shards = Vec::new();
        let mut bucket_indices = Vec::new();
        let mut bucket_hashes = Vec::new();
        let mut bucket_vertices = 0usize;

        let flush_bucket = |shards: &mut Vec<CacheShard>,
                            indices: &mut Vec<usize>,
                            hashes: &mut Vec<[u8; 32]>,
                            verts: &mut usize| {
            if indices.is_empty() {
                return;
            }
            let key = combine_zone_hashes(hashes);
            shards.push(CacheShard {
                key,
                job_indices: std::mem::take(indices),
            });
            hashes.clear();
            *verts = 0;
        };

        for ((job_idx, vert_count), zone_hash) in cacheable.into_iter().zip(hashes) {
            if vert_count >= GIANT_ZONE_VERTICES {
                flush_bucket(
                    &mut shards,
                    &mut bucket_indices,
                    &mut bucket_hashes,
                    &mut bucket_vertices,
                );
                let key = combine_zone_hashes(&[zone_hash]);
                shards.push(CacheShard {
                    key,
                    job_indices: vec![job_idx],
                });
                continue;
            }
            if !bucket_indices.is_empty()
                && (bucket_indices.len() >= SHARD_MAX_ZONES
                    || bucket_vertices.saturating_add(vert_count) > SHARD_TARGET_VERTICES)
            {
                flush_bucket(
                    &mut shards,
                    &mut bucket_indices,
                    &mut bucket_hashes,
                    &mut bucket_vertices,
                );
            }
            bucket_indices.push(job_idx);
            bucket_hashes.push(zone_hash);
            bucket_vertices = bucket_vertices.saturating_add(vert_count);
        }
        flush_bucket(
            &mut shards,
            &mut bucket_indices,
            &mut bucket_hashes,
            &mut bucket_vertices,
        );
        shards
    }

    /// Compute the deterministic SHA-256 key over a batch of pending zone meshes.
    pub fn compute_key(&self, meshes: &[&PendingCopperMesh]) -> [u8; 32] {
        let per_zone: Vec<[u8; 32]> = if meshes.len() >= 16 {
            meshes.par_iter().map(|m| hash_pending_mesh(m)).collect()
        } else {
            meshes.iter().map(|m| hash_pending_mesh(m)).collect()
        };
        combine_zone_hashes(&per_zone)
    }

    pub fn entry_path(&self, key: [u8; 32]) -> PathBuf {
        self.root.join(format!("{}.ptri2", hex::encode(key)))
    }

    /// Stream-load and verify a cached shard entry. Returns `None` on miss or integrity error
    /// (corrupt files are removed so the next write replaces them cleanly).
    pub fn load(&self, key: [u8; 32], expected_zones: usize) -> Option<Vec<CachedZoneTriangles>> {
        let path = self.entry_path(key);
        let max_file_bytes = self
            .max_bytes
            .min(MAX_SHARD_COMPRESSED_BYTES)
            .saturating_add((HEADER_BYTES + TRAILER_BYTES) as u64);
        let file = fs::File::open(&path).ok()?;
        let meta = file.metadata().ok()?;
        let file_len = meta.len();
        if file_len < (HEADER_BYTES + TRAILER_BYTES) as u64 || file_len > max_file_bytes {
            let _ = fs::remove_file(&path);
            return None;
        }
        match stream_decode_file(file, file_len, expected_zones) {
            Some(decoded) => Some(decoded),
            None => {
                let _ = fs::remove_file(&path);
                None
            }
        }
    }

    /// Atomically persist one shard without running directory-wide eviction yet.
    /// Returns the written path if stored.
    pub fn store_without_evict(&self, key: [u8; 32], meshes: &[&CopperMesh]) -> Option<PathBuf> {
        if self.max_bytes == 0 {
            return None;
        }
        let max_compressed_bytes = self.max_bytes.min(MAX_SHARD_COMPRESSED_BYTES);
        if max_compressed_bytes == 0 {
            return None;
        }
        if fs::create_dir_all(&self.root).is_err() {
            return None;
        }
        let final_path = self.entry_path(key);
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self.root.join(format!(
            "{}.{}.{}.tmp",
            hex::encode(key),
            std::process::id(),
            seq
        ));
        let write_result = stream_encode_file(&tmp_path, meshes, max_compressed_bytes)
            .and_then(|()| fs::rename(&tmp_path, &final_path));
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
            return None;
        }
        Some(final_path)
    }

    /// Atomically persist one shard and prune oldest entries if over the directory budget.
    /// Disk failures are best-effort and never abort a board import.
    pub fn store(&self, key: [u8; 32], meshes: &[&CopperMesh]) -> bool {
        let Some(final_path) = self.store_without_evict(key, meshes) else {
            return false;
        };
        let mut keep = HashSet::with_capacity(1);
        keep.insert(final_path);
        self.evict_if_needed(&keep);
        true
    }

    /// Prune oldest `.ptri` / `.ptri2` files by mtime down to 75% of `max_bytes`,
    /// preserving any paths in `keep`.
    pub fn evict_if_needed(&self, keep: &HashSet<PathBuf>) {
        let Ok(read_dir) = fs::read_dir(&self.root) else {
            return;
        };
        let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total = 0u64;
        for entry in read_dir.flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str());
            if !matches!(ext, Some("ptri" | "ptri2")) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let len = meta.len();
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            total = total.saturating_add(len);
            entries.push((path, len, modified));
        }
        if total <= self.max_bytes {
            return;
        }
        let target = self.max_bytes.saturating_mul(3) / 4;
        entries.sort_by_key(|(_, _, modified)| *modified);
        for (path, len, _) in entries {
            if total <= target {
                break;
            }
            if keep.contains(&path) {
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
}

fn combine_zone_hashes(per_zone: &[[u8; 32]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(KEY_DOMAIN_V2);
    hasher.update((per_zone.len() as u64).to_le_bytes());
    for digest in per_zone {
        hasher.update(digest);
    }
    hasher.finalize().into()
}

fn hash_pending_mesh(mesh: &PendingCopperMesh) -> [u8; 32] {
    let (vertices, ring_offsets, ring_order) = mesh.triangulation_input();
    let mut hasher = Sha256::new();
    hasher.update((vertices.len() as u64).to_le_bytes());
    hasher.update((ring_offsets.len() as u64).to_le_bytes());
    hasher.update((ring_order.len() as u64).to_le_bytes());
    for point in vertices {
        hasher.update(point.x.to_bits().to_le_bytes());
        hasher.update(point.y.to_bits().to_le_bytes());
    }
    for &offset in ring_offsets {
        hasher.update(offset.to_le_bytes());
    }
    for &order in ring_order {
        hasher.update(order.to_le_bytes());
    }
    hasher.finalize().into()
}

struct HashingBudgetWriter<W> {
    inner: W,
    hasher: Sha256,
    written: u64,
    limit: u64,
}

impl<W: Write> Write for HashingBudgetWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let next = self.written.saturating_add(buf.len() as u64);
        if next > self.limit {
            return Err(io::Error::other("shard compressed budget exceeded"));
        }
        self.inner.write_all(buf)?;
        self.hasher.update(buf);
        self.written = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

fn write_varint(writer: &mut impl Write, mut value: u64) -> io::Result<()> {
    let mut buf = [0u8; 10];
    let mut len = 0usize;
    while value >= 0x80 {
        buf[len] = (value as u8 & 0x7f) | 0x80;
        value >>= 7;
        len += 1;
    }
    buf[len] = value as u8;
    writer.write_all(&buf[..=len])
}

fn read_varint(reader: &mut impl Read) -> io::Result<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let mut byte = [0u8; 1];
        reader.read_exact(&mut byte)?;
        let b = byte[0];
        if shift >= 64 || (shift == 63 && (b & 0x7e) != 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "varint overflow",
            ));
        }
        result |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return Ok(result);
        }
        shift += 7;
    }
}

#[inline]
fn zigzag_encode(delta: i64) -> u64 {
    ((delta << 1) ^ (delta >> 63)) as u64
}

#[inline]
fn zigzag_decode(encoded: u64) -> i64 {
    ((encoded >> 1) as i64) ^ -((encoded & 1) as i64)
}

fn stream_encode_file(
    path: &Path,
    meshes: &[&CopperMesh],
    max_compressed_bytes: u64,
) -> io::Result<()> {
    let zone_count = u32::try_from(meshes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many zones"))?;
    let file = fs::File::create(path)?;
    let mut buffered = BufWriter::with_capacity(64 * 1024, file);
    buffered.write_all(&MAGIC_V2)?;
    let sink = HashingBudgetWriter {
        inner: buffered,
        hasher: Sha256::new(),
        written: 0,
        limit: max_compressed_bytes,
    };
    let encoder = DeflateEncoder::new(sink, Compression::fast());
    // Buffer varint writes before DeflateEncoder so millions of 1–2 byte varints
    // coalesce into 64 KiB deflate blocks instead of per-byte compressor calls.
    let mut writer = BufWriter::with_capacity(64 * 1024, encoder);
    writer.write_all(&zone_count.to_le_bytes())?;
    for mesh in meshes {
        let index_count = u32::try_from(mesh.indices.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many indices"))?;
        let chunk_count = u32::try_from(mesh.hole_chunks.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many chunks"))?;
        writer.write_all(&mesh.outer_count.to_le_bytes())?;
        writer.write_all(&index_count.to_le_bytes())?;
        let mut prev = 0i64;
        for &index in &mesh.indices {
            let cur = i64::from(index);
            let delta = cur - prev;
            prev = cur;
            write_varint(&mut writer, zigzag_encode(delta))?;
        }
        writer.write_all(&chunk_count.to_le_bytes())?;
        for chunk in &mesh.hole_chunks {
            let mut raw = [0u8; 48];
            raw[0..4].copy_from_slice(&chunk.start.to_le_bytes());
            raw[4..8].copy_from_slice(&chunk.count.to_le_bytes());
            raw[8..12].copy_from_slice(&chunk.ring_start.to_le_bytes());
            raw[12..16].copy_from_slice(&chunk.ring_count.to_le_bytes());
            raw[16..24].copy_from_slice(&chunk.bounds.min.x.to_bits().to_le_bytes());
            raw[24..32].copy_from_slice(&chunk.bounds.min.y.to_bits().to_le_bytes());
            raw[32..40].copy_from_slice(&chunk.bounds.max.x.to_bits().to_le_bytes());
            raw[40..48].copy_from_slice(&chunk.bounds.max.y.to_bits().to_le_bytes());
            writer.write_all(&raw)?;
        }
    }
    let encoder = writer
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    let sink = encoder.finish()?;
    let checksum: [u8; 32] = sink.hasher.finalize().into();
    let mut buffered = sink.inner;
    buffered.write_all(&checksum)?;
    buffered.flush()?;
    Ok(())
}

fn stream_decode_file(
    mut file: fs::File,
    file_len: u64,
    expected_zones: usize,
) -> Option<Vec<CachedZoneTriangles>> {
    let mut magic = [0u8; HEADER_BYTES];
    file.read_exact(&mut magic).ok()?;
    if magic != MAGIC_V2 {
        return None;
    }
    let body_len = file_len.checked_sub((HEADER_BYTES + TRAILER_BYTES) as u64)?;
    let mut expected_checksum = [0u8; TRAILER_BYTES];
    file.seek(SeekFrom::Start(HEADER_BYTES as u64 + body_len))
        .ok()?;
    file.read_exact(&mut expected_checksum).ok()?;
    file.seek(SeekFrom::Start(HEADER_BYTES as u64)).ok()?;

    let hashing = HashingReader {
        inner: BufReader::with_capacity(64 * 1024, file.take(body_len)),
        hasher: Sha256::new(),
    };
    let mut decoder = BufReader::with_capacity(64 * 1024, DeflateDecoder::new(hashing));
    let zone_count = read_u32(&mut decoder).ok()? as usize;
    if zone_count != expected_zones {
        return None;
    }
    let mut result = Vec::new();
    result.try_reserve_exact(zone_count).ok()?;
    for _ in 0..zone_count {
        let outer_count = read_u32(&mut decoder).ok()?;
        let index_count = read_u32(&mut decoder).ok()? as usize;
        let mut indices = Vec::new();
        indices.try_reserve_exact(index_count).ok()?;
        let mut prev = 0i64;
        for _ in 0..index_count {
            let delta = zigzag_decode(read_varint(&mut decoder).ok()?);
            prev = prev.checked_add(delta)?;
            let idx = u32::try_from(prev).ok()?;
            indices.push(idx);
        }
        let chunk_count = read_u32(&mut decoder).ok()? as usize;
        let mut hole_chunks = Vec::new();
        hole_chunks.try_reserve_exact(chunk_count).ok()?;
        for _ in 0..chunk_count {
            let mut raw = [0u8; 48];
            decoder.read_exact(&mut raw).ok()?;
            let start = u32::from_le_bytes(raw[0..4].try_into().ok()?);
            let count = u32::from_le_bytes(raw[4..8].try_into().ok()?);
            let ring_start = u32::from_le_bytes(raw[8..12].try_into().ok()?);
            let ring_count = u32::from_le_bytes(raw[12..16].try_into().ok()?);
            let min_x = f64::from_bits(u64::from_le_bytes(raw[16..24].try_into().ok()?));
            let min_y = f64::from_bits(u64::from_le_bytes(raw[24..32].try_into().ok()?));
            let max_x = f64::from_bits(u64::from_le_bytes(raw[32..40].try_into().ok()?));
            let max_y = f64::from_bits(u64::from_le_bytes(raw[40..48].try_into().ok()?));
            hole_chunks.push(CopperChunk {
                start,
                count,
                ring_start,
                ring_count,
                bounds: Bounds {
                    min: Point::new(min_x, min_y),
                    max: Point::new(max_x, max_y),
                },
            });
        }
        result.push(CachedZoneTriangles {
            outer_count,
            indices,
            hole_chunks,
        });
    }
    // Reject trailing uncompressed data after the expected records.
    let mut extra = [0u8; 1];
    if decoder.read(&mut extra).ok()? != 0 {
        return None;
    }
    // Drain any remaining compressed framing bytes into the hasher before verifying the trailer.
    let mut hashing = decoder.into_inner().into_inner();
    let mut drain = [0u8; 256];
    while hashing.read(&mut drain).ok()? > 0 {}
    let actual_checksum: [u8; 32] = hashing.hasher.finalize().into();
    if actual_checksum != expected_checksum {
        return None;
    }
    Some(result)
}

fn read_u32(reader: &mut impl Read) -> io::Result<u32> {
    let mut buf = [0u8; 4];
    reader.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pomelo_core::{copper::MeshLimits, task::CancellationToken};

    fn sample_rings(offset: f64) -> Vec<Vec<Point>> {
        vec![
            vec![
                Point::new(offset, 0.0),
                Point::new(offset + 20.0, 0.0),
                Point::new(offset + 20.0, 20.0),
                Point::new(offset, 20.0),
            ],
            vec![
                Point::new(offset + 5.0, 5.0),
                Point::new(offset + 15.0, 5.0),
                Point::new(offset + 15.0, 15.0),
                Point::new(offset + 5.0, 15.0),
            ],
        ]
    }

    fn simple_rect_rings(offset: f64) -> Vec<Vec<Point>> {
        vec![vec![
            Point::new(offset, 0.0),
            Point::new(offset + 5.0, 0.0),
            Point::new(offset + 5.0, 5.0),
            Point::new(offset, 5.0),
        ]]
    }

    #[test]
    fn roundtrip_preserves_exact_triangles_and_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let cache = TriangulationCache::new(dir.path().to_path_buf());
        let cancel = CancellationToken::default();
        let rings_a = sample_rings(0.0);
        let rings_b = sample_rings(50.0);
        let pending_a =
            CopperMesh::prepare(&rings_a, &[], &MeshLimits::default(), &cancel).unwrap();
        let pending_b =
            CopperMesh::prepare(&rings_b, &[], &MeshLimits::default(), &cancel).unwrap();
        let key = cache.compute_key(&[&pending_a, &pending_b]);
        assert!(cache.load(key, 2).is_none());

        let mesh_a = pending_a.finish(&cancel).unwrap();
        let mesh_b = pending_b.finish(&cancel).unwrap();
        assert!(cache.store(key, &[&mesh_a, &mesh_b]));

        let loaded = cache.load(key, 2).expect("cache hit expected");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].outer_count, mesh_a.outer_count);
        assert_eq!(loaded[0].indices, mesh_a.indices);
        assert_eq!(loaded[0].hole_chunks.len(), mesh_a.hole_chunks.len());
        assert_eq!(loaded[1].outer_count, mesh_b.outer_count);
        assert_eq!(loaded[1].indices, mesh_b.indices);

        // Rebuild PendingCopperMesh and verify finish_with_triangles produces identical CopperMesh.
        let pending_a2 =
            CopperMesh::prepare(&rings_a, &[], &MeshLimits::default(), &cancel).unwrap();
        let rebuilt = pending_a2
            .finish_with_triangles(
                loaded[0].indices.clone(),
                loaded[0].outer_count,
                loaded[0].hole_chunks.clone(),
            )
            .unwrap();
        assert_eq!(rebuilt.indices, mesh_a.indices);
        assert_eq!(rebuilt.outer_count, mesh_a.outer_count);
        assert_eq!(rebuilt.vertices, mesh_a.vertices);
    }

    #[test]
    fn corrupted_entry_is_rejected_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let cache = TriangulationCache::new(dir.path().to_path_buf());
        let cancel = CancellationToken::default();
        let rings = sample_rings(0.0);
        let pending = CopperMesh::prepare(&rings, &[], &MeshLimits::default(), &cancel).unwrap();
        let key = cache.compute_key(&[&pending]);
        let mesh = pending.finish(&cancel).unwrap();
        assert!(cache.store(key, &[&mesh]));

        let path = cache.entry_path(key);
        let mut bytes = fs::read(&path).unwrap();
        let mid = HEADER_BYTES + (bytes.len() - HEADER_BYTES - TRAILER_BYTES) / 2;
        bytes[mid] ^= 0xff;
        fs::write(&path, &bytes).unwrap();

        assert!(cache.load(key, 1).is_none());
        assert!(!path.exists(), "corrupt cache file should be cleaned up");
    }

    #[test]
    fn selective_filtering_skips_tiny_hole_free_polygons_and_shards_cacheable_ones() {
        let dir = tempfile::tempdir().unwrap();
        let cache = TriangulationCache::new(dir.path().to_path_buf());
        let cancel = CancellationToken::default();
        let tiny = CopperMesh::prepare(
            &simple_rect_rings(0.0),
            &[],
            &MeshLimits::default(),
            &cancel,
        )
        .unwrap();
        let with_hole =
            CopperMesh::prepare(&sample_rings(20.0), &[], &MeshLimits::default(), &cancel).unwrap();
        assert!(!TriangulationCache::is_cacheable(&tiny));
        assert!(TriangulationCache::is_cacheable(&with_hole));
        let shards = cache.plan_shards(&[Some(&tiny), Some(&with_hole)]);
        assert_eq!(shards.len(), 1);
        assert_eq!(shards[0].job_indices, vec![1]);
    }

    #[test]
    fn lru_eviction_bounds_total_cache_size() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::default();
        let mut meshes = Vec::new();
        let mut keys = Vec::new();
        let probe = TriangulationCache::new(dir.path().to_path_buf());
        for i in 0..6 {
            let rings = sample_rings(f64::from(i) * 100.0);
            let pending =
                CopperMesh::prepare(&rings, &[], &MeshLimits::default(), &cancel).unwrap();
            keys.push(probe.compute_key(&[&pending]));
            meshes.push(pending.finish(&cancel).unwrap());
        }
        assert!(probe.store(keys[0], &[&meshes[0]]));
        let one_size = fs::metadata(probe.entry_path(keys[0])).unwrap().len();
        let _ = fs::remove_file(probe.entry_path(keys[0]));

        // Budget fits 3 entries; writing 6 should evict older files while keeping the newest.
        let cache = TriangulationCache::with_max_bytes(dir.path().to_path_buf(), one_size * 3);
        for (idx, (key, mesh)) in keys.iter().zip(&meshes).enumerate() {
            assert!(cache.store(*key, &[mesh]));
            if idx < 5 {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
        let total: u64 = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum();
        assert!(
            total <= one_size * 3,
            "total cache bytes {total} exceeded cap {}",
            one_size * 3
        );
        assert!(
            cache.load(*keys.last().unwrap(), 1).is_some(),
            "newest entry must survive eviction"
        );
    }
}
