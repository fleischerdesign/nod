//! Deterministic FastCDC v1 chunker shared by core store-path distribution and
//! the cache engine.
//!
//! Boundaries are defined by a fixed gear table generated from a fixed seed
//! and a gear rolling hash with min/avg/max cut points. The algorithm is
//! versioned by the chunking identifier stored in manifests; changing the
//! parameters produces a new identifier without invalidating old manifests.

use std::io::{self, Read};
use std::sync::OnceLock;

const READ_BLOCK: usize = 64 * 1024;

/// Minimal parameter accessor so cache and core chunking spec types share one
/// algorithm implementation.
pub trait ChunkingParams {
    /// Minimum chunk size.
    fn chunk_min(&self) -> u32;
    /// Average (target) chunk size.
    fn chunk_avg(&self) -> u32;
    /// Maximum chunk size.
    fn chunk_max(&self) -> u32;
}

impl ChunkingParams for nod_domain::store_path::ChunkingSpec {
    fn chunk_min(&self) -> u32 {
        self.min
    }
    fn chunk_avg(&self) -> u32 {
        self.avg
    }
    fn chunk_max(&self) -> u32 {
        self.max
    }
}

impl ChunkingParams for nod_domain::cache::model::ChunkingSpec {
    fn chunk_min(&self) -> u32 {
        self.min
    }
    fn chunk_avg(&self) -> u32 {
        self.avg
    }
    fn chunk_max(&self) -> u32 {
        self.max
    }
}

fn gear_table() -> &'static [u64; 256] {
    static TABLE: OnceLock<[u64; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut table = [0u64; 256];
        for slot in &mut table {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            *slot = z ^ (z >> 31);
        }
        table
    })
}

fn cut_point<S: ChunkingParams>(buffer: &[u8], spec: &S) -> usize {
    if buffer.is_empty() {
        return 0;
    }
    let max = (spec.chunk_max() as usize).min(buffer.len());
    let min = spec.chunk_min() as usize;
    if max <= min {
        return max;
    }
    let table = gear_table();
    let mask = u64::from(spec.chunk_avg()) - 1;
    let mut hash = 0u64;
    for byte in &buffer[..min] {
        hash = hash.rotate_left(1).wrapping_add(table[*byte as usize]);
    }
    for (index, byte) in buffer[min..max].iter().enumerate() {
        hash = hash.rotate_left(1).wrapping_add(table[*byte as usize]);
        if hash & mask == 0 {
            return min + index + 1;
        }
    }
    max
}

/// Streaming deterministic chunk reader.
pub struct FastCdcReader<R: Read, S: ChunkingParams> {
    reader: R,
    spec: S,
    buffer: Vec<u8>,
    eof: bool,
}

impl<R: Read, S: ChunkingParams> FastCdcReader<R, S> {
    /// Creates a streaming chunker over `reader`.
    pub fn new(reader: R, spec: S) -> Self {
        let capacity = spec.chunk_max() as usize + READ_BLOCK;
        Self {
            reader,
            spec,
            buffer: Vec::with_capacity(capacity),
            eof: false,
        }
    }

    fn fill(&mut self) -> io::Result<()> {
        if self.eof {
            return Ok(());
        }
        let mut block = [0u8; READ_BLOCK];
        while self.buffer.len() < self.spec.chunk_max() as usize {
            let read = self.reader.read(&mut block)?;
            if read == 0 {
                self.eof = true;
                break;
            }
            self.buffer.extend_from_slice(&block[..read]);
        }
        Ok(())
    }

    /// Reads the next chunk, returning `None` at EOF.
    pub fn next_chunk(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.buffer.is_empty() {
            self.fill()?;
        }
        if self.buffer.is_empty() {
            return Ok(None);
        }
        let cut = cut_point(&self.buffer, &self.spec);
        let chunk = self.buffer[..cut].to_vec();
        self.buffer.copy_within(cut.., 0);
        self.buffer.truncate(self.buffer.len() - cut);
        Ok(Some(chunk))
    }
}

/// Chunks an in-memory slice with the same boundaries as [`FastCdcReader`].
pub fn chunk_slice<S: ChunkingParams>(data: &[u8], spec: S) -> Vec<Vec<u8>> {
    let mut reader = FastCdcReader::new(io::Cursor::new(data), spec);
    let mut out = Vec::new();
    while let Some(chunk) = reader.next_chunk().expect("in-memory chunking") {
        out.push(chunk);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::artifact::ArtifactHash;

    fn spec() -> nod_domain::store_path::ChunkingSpec {
        nod_domain::store_path::ChunkingSpec {
            min: 64,
            avg: 128,
            max: 512,
        }
    }

    fn cache_spec() -> nod_domain::cache::model::ChunkingSpec {
        nod_domain::cache::model::ChunkingSpec {
            min: 64,
            avg: 128,
            max: 512,
        }
    }

    fn sample_data() -> Vec<u8> {
        (0..50_000u32)
            .map(|index| ((index * 31 + 7) % 251) as u8)
            .collect()
    }

    #[test]
    fn chunking_is_deterministic_and_reassembles_exactly() {
        let data = sample_data();
        let first = chunk_slice(&data, spec());
        let second = chunk_slice(&data, spec());
        assert_eq!(first, second);
        assert_eq!(first.concat(), data);
        assert!(first.iter().all(|chunk| chunk.len() <= 512));
        assert!(first[..first.len() - 1]
            .iter()
            .all(|chunk| chunk.len() >= 64));
        assert!(first.len() > 10);
        assert_ne!(
            chunk_slice(&data, nod_domain::store_path::ChunkingSpec::default()),
            first
        );
    }

    #[test]
    fn boundaries_shift_locally_after_insertion() {
        let data: Vec<u8> = (0..20_000u32).map(|index| (index % 251) as u8).collect();
        let base = chunk_slice(&data, spec());
        let mut shifted = data[..100].to_vec();
        shifted.extend_from_slice(b"inserted bytes to shift the chunking window");
        shifted.extend_from_slice(&data[100..]);
        let shifted_chunks = chunk_slice(&shifted, spec());
        assert_eq!(shifted_chunks.concat(), shifted);
        let base_set: std::collections::BTreeSet<&[u8]> = base.iter().map(Vec::as_slice).collect();
        let shared = shifted_chunks
            .iter()
            .filter(|chunk| base_set.contains(chunk.as_slice()))
            .count();
        assert!(shared >= base.len() / 2);
    }

    #[test]
    fn small_and_empty_inputs_are_handled() {
        assert!(chunk_slice(&[], spec()).is_empty());
        let tiny = b"abc";
        assert_eq!(chunk_slice(tiny, spec()), vec![tiny.to_vec()]);
    }

    #[test]
    fn cache_and_core_chunking_are_byte_for_byte_parity() {
        let data = sample_data();
        let core_chunks = chunk_slice(&data, spec());
        let cache_chunks = chunk_slice(&data, cache_spec());
        assert_eq!(core_chunks, cache_chunks);
        let core_hashes: Vec<ArtifactHash> = core_chunks
            .iter()
            .map(|chunk| ArtifactHash::of_bytes(chunk))
            .collect();
        let cache_hashes: Vec<ArtifactHash> = cache_chunks
            .iter()
            .map(|chunk| ArtifactHash::of_bytes(chunk))
            .collect();
        assert_eq!(core_hashes, cache_hashes);
    }
}
