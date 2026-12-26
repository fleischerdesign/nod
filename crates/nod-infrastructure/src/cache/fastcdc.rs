//! Deterministic FastCDC v1 chunker (delegates to the shared store-path
//! implementation so core distribution and cache produce identical chunks).

pub use crate::store_path::chunking::{chunk_slice, FastCdcReader};

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::cache::model::ChunkingSpec;

    fn spec() -> ChunkingSpec {
        ChunkingSpec {
            min: 64,
            avg: 128,
            max: 512,
        }
    }

    #[test]
    fn chunking_is_deterministic_and_reassembles_exactly() {
        let data: Vec<u8> = (0..10_000u32)
            .map(|index| ((index * 31 + 7) % 251) as u8)
            .collect();
        let first = chunk_slice(&data, spec());
        let second = chunk_slice(&data, spec());
        assert_eq!(first, second);
        assert_eq!(first.concat(), data);
        assert!(first.iter().all(|chunk| chunk.len() <= 512));
        assert!(first[..first.len() - 1]
            .iter()
            .all(|chunk| chunk.len() >= 64));
        assert!(first.len() > 10);
        assert_ne!(chunk_slice(&data, ChunkingSpec::default()), first);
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
        // Content-defined chunking should share many chunk boundaries in the
        // unchanged tail instead of shifting every subsequent chunk.
        let base_set: std::collections::BTreeSet<&[u8]> = base.iter().map(Vec::as_slice).collect();
        let shared = shifted_chunks
            .iter()
            .filter(|chunk| base_set.contains(chunk.as_slice()))
            .count();
        assert!(
            shared >= base.len() / 2,
            "shared={shared} base={}",
            base.len()
        );
    }

    #[test]
    fn small_and_empty_inputs_are_handled() {
        assert!(chunk_slice(&[], spec()).is_empty());
        let tiny = b"abc";
        assert_eq!(chunk_slice(tiny, spec()), vec![tiny.to_vec()]);
    }
}
