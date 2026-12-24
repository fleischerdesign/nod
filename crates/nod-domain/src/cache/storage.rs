//! Optional cache object-storage backend configuration.
//!
//! Local filesystem storage is the default. The optional S3-compatible backend
//! stores immutable chunk/manifest/variant objects in an object store while the
//! embedded metadata index, temporary staging files and all secret key material
//! remain local private state. Credentials are referenced by file path or
//! environment variable name only; inline secret values are not representable.

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::errors::NodError;

/// Default S3 request timeout in seconds.
pub const DEFAULT_CACHE_S3_TIMEOUT_SECS: u64 = 30;
/// Default S3 connect timeout in seconds.
pub const DEFAULT_CACHE_S3_CONNECT_TIMEOUT_SECS: u64 = 5;
/// Default S3 retry count for retryable transport/backend failures.
pub const DEFAULT_CACHE_S3_MAX_RETRIES: u32 = 3;
/// Default base retry backoff in milliseconds.
pub const DEFAULT_CACHE_S3_RETRY_BACKOFF_MS: u64 = 200;
/// Default multipart threshold (8 MiB).
pub const DEFAULT_CACHE_S3_MULTIPART_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;
/// Default multipart part size (8 MiB; S3 requires at least 5 MiB).
pub const DEFAULT_CACHE_S3_MULTIPART_PART_SIZE_BYTES: u64 = 8 * 1024 * 1024;
/// Minimum S3 multipart part size (5 MiB).
pub const MIN_CACHE_S3_MULTIPART_PART_SIZE_BYTES: u64 = 5 * 1024 * 1024;
/// Maximum S3 object size accepted for multipart uploads (5 GiB).
pub const MAX_CACHE_S3_OBJECT_SIZE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Selected cache object-storage backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CacheStorageBackend {
    /// Local content-addressed filesystem storage (default).
    #[default]
    Local,
    /// Optional S3-compatible object storage.
    S3,
}

impl CacheStorageBackend {
    /// Stable backend label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::S3 => "s3",
        }
    }
}

/// `[cache.storage]` backend selection and S3 settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheStorageConfig {
    /// Backend selection (`local` default, optional `s3`).
    #[serde(default)]
    pub backend: CacheStorageBackend,
    /// S3-compatible backend settings; required when `backend = "s3"` and must
    /// stay default when `backend = "local"`.
    #[serde(default)]
    pub s3: CacheS3Config,
}

impl Default for CacheStorageConfig {
    fn default() -> Self {
        Self {
            backend: CacheStorageBackend::Local,
            s3: CacheS3Config::default(),
        }
    }
}

impl CacheStorageConfig {
    /// Validates the selected backend and rejects dead S3 settings for local.
    pub fn validate(&self) -> Result<(), NodError> {
        match self.backend {
            CacheStorageBackend::Local => {
                if self.s3 != CacheS3Config::default() {
                    return Err(NodError::config(
                        "cache.storage.s3 settings require cache.storage.backend = \"s3\"",
                    ));
                }
            }
            CacheStorageBackend::S3 => self.s3.validate()?,
        }
        Ok(())
    }
}

/// `[cache.storage.s3]` S3-compatible object-store settings.
///
/// Credentials are only accepted as file references (absolute 0600 files) or
/// environment variable references (`<...>_env`). No inline credential fields
/// exist and `deny_unknown_fields` rejects attempts to add them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheS3Config {
    /// S3-compatible HTTP(S) endpoint origin (no path, query, fragment or
    /// embedded userinfo).
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Target bucket name (3..=63 lowercase S3-safe characters).
    #[serde(default)]
    pub bucket: Option<String>,
    /// Optional object key prefix without leading/trailing slash.
    #[serde(default)]
    pub prefix: String,
    /// Signing region (SigV4 scope).
    #[serde(default = "default_s3_region")]
    pub region: String,
    /// Use path-style addressing (`endpoint/bucket/key`) instead of virtual
    /// host style (`bucket.endpoint/key`).
    #[serde(default)]
    pub path_style: bool,
    /// Absolute path to a 0600 file containing the access key id.
    #[serde(default)]
    pub access_key_id_file: Option<PathBuf>,
    /// Absolute path to a 0600 file containing the secret access key.
    #[serde(default)]
    pub secret_access_key_file: Option<PathBuf>,
    /// Environment variable name containing the access key id.
    #[serde(default)]
    pub access_key_id_env: Option<String>,
    /// Environment variable name containing the secret access key.
    #[serde(default)]
    pub secret_access_key_env: Option<String>,
    /// Per-request total timeout in seconds.
    #[serde(default = "default_s3_timeout")]
    pub timeout_secs: u64,
    /// Connection timeout in seconds.
    #[serde(default = "default_s3_connect_timeout")]
    pub connect_timeout_secs: u64,
    /// Retry attempts for transient transport errors/408/429/5xx.
    #[serde(default = "default_s3_max_retries")]
    pub max_retries: u32,
    /// Base exponential backoff in milliseconds between retries.
    #[serde(default = "default_s3_retry_backoff")]
    pub retry_backoff_ms: u64,
    /// Objects at or above this size use multipart upload.
    #[serde(default = "default_s3_multipart_threshold")]
    pub multipart_threshold_bytes: u64,
    /// Multipart part size (at least 5 MiB, and at most the threshold).
    #[serde(default = "default_s3_multipart_part_size")]
    pub multipart_part_size_bytes: u64,
    /// Confirm every successful write with a bounded HEAD/visibility check so
    /// callers observe read-your-writes semantics on eventually consistent
    /// S3-compatible systems.
    #[serde(default = "default_true")]
    pub read_your_writes: bool,
}

fn default_s3_region() -> String {
    "us-east-1".to_string()
}

fn default_s3_timeout() -> u64 {
    DEFAULT_CACHE_S3_TIMEOUT_SECS
}

fn default_s3_connect_timeout() -> u64 {
    DEFAULT_CACHE_S3_CONNECT_TIMEOUT_SECS
}

fn default_s3_max_retries() -> u32 {
    DEFAULT_CACHE_S3_MAX_RETRIES
}

fn default_s3_retry_backoff() -> u64 {
    DEFAULT_CACHE_S3_RETRY_BACKOFF_MS
}

fn default_s3_multipart_threshold() -> u64 {
    DEFAULT_CACHE_S3_MULTIPART_THRESHOLD_BYTES
}

fn default_s3_multipart_part_size() -> u64 {
    DEFAULT_CACHE_S3_MULTIPART_PART_SIZE_BYTES
}

fn default_true() -> bool {
    true
}

impl Default for CacheS3Config {
    fn default() -> Self {
        Self {
            endpoint: None,
            bucket: None,
            prefix: String::new(),
            region: default_s3_region(),
            path_style: false,
            access_key_id_file: None,
            secret_access_key_file: None,
            access_key_id_env: None,
            secret_access_key_env: None,
            timeout_secs: default_s3_timeout(),
            connect_timeout_secs: default_s3_connect_timeout(),
            max_retries: default_s3_max_retries(),
            retry_backoff_ms: default_s3_retry_backoff(),
            multipart_threshold_bytes: default_s3_multipart_threshold(),
            multipart_part_size_bytes: default_s3_multipart_part_size(),
            read_your_writes: true,
        }
    }
}

impl CacheS3Config {
    /// Whether any file credential reference is configured.
    pub fn has_file_credentials(&self) -> bool {
        self.access_key_id_file.is_some() || self.secret_access_key_file.is_some()
    }

    /// Whether any environment credential reference is configured.
    pub fn has_env_credentials(&self) -> bool {
        self.access_key_id_env.is_some() || self.secret_access_key_env.is_some()
    }

    /// Validates endpoint, bucket, path prefix, region, credential references
    /// and retry/multipart/consistency bounds.
    pub fn validate(&self) -> Result<(), NodError> {
        let endpoint = self
            .endpoint
            .as_deref()
            .ok_or_else(|| NodError::config("cache.storage.s3.endpoint is required"))?;
        validate_endpoint(endpoint)?;
        let bucket = self
            .bucket
            .as_deref()
            .ok_or_else(|| NodError::config("cache.storage.s3.bucket is required"))?;
        validate_bucket(bucket)?;
        validate_prefix(&self.prefix)?;
        if self.region.is_empty()
            || self.region.len() > 64
            || !self
                .region
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(NodError::config(
                "cache.storage.s3.region must be a bounded safe token",
            ));
        }
        let file_pair = (
            self.access_key_id_file.is_some(),
            self.secret_access_key_file.is_some(),
        );
        let env_pair = (
            self.access_key_id_env.is_some(),
            self.secret_access_key_env.is_some(),
        );
        if file_pair.0 != file_pair.1 {
            return Err(NodError::config(
                "cache.storage.s3.access_key_id_file and secret_access_key_file must be configured together",
            ));
        }
        if env_pair.0 != env_pair.1 {
            return Err(NodError::config(
                "cache.storage.s3.access_key_id_env and secret_access_key_env must be configured together",
            ));
        }
        let file_mode = file_pair.0 && file_pair.1;
        let env_mode = env_pair.0 && env_pair.1;
        if file_mode == env_mode {
            return Err(NodError::config(
                "cache.storage.s3 must configure exactly one credential reference mode (file or env)",
            ));
        }
        if let (Some(access), Some(secret)) =
            (&self.access_key_id_file, &self.secret_access_key_file)
        {
            validate_s3_credential_path("cache.storage.s3.access_key_id_file", access)?;
            validate_s3_credential_path("cache.storage.s3.secret_access_key_file", secret)?;
            if access == secret {
                return Err(NodError::config(
                    "cache.storage.s3 credential files must be distinct",
                ));
            }
        }
        if let (Some(access), Some(secret)) = (&self.access_key_id_env, &self.secret_access_key_env)
        {
            validate_env_name("cache.storage.s3.access_key_id_env", access)?;
            validate_env_name("cache.storage.s3.secret_access_key_env", secret)?;
            if access == secret {
                return Err(NodError::config(
                    "cache.storage.s3 credential environment variable names must be distinct",
                ));
            }
        }
        if self.timeout_secs == 0 || self.timeout_secs > 3600 {
            return Err(NodError::config(
                "cache.storage.s3.timeout_secs must be 1..=3600",
            ));
        }
        if self.connect_timeout_secs == 0 || self.connect_timeout_secs > self.timeout_secs {
            return Err(NodError::config(
                "cache.storage.s3.connect_timeout_secs must be 1..=timeout_secs",
            ));
        }
        if self.max_retries > 10 {
            return Err(NodError::config(
                "cache.storage.s3.max_retries must be 0..=10",
            ));
        }
        if self.retry_backoff_ms > 60_000 {
            return Err(NodError::config(
                "cache.storage.s3.retry_backoff_ms must be 0..=60000",
            ));
        }
        if self.multipart_part_size_bytes < MIN_CACHE_S3_MULTIPART_PART_SIZE_BYTES
            || self.multipart_part_size_bytes > MAX_CACHE_S3_OBJECT_SIZE_BYTES
        {
            return Err(NodError::config(
                "cache.storage.s3.multipart_part_size_bytes must be between 5 MiB and 5 GiB",
            ));
        }
        if self.multipart_threshold_bytes < self.multipart_part_size_bytes
            || self.multipart_threshold_bytes > MAX_CACHE_S3_OBJECT_SIZE_BYTES
        {
            return Err(NodError::config(
                "cache.storage.s3.multipart_threshold_bytes must be between multipart_part_size_bytes and 5 GiB",
            ));
        }
        Ok(())
    }

    /// Normalized object key prefix (`""` or `"prefix/"`).
    pub fn key_prefix(&self) -> String {
        if self.prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", self.prefix)
        }
    }
}

fn validate_s3_credential_path(field: &str, path: &Path) -> Result<(), NodError> {
    if !path.is_absolute() {
        return Err(NodError::config(format!(
            "{field} must be an absolute path"
        )));
    }
    if path.as_os_str().is_empty() || path.to_string_lossy().chars().any(char::is_control) {
        return Err(NodError::config(format!("{field} is not a safe path")));
    }
    Ok(())
}

fn validate_env_name(field: &str, name: &str) -> Result<(), NodError> {
    let mut chars = name.bytes();
    let Some(first) = chars.next() else {
        return Err(NodError::config(format!(
            "{field} must be a non-empty environment variable name"
        )));
    };
    if name.len() > 128
        || !(first.is_ascii_uppercase() || first.is_ascii_lowercase() || first == b'_')
        || !chars.all(|byte| {
            byte.is_ascii_uppercase()
                || byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || byte == b'_'
        })
    {
        return Err(NodError::config(format!(
            "{field} must match [A-Za-z_][A-Za-z0-9_]*"
        )));
    }
    Ok(())
}

fn validate_endpoint(endpoint: &str) -> Result<(), NodError> {
    if endpoint.is_empty()
        || endpoint.len() > 2048
        || endpoint
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(NodError::config(
            "cache.storage.s3.endpoint must be a bounded HTTP(S) origin",
        ));
    }
    let rest = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .ok_or_else(|| {
            NodError::config("cache.storage.s3.endpoint must start with http:// or https://")
        })?;
    if rest.is_empty()
        || rest.contains('@')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('/')
        || rest.ends_with(':')
    {
        return Err(NodError::config(
            "cache.storage.s3.endpoint must be an origin without credentials, path, query or fragment",
        ));
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => (host, Some(port)),
        _ => (rest, None),
    };
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') {
        return Err(NodError::config(
            "cache.storage.s3.endpoint has an invalid host",
        ));
    }
    if let Some(port) = port {
        if port.is_empty() || port.parse::<u16>().map(|value| value == 0).unwrap_or(true) {
            return Err(NodError::config(
                "cache.storage.s3.endpoint has an invalid port",
            ));
        }
    }
    Ok(())
}

fn validate_bucket(bucket: &str) -> Result<(), NodError> {
    if !(3..=63).contains(&bucket.len())
        || !bucket.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'.'
        })
        || !bucket
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        || !bucket
            .bytes()
            .last()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        || bucket.contains("..")
        || bucket.parse::<std::net::Ipv4Addr>().is_ok()
    {
        return Err(NodError::config(
            "cache.storage.s3.bucket must be a valid 3..=63 character S3 bucket name",
        ));
    }
    Ok(())
}

fn validate_prefix(prefix: &str) -> Result<(), NodError> {
    if prefix.is_empty() {
        return Ok(());
    }
    if prefix.len() > 256
        || prefix.starts_with('/')
        || prefix.ends_with('/')
        || prefix.contains("//")
    {
        return Err(NodError::config(
            "cache.storage.s3.prefix must be relative without leading/trailing slash or empty segments",
        ));
    }
    for segment in prefix.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || !segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(NodError::config(
                "cache.storage.s3.prefix contains an invalid segment",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s3_config() -> CacheS3Config {
        CacheS3Config {
            endpoint: Some("http://127.0.0.1:9000".into()),
            bucket: Some("nod-cache".into()),
            prefix: "fleet/cache".into(),
            path_style: true,
            access_key_id_env: Some("NOD_S3_ACCESS_KEY_ID".into()),
            secret_access_key_env: Some("NOD_S3_SECRET_ACCESS_KEY".into()),
            ..Default::default()
        }
    }

    #[test]
    fn local_defaults_validate_and_reject_dead_s3_fields() {
        let storage = CacheStorageConfig::default();
        storage.validate().unwrap();
        assert_eq!(storage.backend, CacheStorageBackend::Local);
        let mut dead = storage.clone();
        dead.s3.bucket = Some("bucket".into());
        assert!(dead.validate().is_err());
    }

    #[test]
    fn s3_config_validates_refs_and_bounds() {
        let config = s3_config();
        config.validate().unwrap();
        assert_eq!(config.key_prefix(), "fleet/cache/");
        let mut bad = config.clone();
        bad.endpoint = Some("http://user:pass@127.0.0.1:9000".into());
        assert!(bad.validate().is_err());
        let mut bad = config.clone();
        bad.bucket = Some("Bad_Bucket".into());
        assert!(bad.validate().is_err());
        let mut bad = config.clone();
        bad.access_key_id_env = None;
        assert!(bad.validate().is_err());
        let mut bad = config.clone();
        bad.access_key_id_file = Some("/var/lib/nod/private/s3-id".into());
        bad.secret_access_key_file = Some("/var/lib/nod/private/s3-secret".into());
        assert!(bad.validate().is_err());
        let mut bad = s3_config();
        bad.multipart_part_size_bytes = 1024;
        assert!(bad.validate().is_err());
        let mut bad = s3_config();
        bad.connect_timeout_secs = bad.timeout_secs + 1;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn inline_secret_fields_are_rejected_by_strict_config() {
        assert!(toml::from_str::<crate::cache::config::CacheConfig>(
            "enabled = true\n[storage]\nbackend = \"s3\"\n[storage.s3]\nsecret_access_key = \"inline\"\n"
        )
        .is_err());
    }
}
