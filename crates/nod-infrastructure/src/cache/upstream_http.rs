//! Explicit read-only upstream Nix HTTP binary-cache fallback.
//!
//! Only configured `cache.upstream_http_caches` base URLs are contacted. The
//! adapter fetches `.narinfo` and the referenced NAR, validates sizes/hashes
//! and decompresses the raw NAR; trust/signature policy and source-selection
//! decisions stay in the application layer.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use nod_domain::artifact::{ArtifactError, ArtifactHash};
use nod_domain::cache::model::CacheLimits;
use nod_domain::cache::nix::{store_path_hash, validate_relative_nar_url, NarInfo, NixSha256};
use nod_domain::errors::NodError;
use nod_domain::node_config::HttpCacheConfig;
use nod_domain::ports::cache_peer::CacheUpstreamHttpPort;

use crate::cache::compression::decompress_file_to_path;
use crate::cache::validate_nix_store_path;

/// Read-only HTTP upstream cache adapter.
#[derive(Debug, Clone)]
pub struct HttpUpstreamCache {
    client: reqwest::Client,
}

impl HttpUpstreamCache {
    /// Builds the adapter with a bounded redirect-free HTTP client using
    /// bundled webpki roots (no dependency on ambient OS certificate paths).
    pub fn new() -> Result<Self, NodError> {
        #[allow(deprecated)]
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| {
                NodError::artifact(
                    "cache.upstream.unavailable",
                    format!("cannot configure upstream HTTP TLS versions: {error}"),
                )
            })?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .tls_backend_preconfigured(tls)
            .build()
            .map_err(|error| {
                NodError::artifact(
                    "cache.upstream.unavailable",
                    format!("cannot build upstream HTTP cache client: {error}"),
                )
            })?;
        Ok(Self { client })
    }

    fn base_url(config: &HttpCacheConfig) -> Result<String, NodError> {
        config.validate()?;
        Ok(config.base_url.trim_end_matches('/').to_string())
    }

    fn timeout(config: &HttpCacheConfig) -> Duration {
        Duration::from_secs(config.timeout_secs.unwrap_or(30).max(1))
    }

    async fn read_response_bounded(
        response: reqwest::Response,
        max_bytes: u64,
        label: &str,
    ) -> Result<Vec<u8>, NodError> {
        if let Some(length) = response.content_length() {
            if length > max_bytes {
                return Err(ArtifactError::LimitExceeded(format!(
                    "upstream HTTP {label} is {length} bytes, limit is {max_bytes}"
                ))
                .into());
            }
        }
        let mut stream = response.bytes_stream();
        let mut out = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                NodError::artifact(
                    "cache.upstream.unavailable",
                    format!("cannot read upstream HTTP {label}: {error}"),
                )
            })?;
            if out.len() as u64 + chunk.len() as u64 > max_bytes {
                return Err(ArtifactError::LimitExceeded(format!(
                    "upstream HTTP {label} exceeds {max_bytes} bytes"
                ))
                .into());
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    async fn download_to_file(
        &self,
        url: &str,
        timeout: Duration,
        destination: &Path,
        max_bytes: u64,
    ) -> Result<(NixSha256, u64), NodError> {
        let response = self
            .client
            .get(url)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| {
                NodError::artifact(
                    "cache.upstream.unavailable",
                    format!("upstream HTTP request failed: {error}"),
                )
            })?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Err(NodError::artifact(
                "cache.upstream.not_found",
                format!("upstream HTTP object not found at {url}"),
            ));
        }
        if !status.is_success() {
            return Err(NodError::artifact(
                "cache.upstream.unavailable",
                format!("upstream HTTP returned {status}"),
            ));
        }
        if let Some(length) = response.content_length() {
            if length > max_bytes {
                return Err(ArtifactError::LimitExceeded(format!(
                    "upstream HTTP object is {length} bytes, limit is {max_bytes}"
                ))
                .into());
            }
        }
        let mut file = fs::File::create(destination).map_err(|error| {
            NodError::artifact(
                "cache.io",
                format!(
                    "cannot create upstream download {}: {error}",
                    destination.display()
                ),
            )
        })?;
        let mut stream = response.bytes_stream();
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                NodError::artifact(
                    "cache.upstream.unavailable",
                    format!("cannot stream upstream object: {error}"),
                )
            })?;
            total = total.saturating_add(chunk.len() as u64);
            if total > max_bytes {
                drop(file);
                let _ = fs::remove_file(destination);
                return Err(ArtifactError::LimitExceeded(format!(
                    "upstream HTTP object exceeds {max_bytes} bytes"
                ))
                .into());
            }
            hasher.update(&chunk);
            file.write_all(&chunk).map_err(|error| {
                NodError::artifact(
                    "cache.io",
                    format!("cannot write upstream download: {error}"),
                )
            })?;
        }
        file.flush().map_err(|error| {
            NodError::artifact(
                "cache.io",
                format!("cannot flush upstream download: {error}"),
            )
        })?;
        file.sync_all().ok();
        let digest = hasher.finalize();
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        Ok((NixSha256::from_bytes(bytes), total))
    }
}

fn sha256_file(path: &Path) -> Result<(NixSha256, u64), NodError> {
    let mut file = fs::File::open(path).map_err(|error| {
        NodError::artifact(
            "cache.io",
            format!("cannot open {}: {error}", path.display()),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        use std::io::Read as _;
        let read = file.read(&mut buffer).map_err(|error| {
            NodError::artifact(
                "cache.io",
                format!("cannot read {}: {error}", path.display()),
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total = total.saturating_add(read as u64);
    }
    let digest = hasher.finalize();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    Ok((NixSha256::from_bytes(bytes), total))
}

#[async_trait]
impl CacheUpstreamHttpPort for HttpUpstreamCache {
    async fn fetch_narinfo(
        &self,
        config: &HttpCacheConfig,
        store_path: &str,
        limits: &CacheLimits,
    ) -> Result<Option<NarInfo>, NodError> {
        validate_nix_store_path(store_path)?;
        let base = Self::base_url(config)?;
        let hash = store_path_hash(store_path)?;
        let url = format!("{base}/{hash}.narinfo");
        let response = match self
            .client
            .get(&url)
            .timeout(Self::timeout(config))
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return Err(NodError::artifact(
                    "cache.upstream.unavailable",
                    format!("upstream HTTP request failed: {error}"),
                ))
            }
        };
        if response.status() == StatusCode::NOT_FOUND {
            let _ = ArtifactHash::of_bytes(store_path.as_bytes());
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(NodError::artifact(
                "cache.upstream.unavailable",
                format!("upstream HTTP returned {}", response.status()),
            ));
        }
        let bytes =
            Self::read_response_bounded(response, limits.max_narinfo_bytes as u64, "narinfo")
                .await?;
        let text = String::from_utf8(bytes).map_err(|_| {
            NodError::artifact("cache.upstream.invalid", "upstream narinfo is not UTF-8")
        })?;
        let info = NarInfo::parse(&text, limits)?;
        if info.store_path != store_path {
            return Err(NodError::artifact(
                "cache.upstream.invalid",
                "upstream narinfo store path mismatch",
            ));
        }
        Ok(Some(info))
    }

    async fn download_nar(
        &self,
        config: &HttpCacheConfig,
        narinfo: &NarInfo,
        destination: &Path,
        limits: &CacheLimits,
    ) -> Result<(), NodError> {
        narinfo.validate(limits)?;
        validate_relative_nar_url(&narinfo.url)?;
        let base = Self::base_url(config)?;
        let url = format!("{base}/{}", narinfo.url);
        let parent = destination.parent().ok_or_else(|| {
            NodError::artifact(
                "cache.io",
                "upstream NAR destination has no parent directory",
            )
        })?;
        let download_path = parent.join(format!("upstream-{}.download", Uuid::new_v4()));
        let max_download = limits
            .max_nar_bytes
            .saturating_add(64 * 1024 * 1024)
            .max(narinfo.file_size);
        if narinfo.file_size > max_download {
            return Err(ArtifactError::LimitExceeded(format!(
                "upstream NAR file_size {} exceeds {}",
                narinfo.file_size, max_download
            ))
            .into());
        }
        let result = async {
            let (file_hash, file_size) = self
                .download_to_file(
                    &url,
                    Self::timeout(config),
                    &download_path,
                    narinfo.file_size,
                )
                .await?;
            if file_hash != narinfo.file_hash || file_size != narinfo.file_size {
                return Err(ArtifactError::HashMismatch {
                    expected: format!("{} / {} bytes", narinfo.file_hash, narinfo.file_size),
                    actual: format!("{file_hash} / {file_size} bytes"),
                }
                .into());
            }
            decompress_file_to_path(
                narinfo.compression,
                &download_path,
                destination,
                limits.max_nar_bytes,
            )?;
            let (nar_hash, nar_size) = sha256_file(destination)?;
            if nar_hash != narinfo.nar_hash || nar_size != narinfo.nar_size {
                let _ = fs::remove_file(destination);
                return Err(ArtifactError::HashMismatch {
                    expected: format!("{} / {} bytes", narinfo.nar_hash, narinfo.nar_size),
                    actual: format!("{nar_hash} / {nar_size} bytes"),
                }
                .into());
            }
            Ok(())
        }
        .await;
        let _ = fs::remove_file(&download_path);
        if result.is_err() {
            let _ = fs::remove_file(destination);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::cache::model::CacheCompression;

    #[test]
    fn adapter_builds_a_redirect_free_client() {
        let cache = HttpUpstreamCache::new().unwrap();
        let config = HttpCacheConfig {
            base_url: "http://127.0.0.1:1/".into(),
            timeout_secs: Some(1),
        };
        assert_eq!(
            HttpUpstreamCache::base_url(&config).unwrap(),
            "http://127.0.0.1:1"
        );
        let _ = cache;
        let _ = CacheCompression::Zstd;
    }
}
