//! Strict streaming NAR syntax validator shared by core store-path
//! distribution and the cache engine.
//!
//! Nix remains the final safe store importer; nod rejects malformed,
//! traversal-shaped, oversized or non-canonical NARs before import/storage.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use nod_domain::store_path::{NixSha256, StorePathError};
use sha2::{Digest, Sha256};

/// NAR validation bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NarValidationLimits {
    /// Maximum directory nesting depth.
    pub max_depth: usize,
    /// Maximum total node entries.
    pub max_entries: usize,
    /// Maximum single regular-file contents length.
    pub max_file_bytes: u64,
    /// Maximum symlink target length.
    pub max_symlink_bytes: u64,
    /// Maximum NAR size when known (`0` = unlimited).
    pub max_nar_bytes: u64,
}

impl Default for NarValidationLimits {
    fn default() -> Self {
        Self {
            max_depth: 128,
            max_entries: 1_000_000,
            max_file_bytes: u64::MAX,
            max_symlink_bytes: 4096,
            max_nar_bytes: 0,
        }
    }
}

struct NarReader<R: Read> {
    inner: R,
    entries: usize,
    bytes_read: u64,
    limits: NarValidationLimits,
    capture_flat_content: bool,
    root_regular_hasher: Option<Sha256>,
    root_regular_content_digest: Option<NixSha256>,
}

impl<R: Read> NarReader<R> {
    fn new(inner: R, limits: NarValidationLimits, capture_flat_content: bool) -> Self {
        Self {
            inner,
            entries: 0,
            bytes_read: 0,
            limits,
            capture_flat_content,
            root_regular_hasher: None,
            root_regular_content_digest: None,
        }
    }

    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), StorePathError> {
        self.inner.read_exact(out).map_err(|error| {
            StorePathError::Invalid(format!("truncated or malformed NAR: {error}"))
        })?;
        self.bytes_read = self.bytes_read.saturating_add(out.len() as u64);
        if self.limits.max_nar_bytes > 0 && self.bytes_read > self.limits.max_nar_bytes {
            return Err(StorePathError::Limit(format!(
                "NAR exceeds configured max_nar_bytes {}",
                self.limits.max_nar_bytes
            )));
        }
        Ok(())
    }

    fn read_u64(&mut self) -> Result<u64, StorePathError> {
        let mut bytes = [0u8; 8];
        self.read_exact(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn read_token_bytes(&mut self, max_len: usize) -> Result<Vec<u8>, StorePathError> {
        let len = self.read_u64()?;
        if len > max_len as u64 {
            return Err(StorePathError::Limit(format!(
                "NAR token length {len} exceeds {max_len}"
            )));
        }
        let len_usize = len as usize;
        if len_usize > 0 {
            let mut bytes = vec![0u8; len_usize];
            self.read_exact(&mut bytes)?;
            let padding = (8 - (len_usize % 8)) % 8;
            if padding > 0 {
                let mut pad = [0u8; 8];
                self.read_exact(&mut pad[..padding])?;
                if pad[..padding].iter().any(|byte| *byte != 0) {
                    return Err(StorePathError::Invalid("NAR padding must be zero".into()));
                }
            }
            Ok(bytes)
        } else {
            Ok(Vec::new())
        }
    }

    fn read_string(&mut self, max_len: usize) -> Result<String, StorePathError> {
        let bytes = self.read_token_bytes(max_len)?;
        String::from_utf8(bytes)
            .map_err(|_| StorePathError::Invalid("NAR token is not valid UTF-8".into()))
    }

    fn skip_contents(&mut self, max_len: u64, hash_contents: bool) -> Result<(), StorePathError> {
        let len = self.read_u64()?;
        if len > max_len {
            return Err(StorePathError::Limit(format!(
                "NAR file contents length {len} exceeds {max_len}"
            )));
        }
        let mut remaining = len;
        let mut buffer = [0u8; 64 * 1024];
        while remaining > 0 {
            let take = remaining.min(buffer.len() as u64) as usize;
            self.read_exact(&mut buffer[..take])?;
            if hash_contents {
                if let Some(hasher) = self.root_regular_hasher.as_mut() {
                    hasher.update(&buffer[..take]);
                }
            }
            remaining -= take as u64;
        }
        let padding = (8 - (len as usize % 8)) % 8;
        if padding > 0 {
            let mut pad = [0u8; 8];
            self.read_exact(&mut pad[..padding])?;
            if pad[..padding].iter().any(|byte| *byte != 0) {
                return Err(StorePathError::Invalid("NAR padding must be zero".into()));
            }
        }
        Ok(())
    }

    fn parse_node(&mut self, depth: usize) -> Result<(), StorePathError> {
        if depth > self.limits.max_depth {
            return Err(StorePathError::Limit(format!(
                "NAR nesting depth exceeds {}",
                self.limits.max_depth
            )));
        }
        self.entries += 1;
        if self.entries > self.limits.max_entries {
            return Err(StorePathError::Limit(format!(
                "NAR entry count exceeds {}",
                self.limits.max_entries
            )));
        }
        if self.read_string(16)? != "(" {
            return Err(StorePathError::Invalid(
                "NAR node must start with `(`".into(),
            ));
        }
        if self.read_string(16)? != "type" {
            return Err(StorePathError::Invalid("NAR node missing `type`".into()));
        }
        let kind = self.read_string(32)?;
        match kind.as_str() {
            "regular" => {
                let root_regular = depth == 0 && self.capture_flat_content;
                if root_regular {
                    self.root_regular_hasher = Some(Sha256::new());
                }
                let mut saw_contents = false;
                loop {
                    let token = self.read_string(64)?;
                    match token.as_str() {
                        ")" => break,
                        "executable" => {
                            let value = self.read_string(8)?;
                            if !value.is_empty() {
                                return Err(StorePathError::Invalid(
                                    "NAR executable marker must be empty".into(),
                                ));
                            }
                        }
                        "contents" => {
                            if saw_contents {
                                return Err(StorePathError::Invalid(
                                    "NAR regular file has duplicate contents".into(),
                                ));
                            }
                            self.skip_contents(self.limits.max_file_bytes, root_regular)?;
                            saw_contents = true;
                        }
                        other => {
                            return Err(StorePathError::Invalid(format!(
                                "unexpected NAR regular file field `{other}`"
                            )))
                        }
                    }
                }
                if !saw_contents {
                    return Err(StorePathError::Invalid(
                        "NAR regular file missing contents".into(),
                    ));
                }
                if root_regular {
                    if let Some(hasher) = self.root_regular_hasher.take() {
                        let digest = hasher.finalize();
                        let mut bytes = [0u8; 32];
                        bytes.copy_from_slice(&digest);
                        self.root_regular_content_digest = Some(NixSha256::from_bytes(bytes));
                    }
                }
            }
            "symlink" => {
                if self.read_string(16)? != "target" {
                    return Err(StorePathError::Invalid("NAR symlink missing target".into()));
                }
                let target = self.read_token_bytes(self.limits.max_symlink_bytes as usize)?;
                if target.is_empty() {
                    return Err(StorePathError::Invalid(
                        "NAR symlink target must not be empty".into(),
                    ));
                }
                if target.contains(&0) {
                    return Err(StorePathError::Invalid(
                        "NAR symlink target contains NUL".into(),
                    ));
                }
                if self.read_string(16)? != ")" {
                    return Err(StorePathError::Invalid(
                        "NAR symlink missing closing paren".into(),
                    ));
                }
            }
            "directory" => loop {
                let token = self.read_string(16)?;
                if token == ")" {
                    break;
                }
                if token != "entry" {
                    return Err(StorePathError::Invalid(
                        "NAR directory entry missing `entry`".into(),
                    ));
                }
                if self.read_string(16)? != "(" {
                    return Err(StorePathError::Invalid(
                        "NAR directory entry must open a node".into(),
                    ));
                }
                if self.read_string(16)? != "name" {
                    return Err(StorePathError::Invalid(
                        "NAR directory entry missing name".into(),
                    ));
                }
                let name = self.read_token_bytes(255)?;
                validate_name_bytes(&name)?;
                if self.read_string(16)? != "node" {
                    return Err(StorePathError::Invalid(
                        "NAR directory entry missing node".into(),
                    ));
                }
                self.parse_node(depth + 1)?;
                if self.read_string(16)? != ")" {
                    return Err(StorePathError::Invalid(
                        "NAR directory entry missing closing paren".into(),
                    ));
                }
            },
            other => {
                return Err(StorePathError::Invalid(format!(
                    "unsupported NAR node type `{other}`"
                )))
            }
        }
        Ok(())
    }
}

fn validate_name_bytes(name: &[u8]) -> Result<(), StorePathError> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0)
    {
        return Err(StorePathError::Path(
            "unsafe NAR entry name (empty, dot/traversal, slash or NUL)".into(),
        ));
    }
    Ok(())
}

/// Validates a raw NAR stream from `reader` with default bounds, ensuring
/// exact EOF after the root node.
pub fn validate_nar_reader<R: Read>(reader: R) -> Result<(), StorePathError> {
    validate_nar_reader_with_limits(reader, &NarValidationLimits::default())
}

/// Validates a raw NAR stream with explicit bounds.
pub fn validate_nar_reader_with_limits<R: Read>(
    reader: R,
    limits: &NarValidationLimits,
) -> Result<(), StorePathError> {
    validate_nar_reader_internal(reader, limits, false).map(|_| ())
}

fn validate_nar_reader_internal<R: Read>(
    reader: R,
    limits: &NarValidationLimits,
    capture_flat_content: bool,
) -> Result<Option<NixSha256>, StorePathError> {
    let mut nar = NarReader::new(reader, *limits, capture_flat_content);
    if nar.read_string(64)? != "nix-archive-1" {
        return Err(StorePathError::Invalid(
            "NAR archive does not start with nix-archive-1".into(),
        ));
    }
    nar.parse_node(0)?;
    let mut trailing = [0u8; 1];
    match nar.inner.read(&mut trailing) {
        Ok(0) => Ok(nar.root_regular_content_digest),
        Ok(_) => Err(StorePathError::Invalid(
            "trailing bytes after NAR root node".into(),
        )),
        Err(error) => Err(StorePathError::Io(format!("cannot read NAR: {error}"))),
    }
}

/// Validates an in-memory NAR.
pub fn validate_nar_bytes(data: &[u8]) -> Result<(), StorePathError> {
    validate_nar_reader(data)
}

/// Validates a raw NAR file.
pub fn validate_nar_file(path: &Path) -> Result<(), StorePathError> {
    validate_nar_file_with_limits(path, &NarValidationLimits::default())
}

/// Validates a raw NAR file with explicit bounds.
pub fn validate_nar_file_with_limits(
    path: &Path,
    limits: &NarValidationLimits,
) -> Result<(), StorePathError> {
    inspect_nar_file(path, limits, false).map(|_| ())
}

/// Validates a raw NAR file and, when its root node is a regular file,
/// returns the SHA-256 of the root file's raw contents (used for Nix
/// `text:` or flat `fixed:` content-address verification).
pub fn flat_content_digest_file(
    path: &Path,
    limits: &NarValidationLimits,
) -> Result<Option<NixSha256>, StorePathError> {
    inspect_nar_file(path, limits, true)
}

fn inspect_nar_file(
    path: &Path,
    limits: &NarValidationLimits,
    capture_flat_content: bool,
) -> Result<Option<NixSha256>, StorePathError> {
    let file = File::open(path).map_err(|error| {
        StorePathError::Io(format!("cannot open NAR file {}: {error}", path.display()))
    })?;
    if limits.max_nar_bytes > 0 {
        let metadata = file
            .metadata()
            .map_err(|error| StorePathError::Io(format!("cannot stat NAR file: {error}")))?;
        if metadata.len() > limits.max_nar_bytes {
            return Err(StorePathError::Limit(format!(
                "NAR file size {} exceeds {} bytes",
                metadata.len(),
                limits.max_nar_bytes
            )));
        }
    }
    validate_nar_reader_internal(BufReader::new(file), limits, capture_flat_content)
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

    fn symlink_nar(target: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(token(b"nix-archive-1"));
        out.extend(token(b"("));
        out.extend(token(b"type"));
        out.extend(token(b"symlink"));
        out.extend(token(b"target"));
        out.extend(token(target));
        out.extend(token(b")"));
        out
    }

    #[test]
    fn valid_nar_and_executable_are_accepted() {
        validate_nar_reader(empty_dir_nar().as_slice()).unwrap();
        let mut regular = Vec::new();
        regular.extend(token(b"nix-archive-1"));
        regular.extend(token(b"("));
        regular.extend(token(b"type"));
        regular.extend(token(b"regular"));
        regular.extend(token(b"executable"));
        regular.extend(token(b""));
        regular.extend(token(b"contents"));
        regular.extend(token(b"hello"));
        regular.extend(token(b")"));
        validate_nar_reader(regular.as_slice()).unwrap();
        validate_nar_reader(symlink_nar(b"target").as_slice()).unwrap();
    }

    #[test]
    fn non_utf8_names_and_symlink_targets_are_accepted_as_byte_strings() {
        let mut nar = Vec::new();
        nar.extend(token(b"nix-archive-1"));
        nar.extend(token(b"("));
        nar.extend(token(b"type"));
        nar.extend(token(b"directory"));
        nar.extend(token(b"entry"));
        nar.extend(token(b"("));
        nar.extend(token(b"name"));
        nar.extend(token(b"caf\xe9-\xff"));
        nar.extend(token(b"node"));
        nar.extend(token(b"("));
        nar.extend(token(b"type"));
        nar.extend(token(b"regular"));
        nar.extend(token(b"contents"));
        nar.extend(token(b"x"));
        nar.extend(token(b")"));
        nar.extend(token(b")"));
        nar.extend(token(b")"));
        validate_nar_reader(nar.as_slice()).unwrap();

        validate_nar_reader(symlink_nar(b"target-\xff").as_slice()).unwrap();

        for bad in [&b"a/b"[..], &b"a\0b"[..], &b".."[..], &b"."[..]] {
            let mut invalid = Vec::new();
            invalid.extend(token(b"nix-archive-1"));
            invalid.extend(token(b"("));
            invalid.extend(token(b"type"));
            invalid.extend(token(b"directory"));
            invalid.extend(token(b"entry"));
            invalid.extend(token(b"("));
            invalid.extend(token(b"name"));
            invalid.extend(token(bad));
            invalid.extend(token(b"node"));
            invalid.extend(token(b"("));
            invalid.extend(token(b"type"));
            invalid.extend(token(b"regular"));
            invalid.extend(token(b"contents"));
            invalid.extend(token(b"x"));
            invalid.extend(token(b")"));
            invalid.extend(token(b")"));
            invalid.extend(token(b")"));
            assert!(matches!(
                validate_nar_reader(invalid.as_slice()),
                Err(StorePathError::Path(_))
            ));
        }
    }

    #[test]
    fn traversal_trailing_padding_nul_and_empty_symlink_rejected() {
        let valid = empty_dir_nar();
        let mut trailing = valid.clone();
        trailing.push(1);
        assert!(matches!(
            validate_nar_reader(trailing.as_slice()),
            Err(StorePathError::Invalid(_))
        ));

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
        assert!(matches!(
            validate_nar_reader(bad.as_slice()),
            Err(StorePathError::Path(_))
        ));

        assert!(matches!(
            validate_nar_reader(symlink_nar(b"a\0b").as_slice()),
            Err(StorePathError::Invalid(_))
        ));
        assert!(matches!(
            validate_nar_reader(symlink_nar(b"").as_slice()),
            Err(StorePathError::Invalid(_))
        ));

        let mut padding = empty_dir_nar();
        let last = padding.len() - 1;
        padding[last] = 1;
        assert!(validate_nar_reader(padding.as_slice()).is_err());
    }

    #[test]
    fn bounds_reject_deep_and_oversized_nars() {
        let limits = NarValidationLimits {
            max_entries: 0,
            ..Default::default()
        };
        assert!(matches!(
            validate_nar_reader_with_limits(empty_dir_nar().as_slice(), &limits),
            Err(StorePathError::Limit(_))
        ));
        let limits = NarValidationLimits {
            max_nar_bytes: 4,
            ..Default::default()
        };
        assert!(matches!(
            validate_nar_reader_with_limits(empty_dir_nar().as_slice(), &limits),
            Err(StorePathError::Limit(_))
        ));
    }
}
