//! Chunk/variant compression helpers (zstd and none).

use std::io::{Read, Write};
use std::path::Path;

use nod_domain::cache::model::CacheCompression;
use nod_domain::errors::NodError;

/// Default zstd level when none is configured.
pub const DEFAULT_ZSTD_LEVEL: i32 = 3;

fn compression_error(context: &str, detail: impl std::fmt::Display) -> NodError {
    NodError::artifact("cache.compression", format!("{context}: {detail}"))
}

/// Validates a compression level for the codec.
pub fn validate_level(
    codec: CacheCompression,
    level: Option<i32>,
) -> Result<Option<i32>, NodError> {
    match (codec, level) {
        (CacheCompression::None, Some(_)) => Err(NodError::config(
            "compression level is not valid for `none`",
        )),
        (CacheCompression::Zstd, Some(level)) if !(1..=22).contains(&level) => {
            Err(NodError::config("zstd compression level must be 1..=22"))
        }
        (CacheCompression::Zstd, None) => Ok(Some(DEFAULT_ZSTD_LEVEL)),
        (_, level) => Ok(level),
    }
}

/// Compresses bytes with the selected codec.
pub fn compress_bytes(
    codec: CacheCompression,
    level: Option<i32>,
    data: &[u8],
) -> Result<Vec<u8>, NodError> {
    let _ = validate_level(codec, level)?;
    match codec {
        CacheCompression::None => Ok(data.to_vec()),
        CacheCompression::Zstd => {
            let level = validate_level(codec, level)?.unwrap_or(DEFAULT_ZSTD_LEVEL);
            zstd::bulk::compress(data, level)
                .map_err(|error| compression_error("zstd compression failed", error))
        }
    }
}

/// Decompresses bytes with a hard output bound.
pub fn decompress_bytes(
    codec: CacheCompression,
    data: &[u8],
    max_bytes: u64,
) -> Result<Vec<u8>, NodError> {
    match codec {
        CacheCompression::None => {
            if data.len() as u64 > max_bytes {
                return Err(NodError::artifact(
                    "artifact.limit",
                    format!("decompressed data exceeds {max_bytes} bytes"),
                ));
            }
            Ok(data.to_vec())
        }
        CacheCompression::Zstd => {
            let decoder = zstd::stream::Decoder::new(data)
                .map_err(|error| compression_error("cannot open zstd decoder", error))?;
            read_bounded(decoder, max_bytes, "zstd")
        }
    }
}

fn read_bounded<R: Read>(mut reader: R, max_bytes: u64, label: &str) -> Result<Vec<u8>, NodError> {
    let mut out = Vec::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| compression_error(&format!("cannot decode {label} data"), error))?;
        if read == 0 {
            break;
        }
        if out.len() as u64 + read as u64 > max_bytes {
            return Err(NodError::artifact(
                "artifact.limit",
                format!("{label} decoded output exceeds {max_bytes} bytes"),
            ));
        }
        out.extend_from_slice(&buffer[..read]);
    }
    Ok(out)
}

/// Decompresses a source file into `destination` streaming with a hard output
/// bound; returns the raw byte count.
pub fn decompress_file_to_path(
    codec: CacheCompression,
    source: &Path,
    destination: &Path,
    max_bytes: u64,
) -> Result<u64, NodError> {
    let input = std::fs::File::open(source).map_err(|error| {
        NodError::artifact(
            "cache.io",
            format!(
                "cannot open compressed source {}: {error}",
                source.display()
            ),
        )
    })?;
    let mut output = std::fs::File::create(destination).map_err(|error| {
        NodError::artifact(
            "cache.io",
            format!(
                "cannot create decompression target {}: {error}",
                destination.display()
            ),
        )
    })?;
    match codec {
        CacheCompression::None => {
            let mut reader = std::io::BufReader::new(input);
            copy_bounded(&mut reader, &mut output, max_bytes, "raw")
        }
        CacheCompression::Zstd => {
            let mut decoder = zstd::stream::Decoder::new(input)
                .map_err(|error| compression_error("cannot open zstd decoder", error))?;
            copy_bounded(&mut decoder, &mut output, max_bytes, "zstd")
        }
    }
    .inspect_err(|_| {
        let _ = std::fs::remove_file(destination);
    })
}

fn copy_bounded<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    max_bytes: u64,
    label: &str,
) -> Result<u64, NodError> {
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| compression_error(&format!("cannot read {label} data"), error))?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > max_bytes {
            return Err(NodError::artifact(
                "artifact.limit",
                format!("{label} decoded output exceeds {max_bytes} bytes"),
            ));
        }
        writer
            .write_all(&buffer[..read])
            .map_err(|error| compression_error("cannot write decompressed data", error))?;
    }
    writer
        .flush()
        .map_err(|error| compression_error("cannot flush decompressed data", error))?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zstd_and_none_roundtrip_with_bounds() {
        let data = vec![7u8; 128 * 1024];
        for (codec, level) in [
            (CacheCompression::None, None),
            (CacheCompression::Zstd, Some(3)),
        ] {
            let compressed = compress_bytes(codec, level, &data).unwrap();
            assert_eq!(
                decompress_bytes(codec, &compressed, data.len() as u64).unwrap(),
                data
            );
            assert!(decompress_bytes(codec, &compressed, 100).is_err());
        }
        let compressed = compress_bytes(CacheCompression::Zstd, Some(3), &data).unwrap();
        assert!(compressed.len() < data.len());
        assert!(compress_bytes(CacheCompression::None, Some(3), &data).is_err());
        assert!(compress_bytes(CacheCompression::Zstd, Some(99), &data).is_err());
    }
}
