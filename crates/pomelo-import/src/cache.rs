//! Content-hashed binary disk cache for copper polygon triangulations.
//!
//! Entries are keyed by the SHA-256 digest of exact IEEE-754 contour coordinates,
//! ring offsets, and Morton hole ordering. Payloads carry an independent SHA-256
//! integrity checksum, are written atomically via temp-file rename, and are pruned
//! by oldest modification time when the directory exceeds its byte budget.

use pomelo_core::{
    copper::{CopperChunk, CopperMesh, PendingCopperMesh},
    model::{Bounds, Point},
};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

const MAGIC: [u8; 8] = *b"PTRI\0\0\0\x01";
const HEADER_BYTES: usize = 8 + 32;
const KEY_DOMAIN: &[u8] = b"pomelo-ptri-v1";
const MAX_CACHE_FILE_BYTES: u64 = 512 * 1024 * 1024;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Default maximum disk budget for cached triangulation files (256 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct CachedZoneTriangles {
    pub outer_count: u32,
    pub indices: Vec<u32>,
    pub hole_chunks: Vec<CopperChunk>,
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

    /// Compute the deterministic SHA-256 key over a batch of pending zone meshes.
    pub fn compute_key(&self, meshes: &[&PendingCopperMesh]) -> [u8; 32] {
        let per_zone: Vec<[u8; 32]> = if meshes.len() >= 16 {
            meshes
                .par_iter()
                .map(|mesh| hash_pending_mesh(mesh))
                .collect()
        } else {
            meshes.iter().map(|mesh| hash_pending_mesh(mesh)).collect()
        };
        let mut hasher = Sha256::new();
        hasher.update(KEY_DOMAIN);
        hasher.update((per_zone.len() as u64).to_le_bytes());
        for digest in &per_zone {
            hasher.update(digest);
        }
        hasher.finalize().into()
    }

    pub fn entry_path(&self, key: [u8; 32]) -> PathBuf {
        self.root.join(format!("{}.ptri", hex::encode(key)))
    }

    /// Load and verify cached zone triangles for `key`.
    /// Returns `None` on miss, IO failure, checksum mismatch, or structural corruption.
    pub fn load(&self, key: [u8; 32], expected_zones: usize) -> Option<Vec<CachedZoneTriangles>> {
        let path = self.entry_path(key);
        let metadata = fs::metadata(&path).ok()?;
        let cap = self.max_bytes.min(MAX_CACHE_FILE_BYTES);
        if !metadata.is_file() || metadata.len() < HEADER_BYTES as u64 || metadata.len() > cap {
            return None;
        }
        let bytes = fs::read(&path).ok()?;
        match decode_payload(&bytes, expected_zones) {
            Some(entries) => Some(entries),
            None => {
                // Remove corrupted or mismatched entry so the next store replaces it cleanly.
                let _ = fs::remove_file(&path);
                None
            }
        }
    }

    /// Atomically persist completed zone triangulations and prune oldest entries if over budget.
    /// Disk failures are best-effort and never abort a board import.
    pub fn store(&self, key: [u8; 32], meshes: &[&CopperMesh]) -> bool {
        if self.max_bytes == 0 {
            return false;
        }
        let max_file_bytes = self.max_bytes.min(MAX_CACHE_FILE_BYTES);
        let Some(bytes) = encode_payload(meshes, max_file_bytes) else {
            return false;
        };
        if fs::create_dir_all(&self.root).is_err() {
            return false;
        }
        let final_path = self.entry_path(key);
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self.root.join(format!(
            "{}.{}.{}.tmp",
            hex::encode(key),
            std::process::id(),
            seq
        ));
        let write_result = (|| -> std::io::Result<()> {
            let mut file = fs::File::create(&tmp_path)?;
            file.write_all(&bytes)?;
            file.flush()?;
            fs::rename(&tmp_path, &final_path)?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
            return false;
        }
        self.evict_if_needed(&final_path);
        true
    }

    fn evict_if_needed(&self, keep: &Path) {
        let Ok(read_dir) = fs::read_dir(&self.root) else {
            return;
        };
        let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total = 0u64;
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("ptri") {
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
            if path == keep {
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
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

fn encode_payload(meshes: &[&CopperMesh], max_file_bytes: u64) -> Option<Vec<u8>> {
    let zone_count = u32::try_from(meshes.len()).ok()?;
    let mut payload_len = 4usize;
    for mesh in meshes {
        payload_len = payload_len
            .checked_add(12)?
            .checked_add(mesh.indices.len().checked_mul(4)?)?
            .checked_add(mesh.hole_chunks.len().checked_mul(48)?)?;
    }
    let total_len = HEADER_BYTES.checked_add(payload_len)?;
    if total_len as u64 > max_file_bytes {
        return None;
    }
    let mut out = Vec::new();
    out.try_reserve_exact(total_len).ok()?;
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&[0u8; 32]);
    out.extend_from_slice(&zone_count.to_le_bytes());
    for mesh in meshes {
        let index_count = u32::try_from(mesh.indices.len()).ok()?;
        let chunk_count = u32::try_from(mesh.hole_chunks.len()).ok()?;
        out.extend_from_slice(&mesh.outer_count.to_le_bytes());
        out.extend_from_slice(&index_count.to_le_bytes());
        for &index in &mesh.indices {
            out.extend_from_slice(&index.to_le_bytes());
        }
        out.extend_from_slice(&chunk_count.to_le_bytes());
        for chunk in &mesh.hole_chunks {
            out.extend_from_slice(&chunk.start.to_le_bytes());
            out.extend_from_slice(&chunk.count.to_le_bytes());
            out.extend_from_slice(&chunk.ring_start.to_le_bytes());
            out.extend_from_slice(&chunk.ring_count.to_le_bytes());
            out.extend_from_slice(&chunk.bounds.min.x.to_bits().to_le_bytes());
            out.extend_from_slice(&chunk.bounds.min.y.to_bits().to_le_bytes());
            out.extend_from_slice(&chunk.bounds.max.x.to_bits().to_le_bytes());
            out.extend_from_slice(&chunk.bounds.max.y.to_bits().to_le_bytes());
        }
    }
    let checksum: [u8; 32] = Sha256::digest(&out[HEADER_BYTES..]).into();
    out[8..HEADER_BYTES].copy_from_slice(&checksum);
    Some(out)
}

fn decode_payload(bytes: &[u8], expected_zones: usize) -> Option<Vec<CachedZoneTriangles>> {
    if bytes.len() < HEADER_BYTES || bytes[..8] != MAGIC {
        return None;
    }
    let payload = &bytes[HEADER_BYTES..];
    let checksum: [u8; 32] = Sha256::digest(payload).into();
    if bytes[8..HEADER_BYTES] != checksum {
        return None;
    }
    let mut cursor = payload;
    let zone_count = read_u32(&mut cursor)? as usize;
    if zone_count != expected_zones {
        return None;
    }
    let mut result = Vec::new();
    result.try_reserve_exact(zone_count).ok()?;
    for _ in 0..zone_count {
        let outer_count = read_u32(&mut cursor)?;
        let index_count = read_u32(&mut cursor)? as usize;
        let index_bytes = index_count.checked_mul(4)?;
        if cursor.len() < index_bytes {
            return None;
        }
        let mut indices = Vec::new();
        indices.try_reserve_exact(index_count).ok()?;
        for &chunk in cursor[..index_bytes].as_chunks::<4>().0 {
            indices.push(u32::from_le_bytes(chunk));
        }
        cursor = &cursor[index_bytes..];

        let chunk_count = read_u32(&mut cursor)? as usize;
        let chunk_bytes = chunk_count.checked_mul(48)?;
        if cursor.len() < chunk_bytes {
            return None;
        }
        let mut hole_chunks = Vec::new();
        hole_chunks.try_reserve_exact(chunk_count).ok()?;
        for raw in cursor[..chunk_bytes].as_chunks::<48>().0 {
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
        cursor = &cursor[chunk_bytes..];
        result.push(CachedZoneTriangles {
            outer_count,
            indices,
            hole_chunks,
        });
    }
    if !cursor.is_empty() {
        return None;
    }
    Some(result)
}

fn read_u32(cursor: &mut &[u8]) -> Option<u32> {
    if cursor.len() < 4 {
        return None;
    }
    let value = u32::from_le_bytes([cursor[0], cursor[1], cursor[2], cursor[3]]);
    *cursor = &cursor[4..];
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pomelo_core::{copper::MeshLimits, task::CancellationToken};

    fn sample_rings(offset: f64) -> Vec<Vec<Point>> {
        vec![
            vec![
                Point::new(offset, offset),
                Point::new(offset + 20.0, offset),
                Point::new(offset + 20.0, offset + 20.0),
                Point::new(offset + 10.0, offset + 12.0),
                Point::new(offset, offset + 20.0),
            ],
            vec![
                Point::new(offset + 2.0, offset + 2.0),
                Point::new(offset + 6.0, offset + 2.0),
                Point::new(offset + 6.0, offset + 6.0),
                Point::new(offset + 2.0, offset + 6.0),
            ],
        ]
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

        let expected_a = pending_a.finish(&cancel).unwrap();
        let expected_b = pending_b.finish(&cancel).unwrap();
        assert!(cache.store(key, &[&expected_a, &expected_b]));

        let loaded = cache.load(key, 2).expect("cache hit");
        assert_eq!(loaded.len(), 2);
        let replay_a = CopperMesh::prepare(&rings_a, &[], &MeshLimits::default(), &cancel)
            .unwrap()
            .finish_with_triangles(
                loaded[0].indices.clone(),
                loaded[0].outer_count,
                loaded[0].hole_chunks.clone(),
            )
            .unwrap();
        let replay_b = CopperMesh::prepare(&rings_b, &[], &MeshLimits::default(), &cancel)
            .unwrap()
            .finish_with_triangles(
                loaded[1].indices.clone(),
                loaded[1].outer_count,
                loaded[1].hole_chunks.clone(),
            )
            .unwrap();
        assert_eq!(replay_a.indices, expected_a.indices);
        assert_eq!(replay_a.outer_count, expected_a.outer_count);
        assert_eq!(replay_a.hole_chunks.len(), expected_a.hole_chunks.len());
        assert_eq!(replay_b.indices, expected_b.indices);
        assert_eq!(replay_b.outer_count, expected_b.outer_count);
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
        let mut raw = fs::read(&path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        fs::write(&path, &raw).unwrap();

        assert!(cache.load(key, 1).is_none());
        assert!(!path.exists(), "corrupted file should be evicted on read");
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
        let one_size = encode_payload(&[&meshes[0]], MAX_CACHE_FILE_BYTES)
            .unwrap()
            .len() as u64;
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
