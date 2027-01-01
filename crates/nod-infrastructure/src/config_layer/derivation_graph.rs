//! Local-store ATerm `Derive(...)` parser and bounded derivation graph
//! reader (CFG-4c E9).
//!
//! Parsing the store `.drv` text directly avoids version-dependent
//! `nix derivation show` JSON. Derivation env values are parsed only for
//! in-memory comparison and are never copied into reports by the domain
//! diff.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use nod_domain::config_drv_diff::{
    DerivationGraph, DerivationGraphBounds, DerivationInput, DerivationNode, DerivationOutput,
};
use nod_domain::config_layer::reason;
use nod_domain::errors::NodError;
use nod_domain::ports::derivation_graph::DerivationGraphPort;

/// Default store root.
pub const DEFAULT_STORE_ROOT: &str = "/nix/store";

/// Parsed derivation payload (name derived from env/store path).
struct ParsedDerivation {
    env_name: Option<String>,
    outputs: Vec<DerivationOutput>,
    input_drvs: Vec<DerivationInput>,
    input_srcs: Vec<String>,
    system: String,
    builder: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn error(&self, message: &str) -> String {
        format!("{message} at byte {}", self.pos)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        match self.peek() {
            Some(found) if found == byte => {
                self.pos += 1;
                Ok(())
            }
            Some(found) => Err(self.error(&format!(
                "expected `{}`, found `{}`",
                byte as char, found as char
            ))),
            None => Err(self.error(&format!("expected `{}`, found end", byte as char))),
        }
    }

    fn expect_word(&mut self, word: &[u8]) -> Result<(), String> {
        if self.bytes.get(self.pos..self.pos + word.len()) == Some(word) {
            self.pos += word.len();
            Ok(())
        } else {
            Err(self.error("expected `Derive(`"))
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err(self.error("unterminated string"));
            };
            self.pos += 1;
            match byte {
                b'"' => break,
                b'\\' => {
                    let Some(escaped) = self.peek() else {
                        return Err(self.error("unterminated escape"));
                    };
                    self.pos += 1;
                    match escaped {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'\\' => out.push(b'\\'),
                        b'"' => out.push(b'"'),
                        other => {
                            return Err(self.error(&format!(
                                "unsupported string escape `\\{}`",
                                other as char
                            )))
                        }
                    }
                }
                other => out.push(other),
            }
        }
        String::from_utf8(out).map_err(|_| self.error("derivation string is not valid UTF-8"))
    }

    fn parse_list<T>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<T, String>,
    ) -> Result<Vec<T>, String> {
        self.expect(b'[')?;
        let mut values = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(values);
        }
        loop {
            values.push(item(self)?);
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(values);
                }
                Some(other) => {
                    return Err(
                        self.error(&format!("expected `,` or `]`, found `{}`", other as char))
                    )
                }
                None => return Err(self.error("unterminated list")),
            }
        }
    }

    fn parse_string_list(&mut self) -> Result<Vec<String>, String> {
        self.parse_list(|parser| parser.parse_string())
    }

    fn parse_output(&mut self) -> Result<DerivationOutput, String> {
        self.expect(b'(')?;
        let name = self.parse_string()?;
        self.expect(b',')?;
        let path = self.parse_string()?;
        self.expect(b',')?;
        let hash_algo = self.parse_string()?;
        self.expect(b',')?;
        let hash = self.parse_string()?;
        self.expect(b')')?;
        Ok(DerivationOutput {
            name,
            path,
            hash_algo,
            hash,
        })
    }

    fn parse_input(&mut self) -> Result<DerivationInput, String> {
        self.expect(b'(')?;
        let drv_path = self.parse_string()?;
        self.expect(b',')?;
        let outputs = self.parse_string_list()?;
        self.expect(b')')?;
        Ok(DerivationInput { drv_path, outputs })
    }

    fn parse_env_pair(&mut self) -> Result<(String, String), String> {
        self.expect(b'(')?;
        let key = self.parse_string()?;
        self.expect(b',')?;
        let value = self.parse_string()?;
        self.expect(b')')?;
        Ok((key, value))
    }

    fn parse_derive(&mut self) -> Result<ParsedDerivation, String> {
        self.expect_word(b"Derive(")?;
        let outputs = self.parse_list(|parser| parser.parse_output())?;
        self.expect(b',')?;
        let input_drvs = self.parse_list(|parser| parser.parse_input())?;
        self.expect(b',')?;
        let input_srcs = self.parse_string_list()?;
        self.expect(b',')?;
        let system = self.parse_string()?;
        self.expect(b',')?;
        let builder = self.parse_string()?;
        self.expect(b',')?;
        let args = self.parse_string_list()?;
        self.expect(b',')?;
        let env_pairs = self.parse_list(|parser| parser.parse_env_pair())?;
        self.expect(b')')?;
        let mut env = BTreeMap::new();
        for (key, value) in env_pairs {
            env.insert(key, value);
        }
        while let Some(byte) = self.peek() {
            if byte.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                return Err(self.error("unexpected trailing data"));
            }
        }
        Ok(ParsedDerivation {
            env_name: env.get("name").cloned(),
            outputs,
            input_drvs,
            input_srcs,
            system,
            builder,
            args,
            env,
        })
    }
}

/// Extracts a derivation name from `env["name"]` or the store path.
fn derivation_name(env_name: Option<String>, drv_path: &str) -> String {
    if let Some(name) = env_name {
        if !name.is_empty() {
            return name;
        }
    }
    let base = Path::new(drv_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(drv_path);
    let stem = base.strip_suffix(".drv").unwrap_or(base);
    if let Some((hash, rest)) = stem.split_once('-') {
        if hash.len() == 32 {
            return rest.to_string();
        }
    }
    stem.to_string()
}

/// Parses one ATerm `Derive(...)` file body into a domain derivation node.
///
/// Returns a human-readable parser error (never Nix syntax secret text) on
/// malformed input; the caller maps it to `derivation_unavailable`.
pub fn parse_drv_aterm(drv_path: &str, bytes: &[u8]) -> Result<DerivationNode, String> {
    let parsed = Parser::new(bytes).parse_derive()?;
    let name = derivation_name(parsed.env_name, drv_path);
    Ok(DerivationNode {
        drv_path: drv_path.to_string(),
        name,
        outputs: parsed.outputs,
        input_drvs: parsed.input_drvs,
        input_srcs: parsed.input_srcs,
        system: parsed.system,
        builder: parsed.builder,
        args: parsed.args,
        env: parsed.env,
    })
}

/// Local-store derivation graph reader.
#[derive(Debug, Clone)]
pub struct AtermDerivationGraph {
    store_root: PathBuf,
}

impl Default for AtermDerivationGraph {
    fn default() -> Self {
        Self::new()
    }
}

impl AtermDerivationGraph {
    /// Builds the reader for the system store (`/nix/store`).
    pub fn new() -> Self {
        Self {
            store_root: PathBuf::from(DEFAULT_STORE_ROOT),
        }
    }

    /// Builds the reader rooted at a custom store directory (tests).
    pub fn with_store_root(store_root: impl Into<PathBuf>) -> Self {
        Self {
            store_root: store_root.into(),
        }
    }

    fn unavailable(detail: impl Into<String>) -> NodError {
        NodError::config_layer("config.derivation_unavailable", detail)
    }

    fn validate_path(&self, path: &str) -> Result<(), NodError> {
        let candidate = Path::new(path);
        if !candidate.starts_with(&self.store_root) || !path.ends_with(".drv") {
            return Err(Self::unavailable(
                "derivation path is outside the local store",
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl DerivationGraphPort for AtermDerivationGraph {
    async fn read(
        &self,
        drv_paths: &[String],
        bounds: &DerivationGraphBounds,
    ) -> Result<DerivationGraph, NodError> {
        let started = Instant::now();
        let budget = Duration::from_secs(bounds.timeout_secs.max(1));
        let max_derivations = bounds.max_derivations.max(1);
        let max_bytes = bounds.max_drv_bytes;
        let mut nodes: BTreeMap<String, DerivationNode> = BTreeMap::new();
        let mut pending: Vec<String> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for path in drv_paths {
            self.validate_path(path)?;
            if seen.insert(path.clone()) {
                pending.push(path.clone());
            }
        }
        // Deterministic traversal order.
        pending.sort_by(|left, right| right.cmp(left));
        let mut truncated = false;
        let mut truncated_reason: Option<String> = None;
        while let Some(path) = pending.pop() {
            if nodes.len() >= max_derivations {
                truncated = true;
                truncated_reason = Some(reason::DERIVATION_DIFF_BOUND_EXCEEDED.to_string());
                break;
            }
            if started.elapsed() >= budget {
                truncated = true;
                truncated_reason = Some(reason::DERIVATION_DIFF_BOUND_EXCEEDED.to_string());
                break;
            }
            self.validate_path(&path)?;
            let metadata = std::fs::metadata(&path)
                .map_err(|_| Self::unavailable("cannot read derivation file from local store"))?;
            if !metadata.is_file() {
                return Err(Self::unavailable(
                    "derivation path is not a regular store file",
                ));
            }
            if metadata.len() > max_bytes as u64 {
                truncated = true;
                truncated_reason = Some(reason::DERIVATION_DIFF_BOUND_EXCEEDED.to_string());
                break;
            }
            let bytes = std::fs::read(&path)
                .map_err(|_| Self::unavailable("cannot read derivation file from local store"))?;
            if bytes.len() > max_bytes {
                truncated = true;
                truncated_reason = Some(reason::DERIVATION_DIFF_BOUND_EXCEEDED.to_string());
                break;
            }
            let node = parse_drv_aterm(&path, &bytes).map_err(|_| {
                Self::unavailable("derivation file is not valid ATerm `Derive(...)`")
            })?;
            for input in &node.input_drvs {
                if seen.insert(input.drv_path.clone()) {
                    pending.push(input.drv_path.clone());
                }
            }
            nodes.insert(path, node);
            pending.sort_by(|left, right| right.cmp(left));
        }
        Ok(DerivationGraph {
            nodes,
            truncated,
            truncated_reason,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE: &str = concat!(
        r#"Derive([("out","/nix/store/out-path","","")],[("/nix/store/dep.drv",["out"])],"#,
        r#"["/nix/store/src-file"],"x86_64-linux","/bin/sh",["-c","echo \"quoted\"\ntouch $out"],"#,
        r#"[("builder","/bin/sh"),("name","demo"),("out","/nix/store/out-path"),("summary","{\"a\":\"b\"}")])"#
    );

    #[test]
    fn parses_golden_aterm_with_escapes() {
        let node = parse_drv_aterm("/nix/store/demo.drv", SIMPLE.as_bytes()).unwrap();
        assert_eq!(node.name, "demo");
        assert_eq!(node.drv_path, "/nix/store/demo.drv");
        assert_eq!(node.outputs.len(), 1);
        assert_eq!(node.outputs[0].path, "/nix/store/out-path");
        assert_eq!(node.input_drvs.len(), 1);
        assert_eq!(node.input_drvs[0].drv_path, "/nix/store/dep.drv");
        assert_eq!(node.input_drvs[0].outputs, vec!["out".to_string()]);
        assert_eq!(node.input_srcs, vec!["/nix/store/src-file".to_string()]);
        assert_eq!(node.system, "x86_64-linux");
        assert_eq!(node.builder, "/bin/sh");
        assert_eq!(node.args[1], "echo \"quoted\"\ntouch $out");
        assert_eq!(node.env.get("name").map(String::as_str), Some("demo"));
        assert_eq!(
            node.env.get("summary").map(String::as_str),
            Some(r#"{"a":"b"}"#)
        );
    }

    #[test]
    fn name_falls_back_to_store_path() {
        let bytes = br#"Derive([("out","/nix/store/x-out","","")],[],[],"x86_64-linux","/bin/sh",[],[("a","b")])"#;
        let node = parse_drv_aterm(
            "/nix/store/00000000000000000000000000000000-fallback-name.drv",
            bytes,
        )
        .unwrap();
        assert_eq!(node.name, "fallback-name");
    }

    #[test]
    fn rejects_malformed_aterm() {
        let valid = r#"Derive([("out","/p","","")],[],[],"x","/bin/sh",[],[])"#;
        assert!(parse_drv_aterm("/nix/store/a.drv", valid.as_bytes()).is_ok());
        for bad in [
            "NotDerive([])",
            r#"Derive([("out")],[],[],"x","/bin/sh",[],[])"#,
            r#"Derive([],[],[],"x","/bin/sh",[],[]"#,
            r#"Derive([("out","/p","","")],[],[],"x","/bin/sh",[],[])) trailing"#,
        ] {
            let result = parse_drv_aterm("/nix/store/a.drv", bad.as_bytes());
            assert!(result.is_err(), "expected error for {bad:?}");
        }
        for bad in [
            &br#"Derive([("out","\q","","")],[],[],"x","/bin/sh",[],[])"#[..],
            &[0xff, 0xfe, 0x00],
        ] {
            assert!(parse_drv_aterm("/nix/store/a.drv", bad).is_err());
        }
    }

    #[test]
    fn ugly_long_escape_is_handled() {
        let long = "x".repeat(4096);
        let body = format!(
            "Derive([],[],[],\"x\",\"/bin/sh\",[],[(\"name\",\"n\"),(\"long\",\"{long}\")])"
        );
        let node = parse_drv_aterm("/nix/store/n.drv", body.as_bytes()).unwrap();
        assert_eq!(node.env.get("long").map(String::len), Some(4096));
    }

    #[tokio::test]
    async fn reads_closure_and_reports_unavailable_and_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        std::fs::create_dir_all(&root).unwrap();
        let root_drv = root.join("11111111111111111111111111111111-root.drv");
        let dep_drv = root.join("22222222222222222222222222222222-dep.drv");
        let dep_body = r#"Derive([("out","/nix/store/dep-out","","")],[],[],"x86_64-linux","/bin/sh",[],[("name","dep")])"#;
        let root_body = format!(
            r#"Derive([("out","/nix/store/root-out","","")],[("{}",["out"])],[],"x86_64-linux","/bin/sh",[],[("name","root")])"#,
            dep_drv.display()
        );
        std::fs::write(&dep_drv, dep_body).unwrap();
        std::fs::write(&root_drv, root_body).unwrap();
        let reader = AtermDerivationGraph::with_store_root(&root);
        let graph = reader
            .read(
                &[root_drv.display().to_string()],
                &DerivationGraphBounds::default(),
            )
            .await
            .unwrap();
        assert!(!graph.truncated);
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(
            graph
                .nodes
                .get(&root_drv.display().to_string())
                .unwrap()
                .name,
            "root"
        );

        // Max derivations bound stops with truncation flag.
        let graph = reader
            .read(
                &[root_drv.display().to_string()],
                &DerivationGraphBounds {
                    max_derivations: 1,
                    ..DerivationGraphBounds::default()
                },
            )
            .await
            .unwrap();
        assert!(graph.truncated);
        assert_eq!(
            graph.truncated_reason.as_deref(),
            Some(reason::DERIVATION_DIFF_BOUND_EXCEEDED)
        );

        // Per-file byte bound.
        let graph = reader
            .read(
                &[root_drv.display().to_string()],
                &DerivationGraphBounds {
                    max_drv_bytes: 10,
                    ..DerivationGraphBounds::default()
                },
            )
            .await
            .unwrap();
        assert!(graph.truncated);

        // Malformed store drv maps to derivation_unavailable.
        let bad = root.join("33333333333333333333333333333333-bad.drv");
        std::fs::write(&bad, "not a derivation").unwrap();
        let error = reader
            .read(
                &[bad.display().to_string()],
                &DerivationGraphBounds::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            match error {
                NodError::ConfigLayer { code, .. } => code,
                other => panic!("unexpected error {other:?}"),
            },
            "config.derivation_unavailable"
        );

        // Missing file maps to derivation_unavailable.
        let error = reader
            .read(
                &[root
                    .join("44444444444444444444444444444444-missing.drv")
                    .display()
                    .to_string()],
                &DerivationGraphBounds::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.derivation_unavailable"
        ));
        // Paths outside store root and non-.drv are refused.
        assert!(reader
            .read(
                &["/etc/passwd.drv".to_string()],
                &DerivationGraphBounds::default()
            )
            .await
            .is_err());
        assert!(reader
            .read(
                &[root.join("plain.txt").display().to_string()],
                &DerivationGraphBounds::default()
            )
            .await
            .is_err());
    }
}
