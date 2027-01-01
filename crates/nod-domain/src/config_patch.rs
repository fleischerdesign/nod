//! Verified patch-path grammar (CFG-4c E5).
//!
//! A patch is a UTF-8 `git diff`-style unified diff limited to modifications
//! of tracked regular files. Pure parsing validates syntax, allowed file
//! operations, reserved paths and added-line secret scanning; filesystem and
//! Git tracking checks live behind the intent repository port.

use std::collections::BTreeSet;

use crate::config_layer::RedactionRules;
use crate::errors::NodError;

/// Maximum accepted patch size in bytes (1 MiB).
pub const MAX_PATCH_BYTES: usize = 1024 * 1024;
/// Maximum accepted modified files per patch.
pub const MAX_PATCH_FILES: usize = 64;

/// Validated patch metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchPlan {
    /// Modified repository-relative paths, sorted and unique.
    pub files: Vec<String>,
    /// SHA-256 hex digest of the exact input patch bytes.
    pub patch_digest: String,
}

fn invalid(detail: impl Into<String>) -> NodError {
    NodError::config_layer("config.patch_invalid", detail)
}

fn refused(detail: impl Into<String>) -> NodError {
    NodError::config_layer("config.patch_path_refused", detail)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn trim_line_ending(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n'])
}

fn decode_c_quoted(rest: &str) -> Result<(String, &str), NodError> {
    // rest starts with `"`.
    let mut bytes: Vec<u8> = Vec::new();
    let chars: Vec<char> = rest.chars().collect();
    let mut index = 1usize;
    let mut closed = false;
    while index < chars.len() {
        let ch = chars[index];
        index += 1;
        if ch == '"' {
            closed = true;
            break;
        }
        if ch == '\\' {
            if index >= chars.len() {
                return Err(invalid("unterminated quoted path escape"));
            }
            let escaped = chars[index];
            index += 1;
            match escaped {
                'n' => bytes.push(b'\n'),
                'r' => bytes.push(b'\r'),
                't' => bytes.push(b'\t'),
                'a' => bytes.push(0x07),
                'b' => bytes.push(0x08),
                'f' => bytes.push(0x0c),
                'v' => bytes.push(0x0b),
                '\\' => bytes.push(b'\\'),
                '"' => bytes.push(b'"'),
                '0'..='7' => {
                    let mut value = escaped.to_digit(8).unwrap_or(0);
                    for _ in 0..2 {
                        if index < chars.len() {
                            if let Some(digit) = chars[index].to_digit(8) {
                                value = value * 8 + digit;
                                index += 1;
                            } else {
                                break;
                            }
                        }
                    }
                    if value > 255 {
                        return Err(invalid("octal path escape out of range"));
                    }
                    bytes.push(value as u8);
                }
                other => {
                    let mut buffer = [0u8; 4];
                    bytes.extend_from_slice(other.encode_utf8(&mut buffer).as_bytes());
                }
            }
        } else {
            let mut buffer = [0u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
        }
    }
    if !closed {
        return Err(invalid("unterminated quoted path"));
    }
    let decoded =
        String::from_utf8(bytes).map_err(|_| invalid("quoted path is not valid UTF-8"))?;
    let consumed: usize = chars[..index].iter().map(|ch| ch.len_utf8()).sum();
    let trailing = &rest[consumed..];
    Ok((decoded, trailing))
}

fn validate_relative_path(path: &str) -> Result<String, NodError> {
    if path.is_empty() {
        return Err(refused("patch path is empty"));
    }
    if path.contains('\0') {
        return Err(refused("patch path contains NUL"));
    }
    if path.starts_with('/') {
        return Err(refused(format!("patch path `{path}` is absolute")));
    }
    let mut normalized = Vec::new();
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(refused(format!(
                "patch path `{path}` has an unsafe path segment"
            )));
        }
        normalized.push(segment);
    }
    let path = normalized.join("/");
    let first = path.split('/').next().unwrap_or("");
    if path == "nod" || path.starts_with("nod/") {
        return Err(refused(format!("patch path `{path}` is under nod/")));
    }
    if path == ".nod.toml" {
        return Err(refused("patch may not modify .nod.toml"));
    }
    if path == "flake.lock" {
        return Err(refused("patch may not modify flake.lock"));
    }
    if first.starts_with(".git") {
        return Err(refused(format!("patch path `{path}` is under .git*")));
    }
    Ok(path)
}

fn parse_diff_path(
    rest: &str,
    expected_prefix: &str,
    display_side: &str,
) -> Result<String, NodError> {
    let trimmed = trim_line_ending(rest);
    if trimmed == "/dev/null" {
        return Err(refused(format!(
            "patch {display_side} side is /dev/null (create/delete refused)"
        )));
    }
    let raw = if let Some(stripped) = trimmed.strip_prefix('"') {
        let quoted = format!("\"{stripped}");
        let (decoded, trailing) = decode_c_quoted(&quoted)?;
        if !trailing.is_empty() && !trailing.starts_with('\t') {
            return Err(invalid("unexpected text after quoted patch path"));
        }
        decoded
    } else {
        trimmed
            .split_once('\t')
            .map(|(path, _)| path.to_string())
            .unwrap_or_else(|| trimmed.to_string())
    };
    let Some(path) = raw.strip_prefix(expected_prefix) else {
        return Err(invalid(format!(
            "patch path `{raw}` does not use the expected `{expected_prefix}` prefix"
        )));
    };
    validate_relative_path(path)
}

fn validate_hunk_header(line: &str) -> Result<(), NodError> {
    let header = trim_line_ending(line);
    if !header.starts_with("@@ ") {
        return Err(invalid("malformed hunk header"));
    }
    let tokens: Vec<&str> = header.split(' ').collect();
    if tokens.len() < 4 || tokens[0] != "@@" || tokens[3] != "@@" {
        return Err(invalid("malformed hunk header"));
    }
    for (token, sign) in [(tokens[1], '-'), (tokens[2], '+')] {
        let Some(body) = token.strip_prefix(sign) else {
            return Err(invalid("malformed hunk range"));
        };
        let (start, count) = match body.split_once(',') {
            Some((start, count)) => (start, Some(count)),
            None => (body, None),
        };
        if start.is_empty() || !start.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid("malformed hunk range start"));
        }
        if let Some(count) = count {
            if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(invalid("malformed hunk range count"));
            }
        }
    }
    Ok(())
}

fn contains_secret(rules: &RedactionRules, added_line: &str) -> bool {
    let content = added_line
        .strip_prefix('+')
        .unwrap_or(added_line)
        .trim_end_matches(['\r', '\n']);
    if content.trim().is_empty() {
        return false;
    }
    rules.string_looks_secret(content) || rules.redact_text(content).1
}

/// Parses and validates a verified patch input (E5).
pub fn parse_patch(bytes: &[u8], rules: &RedactionRules) -> Result<PatchPlan, NodError> {
    if bytes.len() > MAX_PATCH_BYTES {
        return Err(invalid(format!(
            "patch exceeds the {MAX_PATCH_BYTES}-byte limit"
        )));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("patch is not valid UTF-8"))?;
    if text.is_empty() {
        return Err(invalid("patch is empty"));
    }
    if text.contains('\0') {
        return Err(invalid("patch contains NUL bytes"));
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut blocks: Vec<Vec<&str>> = Vec::new();
    let mut current: Option<Vec<&str>> = None;
    for line in &lines {
        let header = trim_line_ending(line);
        if header.starts_with("diff --git ") {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
            current = Some(vec![*line]);
        } else if current.is_some() {
            if let Some(block) = current.as_mut() {
                block.push(*line);
            }
        } else if !header.trim().is_empty() {
            return Err(invalid("patch content before first diff --git header"));
        }
    }
    if let Some(block) = current.take() {
        blocks.push(block);
    }
    if blocks.is_empty() {
        return Err(invalid("patch contains no file diffs"));
    }
    if blocks.len() > MAX_PATCH_FILES {
        return Err(invalid(format!(
            "patch exceeds the {MAX_PATCH_FILES}-file limit"
        )));
    }
    let mut files: BTreeSet<String> = BTreeSet::new();
    for block in blocks {
        let mut saw_old = false;
        let mut saw_new = false;
        let mut old_path: Option<String> = None;
        let mut new_path: Option<String> = None;
        let mut hunks = 0usize;
        let mut in_hunk = false;
        for (index, line) in block.iter().enumerate() {
            if index == 0 {
                continue; // diff --git header
            }
            let header = trim_line_ending(line);
            if in_hunk {
                if header.starts_with("@@") {
                    validate_hunk_header(header)?;
                    hunks += 1;
                } else if header.starts_with('+') {
                    if contains_secret(rules, line) {
                        return Err(NodError::config_layer(
                            "config.secret_value_refused",
                            "patch adds a secret-like value",
                        ));
                    }
                } else if header.starts_with('-')
                    || header.starts_with(' ')
                    || header.starts_with('\\')
                {
                    // Removed/context/no-newline lines are allowed.
                } else if header.is_empty() {
                    return Err(invalid("unexpected empty line in hunk"));
                } else {
                    return Err(invalid("unexpected line in patch hunk"));
                }
                continue;
            }
            if header.starts_with("@@") {
                validate_hunk_header(header)?;
                hunks += 1;
                in_hunk = true;
            } else if header.starts_with("new file mode ")
                || header.starts_with("deleted file mode ")
                || header.starts_with("rename from ")
                || header.starts_with("rename to ")
                || header.starts_with("copy from ")
                || header.starts_with("copy to ")
                || header.starts_with("old mode ")
                || header.starts_with("new mode ")
                || header.starts_with("GIT binary patch")
                || header.starts_with("Binary files ")
                || header.starts_with("Subproject commit ")
                || header.starts_with("dissimilarity index ")
            {
                return Err(refused(
                    "patch may only modify regular files (create/delete/rename/copy/mode/binary/submodule refused)",
                ));
            } else if header.starts_with("similarity index ") {
                // allowed metadata line; rename/copy lines are refused below
            } else if let Some(rest) = header.strip_prefix("index ") {
                let fields: Vec<&str> = rest.split_whitespace().collect();
                if fields.len() >= 2 {
                    let mode = fields[1];
                    if mode != "100644" && mode != "100755" {
                        return Err(refused(format!(
                            "patch index mode `{mode}` is not a regular file mode"
                        )));
                    }
                }
            } else if let Some(rest) = header.strip_prefix("--- ") {
                if saw_old {
                    return Err(invalid("duplicate --- path header"));
                }
                old_path = Some(parse_diff_path(rest, "a/", "old")?);
                saw_old = true;
            } else if let Some(rest) = header.strip_prefix("+++ ") {
                if saw_new {
                    return Err(invalid("duplicate +++ path header"));
                }
                new_path = Some(parse_diff_path(rest, "b/", "new")?);
                saw_new = true;
            } else if header.is_empty() {
                return Err(invalid("unexpected empty line in patch header"));
            } else {
                return Err(invalid(format!(
                    "unexpected patch header line `{}`",
                    header.chars().take(40).collect::<String>()
                )));
            }
        }
        if !saw_old || !saw_new {
            return Err(invalid("file diff is missing ---/+++ headers"));
        }
        if old_path != new_path {
            return Err(refused("patch may not rename or copy files"));
        }
        if hunks == 0 {
            return Err(invalid("file diff has no hunks"));
        }
        let Some(path) = old_path else {
            return Err(invalid("file diff has no path"));
        };
        validate_relative_path(&path)?;
        if !files.insert(path.clone()) {
            return Err(invalid(format!("duplicate patch path `{path}`")));
        }
    }
    Ok(PatchPlan {
        files: files.into_iter().collect(),
        patch_digest: sha256_hex(bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> RedactionRules {
        RedactionRules::default()
    }

    fn patch(path: &str, old: &str, new: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nindex 1111111..2222222 100644\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-{old}\n+{new}\n"
        )
    }

    #[test]
    fn parses_modification_patch_and_digest_is_exact() {
        let body = patch("flake.nix", "old line", "new line");
        let plan = parse_patch(body.as_bytes(), &rules()).unwrap();
        assert_eq!(plan.files, vec!["flake.nix".to_string()]);
        assert_eq!(plan.patch_digest.len(), 64);
        let again = parse_patch(body.as_bytes(), &rules()).unwrap();
        assert_eq!(plan, again);
        // Any byte difference changes the digest even if parse still valid.
        let mut changed = body.clone();
        changed.push_str("diff --git a/other.nix b/other.nix\nindex 1..2 100644\n--- a/other.nix\n+++ b/other.nix\n@@ -1 +1 @@\n-a\n+b\n");
        assert_ne!(
            parse_patch(changed.as_bytes(), &rules())
                .unwrap()
                .patch_digest,
            plan.patch_digest
        );
    }

    #[test]
    fn accepts_crlf_content_lines_and_odd_quoted_paths() {
        // Quoted path with a tab/space (git quotePath form).
        let body = "diff --git \"a/sp ace\\tfile\" \"b/sp ace\\tfile\"\nindex 1..2 100644\n--- \"a/sp ace\\tfile\"\n+++ \"b/sp ace\\tfile\"\n@@ -1 +1 @@\n-old\r\n+new\r\n";
        let plan = parse_patch(body.as_bytes(), &rules()).unwrap();
        assert_eq!(plan.files, vec!["sp ace\tfile".to_string()]);

        // UTF-8 filename quoted with octal escapes.
        let body = "diff --git \"a/caf\\303\\251\" \"b/caf\\303\\251\"\n--- \"a/caf\\303\\251\"\n+++ \"b/caf\\303\\251\"\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(
            parse_patch(body.as_bytes(), &rules()).unwrap().files,
            vec!["café".to_string()]
        );
    }

    #[test]
    fn rejects_malformed_input_as_patch_invalid() {
        let cases: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"not a patch\n".to_vec(),
            vec![0xff, 0xfe],
            b"diff --git a/a b/a\n--- a/a\n+++ b/a\n".to_vec(),
            b"diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ bad @@\n-a\n+b\n".to_vec(),
            b"diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n?bad\n".to_vec(),
            b"diff --git a/a b/a\nindex 1..2 100644\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-a\n+b\ntrailing\n".to_vec(),
        ];
        for case in cases {
            let error = parse_patch(&case, &rules()).unwrap_err();
            assert_eq!(
                match error {
                    NodError::ConfigLayer { code, .. } => code,
                    other => panic!("unexpected error: {other:?}"),
                },
                "config.patch_invalid"
            );
        }
        // >1 MiB
        let huge = format!(
            "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-a\n+{}",
            "x".repeat(MAX_PATCH_BYTES)
        );
        assert!(matches!(
            parse_patch(huge.as_bytes(), &rules()).unwrap_err(),
            NodError::ConfigLayer { ref code, .. } if code == "config.patch_invalid"
        ));
        // >64 files
        let mut many =
            String::from("diff --git a/a0 b/a0\n--- a/a0\n+++ b/a0\n@@ -1 +1 @@\n-a\n+b\n");
        for index in 1..=MAX_PATCH_FILES {
            many.push_str(&format!(
                "diff --git a/a{index} b/a{index}\n--- a/a{index}\n+++ b/a{index}\n@@ -1 +1 @@\n-a\n+b\n"
            ));
        }
        assert!(parse_patch(many.as_bytes(), &rules()).is_err());
    }

    #[test]
    fn refuses_non_modifications_and_reserved_paths() {
        let cases = [
            // new file
            "diff --git a/a b/a\nnew file mode 100644\nindex 0..1\n--- /dev/null\n+++ b/a\n@@ -0,0 +1 @@\n+x\n",
            // deleted file
            "diff --git a/a b/a\ndeleted file mode 100644\nindex 1..0\n--- a/a\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n",
            // rename
            "diff --git a/a b/b\nsimilarity index 100%\nrename from a\nrename to b\n",
            // copy
            "diff --git a/a b/b\nsimilarity index 100%\ncopy from a\ncopy to b\n",
            // mode change
            "diff --git a/a b/a\nold mode 100644\nnew mode 100755\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-a\n+b\n",
            // binary
            "diff --git a/a b/a\nindex 1..2 100644\nGIT binary patch\nliteral 1\nAabc\n",
            "diff --git a/a b/a\nindex 1..2 100644\nBinary files a/a and b/a differ\n",
            // submodule
            "diff --git a/sub b/sub\nindex 1111111..2222222 160000\n--- a/sub\n+++ b/sub\n@@ -1 +1 @@\n-Subproject commit 1111111\n+Subproject commit 2222222\n",
            // reserved paths
            "diff --git a/nod/loader.nix b/nod/loader.nix\n--- a/nod/loader.nix\n+++ b/nod/loader.nix\n@@ -1 +1 @@\n-a\n+b\n",
            "diff --git a/.nod.toml b/.nod.toml\n--- a/.nod.toml\n+++ b/.nod.toml\n@@ -1 +1 @@\n-a\n+b\n",
            "diff --git a/flake.lock b/flake.lock\n--- a/flake.lock\n+++ b/flake.lock\n@@ -1 +1 @@\n-a\n+b\n",
            "diff --git a/.git/config b/.git/config\n--- a/.git/config\n+++ b/.git/config\n@@ -1 +1 @@\n-a\n+b\n",
            // absolute / traversal
            "diff --git a/../x b/../x\n--- a/../x\n+++ b/../x\n@@ -1 +1 @@\n-a\n+b\n",
        ];
        for body in cases {
            let error = parse_patch(body.as_bytes(), &rules()).unwrap_err();
            assert_eq!(
                match error {
                    NodError::ConfigLayer { code, .. } => code,
                    other => panic!("unexpected error: {other:?}"),
                },
                "config.patch_path_refused",
                "case: {body}"
            );
        }
    }

    #[test]
    fn secret_added_lines_are_refused_but_removed_lines_are_allowed() {
        let added = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+token = \"ghp_abcdefghijklmnopqrstuvwxyz0123456789\"\n";
        let error = parse_patch(added.as_bytes(), &rules()).unwrap_err();
        assert_eq!(
            match error {
                NodError::ConfigLayer { code, .. } => code,
                other => panic!("unexpected: {other:?}"),
            },
            "config.secret_value_refused"
        );
        let removed = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-token = \"ghp_abcdefghijklmnopqrstuvwxyz0123456789\"\n+ok\n";
        assert!(parse_patch(removed.as_bytes(), &rules()).is_ok());
    }

    #[test]
    fn refuses_duplicate_paths_and_bad_prefix() {
        let duplicate = format!("{}{}", patch("a.nix", "a", "b"), patch("a.nix", "c", "d"));
        assert!(matches!(
            parse_patch(duplicate.as_bytes(), &rules()).unwrap_err(),
            NodError::ConfigLayer { ref code, .. } if code == "config.patch_invalid"
        ));
        let bad_prefix = "diff --git a/a b/a\n--- x/a\n+++ b/a\n@@ -1 +1 @@\n-a\n+b\n";
        assert!(matches!(
            parse_patch(bad_prefix.as_bytes(), &rules()).unwrap_err(),
            NodError::ConfigLayer { ref code, .. } if code == "config.patch_invalid"
        ));
    }
}
