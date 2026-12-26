//! Cache-facing NAR validation wrapper (delegates to the shared strict NAR
//! validator while preserving legacy `cache.invalid_nar` error codes).

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use nod_domain::errors::NodError;
use nod_domain::store_path::StorePathError;

fn map_nar_error(error: StorePathError) -> NodError {
    match error {
        StorePathError::Path(_) | StorePathError::Invalid(_) => {
            NodError::artifact("cache.invalid_nar", error.detail())
        }
        StorePathError::Limit(_) => NodError::artifact("artifact.limit", error.detail()),
        StorePathError::Io(_) => NodError::artifact("cache.io", error.detail()),
        other => NodError::artifact("cache.invalid_nar", other.detail()),
    }
}

/// Validates a raw NAR stream from `reader`, ensuring exact EOF after the root
/// node.
pub fn validate_nar_reader<R: Read>(reader: R) -> Result<(), NodError> {
    crate::store_path::nar::validate_nar_reader(reader).map_err(map_nar_error)
}

/// Validates a raw NAR file.
pub fn validate_nar_file(path: &Path) -> Result<(), NodError> {
    let file = File::open(path).map_err(|error| {
        NodError::artifact(
            "cache.io",
            format!("cannot open NAR file {}: {error}", path.display()),
        )
    })?;
    validate_nar_reader(BufReader::new(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(bytes);
        let padding = (8 - (bytes.len() % 8)) % 8;
        out.extend(std::iter::repeat_n(0u8, padding));
        out
    }

    fn empty_dir_nar() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(token(b"nix-archive-1"));
        out.extend(token(b"("));
        out.extend(token(b"type"));
        out.extend(token(b"directory"));
        out.extend(token(b")"));
        out
    }

    #[test]
    fn valid_nar_is_accepted_and_trailing_or_traversal_rejected() {
        let valid = empty_dir_nar();
        validate_nar_reader(valid.as_slice()).unwrap();
        let mut trailing = valid.clone();
        trailing.push(1);
        assert!(validate_nar_reader(trailing.as_slice()).is_err());

        let mut bad = Vec::new();
        bad.extend(token(b"nix-archive-1"));
        bad.extend(token(b"("));
        bad.extend(token(b"type"));
        bad.extend(token(b"directory"));
        bad.extend(token(b"entry"));
        bad.extend(token(b"("));
        bad.extend(token(b"name"));
        bad.extend(token(b"../escape"));
        bad.extend(token(b"node"));
        bad.extend(token(b"("));
        bad.extend(token(b"type"));
        bad.extend(token(b"regular"));
        bad.extend(token(b"contents"));
        bad.extend(token(b"x"));
        bad.extend(token(b")"));
        bad.extend(token(b")"));
        bad.extend(token(b")"));
        assert!(validate_nar_reader(bad.as_slice()).is_err());
    }
}
