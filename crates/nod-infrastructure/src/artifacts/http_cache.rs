//! Optional read-only HTTP content-addressed cache adapter.
//!
//! The HTTP cache exposes blobs at `<base_url>/blobs/<blake3-hex>` and is
//! strictly read-only: uploads/removals are unsupported. Responses are bounded
//! by the requested `max_bytes` and every blob is BLAKE3-verified before it is
//! stored in the local cache. `iroh-blobs` remains the primary data plane.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::task::JoinSet;

use nod_domain::artifact::{
    ArtifactCancellation, ArtifactError, ArtifactFetchOutcome, ArtifactFetchReport, ArtifactHash,
    ArtifactProgress, ArtifactProgressCallback, ArtifactSource,
};
use nod_domain::errors::NodError;
use nod_domain::node_config::HttpCacheConfig;
use nod_domain::ports::artifact::{ArtifactCachePort, ArtifactSourcePort};

/// Read-only HTTP content-addressed cache adapter.
#[derive(Debug, Clone)]
pub struct HttpArtifactCache {
    client: reqwest::Client,
    base_url: Option<String>,
}

impl HttpArtifactCache {
    /// Builds the adapter from node configuration.
    pub fn from_config(config: &HttpCacheConfig) -> Result<Arc<Self>, NodError> {
        config.validate()?;
        // reqwest's `rustls-no-provider` feature relies on a process default
        // crypto provider. Install ring if none was installed yet.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let timeout = Duration::from_secs(config.timeout_secs.unwrap_or(30).max(1));
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                NodError::artifact(
                    "artifact.unavailable.http",
                    format!("cannot build HTTP cache client: {error}"),
                )
            })?;
        Ok(Arc::new(Self {
            client,
            base_url: Some(config.base_url.clone()),
        }))
    }

    /// Builds the adapter with an explicit client (used by tests).
    pub fn with_client(client: reqwest::Client) -> Arc<Self> {
        Arc::new(Self {
            client,
            base_url: None,
        })
    }

    async fn fetch_url(
        &self,
        base_url: &str,
        hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError> {
        let url = format!("{}/blobs/{}", base_url.trim_end_matches('/'), hash.to_hex());
        let response = self.client.get(&url).send().await.map_err(|error| {
            NodError::artifact(
                "artifact.unavailable.http",
                format!("HTTP cache request {url} failed: {error}"),
            )
        })?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ArtifactError::NotFound(format!("blob {hash}")).into());
        }
        if !status.is_success() {
            return Err(NodError::artifact(
                "artifact.unavailable.http",
                format!("HTTP cache returned {status} for {url}"),
            ));
        }
        if let Some(length) = response.content_length() {
            if length > max_bytes {
                return Err(ArtifactError::LimitExceeded(format!(
                    "HTTP cache blob {hash} is {length} bytes, limit is {max_bytes}"
                ))
                .into());
            }
        }
        let bytes = response.bytes().await.map_err(|error| {
            NodError::artifact(
                "artifact.transfer",
                format!("cannot read HTTP cache blob {hash}: {error}"),
            )
        })?;
        if bytes.len() as u64 > max_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "HTTP cache blob {hash} exceeds {max_bytes} bytes"
            ))
            .into());
        }
        let actual = ArtifactHash::of_bytes(&bytes);
        if &actual != hash {
            return Err(ArtifactError::HashMismatch {
                expected: hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        Ok(bytes.to_vec())
    }
}

#[async_trait]
impl ArtifactCachePort for HttpArtifactCache {
    async fn put_bytes(&self, _hash: &ArtifactHash, _data: &[u8]) -> Result<(), NodError> {
        Err(NodError::artifact(
            "artifact.unavailable.http_read_only",
            "HTTP cache adapter is read-only",
        ))
    }

    async fn get_bytes(&self, hash: &ArtifactHash, max_bytes: u64) -> Result<Vec<u8>, NodError> {
        let base_url = self.base_url.as_deref().ok_or_else(|| {
            NodError::artifact(
                "artifact.unavailable.http_read_only",
                "HTTP cache adapter has no configured base URL",
            )
        })?;
        self.fetch_url(base_url, hash, max_bytes).await
    }

    async fn has(&self, hash: &ArtifactHash) -> Result<bool, NodError> {
        let Some(base_url) = self.base_url.as_deref() else {
            return Ok(false);
        };
        let url = format!("{}/blobs/{}", base_url.trim_end_matches('/'), hash.to_hex());
        let response = self.client.get(&url).send().await.map_err(|error| {
            NodError::artifact(
                "artifact.unavailable.http",
                format!("HTTP cache request {url} failed: {error}"),
            )
        })?;
        Ok(response.status().is_success())
    }

    async fn remove(&self, _hash: &ArtifactHash) -> Result<(), NodError> {
        Err(NodError::artifact(
            "artifact.unavailable.http_read_only",
            "HTTP cache adapter is read-only",
        ))
    }

    async fn list(&self) -> Result<Vec<ArtifactHash>, NodError> {
        Err(NodError::artifact(
            "artifact.unavailable.http_read_only",
            "HTTP cache adapter is read-only",
        ))
    }
}

#[async_trait]
impl ArtifactSourcePort for HttpArtifactCache {
    fn transport(&self) -> &'static str {
        "http"
    }

    async fn fetch_blob(
        &self,
        source: &ArtifactSource,
        hash: &ArtifactHash,
        max_bytes: u64,
        cache: &Arc<dyn ArtifactCachePort>,
    ) -> Result<ArtifactFetchOutcome, NodError> {
        source.validate()?;
        if source.transport != "http" {
            return Err(ArtifactError::InvalidInput(format!(
                "HTTP cache source cannot use transport `{}`",
                source.transport
            ))
            .into());
        }
        if cache.has(hash).await? {
            return Ok(ArtifactFetchOutcome {
                downloaded: false,
                bytes: 0,
            });
        }
        let bytes = self.fetch_url(&source.address, hash, max_bytes).await?;
        cache.put_bytes(hash, &bytes).await?;
        Ok(ArtifactFetchOutcome {
            downloaded: true,
            bytes: bytes.len() as u64,
        })
    }

    async fn fetch_blobs(
        &self,
        source: &ArtifactSource,
        hashes: &[ArtifactHash],
        concurrency: usize,
        max_bytes: u64,
        cache: &Arc<dyn ArtifactCachePort>,
        cancel: &ArtifactCancellation,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactFetchReport, NodError> {
        source.validate()?;
        if source.transport != "http" {
            return Err(ArtifactError::InvalidInput(format!(
                "HTTP cache source cannot use transport `{}`",
                source.transport
            ))
            .into());
        }
        cancel.check()?;
        let unique: BTreeSet<ArtifactHash> = hashes.iter().copied().collect();
        let mut missing = Vec::new();
        let mut deduplicated = 0u32;
        for hash in unique {
            if cache.has(&hash).await? {
                deduplicated += 1;
            } else {
                missing.push(hash);
            }
        }
        if missing.is_empty() {
            return Ok(ArtifactFetchReport {
                downloaded: 0,
                deduplicated,
                bytes: 0,
            });
        }
        let total = missing.len() as u32;
        let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency.max(1)));
        let mut tasks = JoinSet::new();
        let mut downloaded = 0u32;
        let mut bytes = 0u64;
        for hash in missing {
            cancel.check()?;
            let permit =
                semaphore.clone().acquire_owned().await.map_err(|_| {
                    NodError::artifact("artifact.transfer", "fetch semaphore closed")
                })?;
            let this = self.clone();
            let base_url = source.address.clone();
            let cache = cache.clone();
            let progress = progress.clone();
            let cancel = cancel.clone();
            tasks.spawn(async move {
                let _permit = permit;
                if cancel.is_cancelled() {
                    return Err(ArtifactError::Cancelled.into());
                }
                let bytes = this.fetch_url(&base_url, &hash, max_bytes).await?;
                cache.put_bytes(&hash, &bytes).await?;
                if let Some(callback) = &progress {
                    callback(ArtifactProgress {
                        phase: "fetch".into(),
                        chunk_index: None,
                        chunks_total: total,
                        bytes_done: bytes.len() as u64,
                        bytes_total: 0,
                        message: Some(hash.to_hex()),
                    });
                }
                Ok::<u64, NodError>(bytes.len() as u64)
            });
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Ok(size)) => {
                    downloaded = downloaded.saturating_add(1);
                    bytes = bytes.saturating_add(size);
                }
                Ok(Err(error)) => {
                    tasks.abort_all();
                    return Err(error);
                }
                Err(error) => {
                    tasks.abort_all();
                    return Err(NodError::artifact(
                        "artifact.transfer",
                        format!("HTTP fetch task failed: {error}"),
                    ));
                }
            }
        }
        Ok(ArtifactFetchReport {
            downloaded,
            deduplicated,
            bytes,
        })
    }
}
