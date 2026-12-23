//! Streaming NAR syntax validation (path traversal and malformed archive
//! rejection).
//!
//! Nix remains the final safe store importer; caches still reject malformed or
//! traversal-shaped NARs before storing/serving them.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use nod_domain::artifact::ArtifactError;
use nod_domain::errors::NodError;

const MAX_DEPTH: usize = 128;
const MAX_ENTRIES: usize = 1_000_000;
const MAX_TOKEN_BYTES: usize = 64 * 1024 * 1024;

struct NarReader<R: Read> {
    inner: R,
    entries: usize,
}

impl<R: Read> NarReader<R> {
    fn new(inner: R) -> Self {
        Self { inner, entries: 0 }
    }

    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), NodError> {
        self.inner.read_exact(out).map_err(|error| {
            NodError::artifact(
                "cache.invalid_nar",
                format!("truncated or malformed NAR: {error}"),
            )
        })
    }

    fn read_u64(&mut self) -> Result<u64, NodError> {
        let mut bytes = [0u8; 8];
        self.read_exact(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn read_token_bytes(&mut self, max_len: usize) -> Result<Vec<u8>, NodError> {
        let len = self.read_u64()?;
        if len > max_len as u64 {
            return Err(NodError::artifact(
                "artifact.limit",
                format!("NAR token length {len} exceeds {max_len}"),
            ));
        }
        let mut bytes = vec![0u8; len as usize];
        self.read_exact(&mut bytes)?;
        let padding = (8 - (len as usize % 8)) % 8;
        if padding > 0 {
            let mut pad = [0u8; 8];
            self.read_exact(&mut pad[..padding])?;
            if pad[..padding].iter().any(|byte| *byte != 0) {
                return Err(NodError::artifact(
                    "cache.invalid_nar",
                    "NAR padding must be zero",
                ));
            }
        }
        Ok(bytes)
    }

    fn read_string(&mut self, max_len: usize) -> Result<String, NodError> {
        let bytes = self.read_token_bytes(max_len)?;
        String::from_utf8(bytes)
            .map_err(|_| NodError::artifact("cache.invalid_nar", "NAR token is not valid UTF-8"))
    }

    fn skip_contents(&mut self, max_len: usize) -> Result<(), NodError> {
        let len = self.read_u64()?;
        if len > max_len as u64 {
            return Err(NodError::artifact(
                "artifact.limit",
                format!("NAR file contents length {len} exceeds {max_len}"),
            ));
        }
        let mut remaining = len;
        let mut buffer = [0u8; 64 * 1024];
        while remaining > 0 {
            let take = remaining.min(buffer.len() as u64) as usize;
            self.read_exact(&mut buffer[..take])?;
            remaining -= take as u64;
        }
        let padding = (8 - (len as usize % 8)) % 8;
        if padding > 0 {
            let mut pad = [0u8; 8];
            self.read_exact(&mut pad[..padding])?;
            if pad[..padding].iter().any(|byte| *byte != 0) {
                return Err(NodError::artifact(
                    "cache.invalid_nar",
                    "NAR padding must be zero",
                ));
            }
        }
        Ok(())
    }

    fn parse_node(&mut self, depth: usize) -> Result<(), NodError> {
        if depth > MAX_DEPTH {
            return Err(NodError::artifact(
                "artifact.limit",
                "NAR nesting depth exceeds 128",
            ));
        }
        self.entries += 1;
        if self.entries > MAX_ENTRIES {
            return Err(NodError::artifact(
                "artifact.limit",
                "NAR entry count exceeds 1,000,000",
            ));
        }
        if self.read_string(16)? != "(" {
            return Err(NodError::artifact(
                "cache.invalid_nar",
                "NAR node must start with `(`",
            ));
        }
        if self.read_string(16)? != "type" {
            return Err(NodError::artifact(
                "cache.invalid_nar",
                "NAR node missing `type`",
            ));
        }
        let kind = self.read_string(32)?;
        match kind.as_str() {
            "regular" => {
                let mut saw_contents = false;
                loop {
                    let token = self.read_string(64)?;
                    match token.as_str() {
                        ")" => break,
                        "executable" => {
                            let value = self.read_string(8)?;
                            if !value.is_empty() {
                                return Err(NodError::artifact(
                                    "cache.invalid_nar",
                                    "NAR executable marker must be empty",
                                ));
                            }
                        }
                        "contents" => {
                            if saw_contents {
                                return Err(NodError::artifact(
                                    "cache.invalid_nar",
                                    "NAR regular file has duplicate contents",
                                ));
                            }
                            self.skip_contents(MAX_TOKEN_BYTES)?;
                            saw_contents = true;
                        }
                        other => {
                            return Err(NodError::artifact(
                                "cache.invalid_nar",
                                format!("unexpected NAR regular file field `{other}`"),
                            ))
                        }
                    }
                }
                if !saw_contents {
                    return Err(NodError::artifact(
                        "cache.invalid_nar",
                        "NAR regular file missing contents",
                    ));
                }
            }
            "symlink" => {
                if self.read_string(16)? != "target" {
                    return Err(NodError::artifact(
                        "cache.invalid_nar",
                        "NAR symlink missing target",
                    ));
                }
                let target = self.read_token_bytes(4096)?;
                if target.contains(&0) {
                    return Err(NodError::artifact(
                        "cache.invalid_nar",
                        "NAR symlink target contains NUL",
                    ));
                }
                if self.read_string(16)? != ")" {
                    return Err(NodError::artifact(
                        "cache.invalid_nar",
                        "NAR symlink missing closing paren",
                    ));
                }
            }
            "directory" => loop {
                let token = self.read_string(16)?;
                if token == ")" {
                    break;
                }
                if token != "entry" {
                    return Err(NodError::artifact(
                        "cache.invalid_nar",
                        "NAR directory entry missing `entry`",
                    ));
                }
                if self.read_string(16)? != "(" {
                    return Err(NodError::artifact(
                        "cache.invalid_nar",
                        "NAR directory entry must open a node",
                    ));
                }
                if self.read_string(16)? != "name" {
                    return Err(NodError::artifact(
                        "cache.invalid_nar",
                        "NAR directory entry missing name",
                    ));
                }
                let name = self.read_string(255)?;
                validate_name(&name)?;
                if self.read_string(16)? != "node" {
                    return Err(NodError::artifact(
                        "cache.invalid_nar",
                        "NAR directory entry missing node",
                    ));
                }
                self.parse_node(depth + 1)?;
                if self.read_string(16)? != ")" {
                    return Err(ArtifactError::InvalidInput(
                        "NAR directory entry missing closing paren".into(),
                    )
                    .into());
                }
            },
            other => {
                return Err(NodError::artifact(
                    "cache.invalid_nar",
                    format!("unsupported NAR node type `{other}`"),
                ))
            }
        }
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<(), NodError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(char::is_control)
    {
        return Err(ArtifactError::PathTraversal(format!("unsafe NAR entry name `{name}`")).into());
    }
    Ok(())
}

/// Validates a raw NAR stream from `reader`, ensuring exact EOF after the root
/// node.
pub fn validate_nar_reader<R: Read>(reader: R) -> Result<(), NodError> {
    let mut nar = NarReader::new(reader);
    if nar.read_string(64)? != "nix-archive-1" {
        return Err(NodError::artifact(
            "cache.invalid_nar",
            "NAR archive does not start with nix-archive-1",
        ));
    }
    nar.parse_node(0)?;
    let mut trailing = [0u8; 1];
    match nar.inner.read(&mut trailing) {
        Ok(0) => Ok(()),
        Ok(_) => Err(NodError::artifact(
            "cache.invalid_nar",
            "trailing bytes after NAR root node",
        )),
        Err(error) => Err(NodError::artifact(
            "cache.io",
            format!("cannot read NAR: {error}"),
        )),
    }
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
