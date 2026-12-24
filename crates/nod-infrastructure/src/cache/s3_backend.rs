//! Minimal S3-compatible object backend with SigV4 signing, conditional
//! writes, multipart uploads, bounded retries/backoff, read-your-writes
//! confirmation and explicit error mapping.
//!
//! Credentials are loaded from referenced 0600 files or environment variables
//! at runtime, are redacted from `Debug`, and are zeroized on drop. They never
//! enter configuration schemas, reports, audit records, events or logs.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::Method;
use sha2::{Digest, Sha256};
use url::Url;

use nod_domain::artifact::ArtifactError;
use nod_domain::cache::nix::NixSha256;
use nod_domain::cache::storage::CacheS3Config;
use nod_domain::errors::NodError;

use crate::cache::object_backend::{
    validate_object_key, CacheObjectBackend, ObjectMeta, ObjectPutOutcome,
};

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const MAX_CREDENTIAL_LEN: usize = 4096;
const MAX_ETAG_LEN: usize = 256;

/// Secret string that is never formatted and is overwritten on drop.
struct SecretBytes(Vec<u8>);

impl SecretBytes {
    fn from_string(value: String) -> Self {
        Self(value.into_bytes())
    }

    fn as_str(&self) -> Result<&str, NodError> {
        std::str::from_utf8(&self.0)
            .map_err(|_| NodError::config("S3 credential is not valid UTF-8"))
    }
}

impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Debug)]
struct S3Credentials {
    access_key_id: SecretBytes,
    secret_access_key: SecretBytes,
}

impl S3Credentials {
    fn load(config: &CacheS3Config) -> Result<Self, NodError> {
        let (access, secret) = match (
            &config.access_key_id_file,
            &config.secret_access_key_file,
            &config.access_key_id_env,
            &config.secret_access_key_env,
        ) {
            (Some(access_file), Some(secret_file), None, None) => (
                read_secret_file("access_key_id_file", access_file)?,
                read_secret_file("secret_access_key_file", secret_file)?,
            ),
            (None, None, Some(access_env), Some(secret_env)) => (
                read_secret_env("access_key_id_env", access_env)?,
                read_secret_env("secret_access_key_env", secret_env)?,
            ),
            _ => {
                return Err(NodError::config(
                    "cache.storage.s3 must configure exactly one credential reference mode",
                ))
            }
        };
        Ok(Self {
            access_key_id: SecretBytes::from_string(access),
            secret_access_key: SecretBytes::from_string(secret),
        })
    }
}

fn validate_secret_text(label: &str, value: &str) -> Result<String, NodError> {
    let trimmed = value.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty()
        || trimmed.len() > MAX_CREDENTIAL_LEN
        || trimmed
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(NodError::config(format!(
            "S3 credential {} must be a non-empty bounded token",
            label
        )));
    }
    Ok(trimmed.to_string())
}

fn read_secret_file(label: &str, path: &Path) -> Result<String, NodError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(path).map_err(|error| {
            NodError::config(format!(
                "cannot read S3 credential {} {}: {error}",
                label,
                path.display()
            ))
        })?;
        if !metadata.is_file() {
            return Err(NodError::config(format!(
                "S3 credential {} {} is not a regular file",
                label,
                path.display()
            )));
        }
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(NodError::config(format!(
                "S3 credential {} {} must have mode 0600",
                label,
                path.display()
            )));
        }
        if metadata.len() > (MAX_CREDENTIAL_LEN + 8) as u64 {
            return Err(NodError::config(format!(
                "S3 credential {} {} exceeds size bound",
                label,
                path.display()
            )));
        }
    }
    let raw = std::fs::read_to_string(path).map_err(|error| {
        NodError::config(format!(
            "cannot read S3 credential {} {}: {error}",
            label,
            path.display()
        ))
    })?;
    validate_secret_text(label, &raw)
}

fn read_secret_env(label: &str, name: &str) -> Result<String, NodError> {
    let raw = std::env::var(name).map_err(|_| {
        NodError::config(format!(
            "S3 credential environment variable {} ({name}) is not set",
            label
        ))
    })?;
    validate_secret_text(label, &raw)
}

#[derive(Debug, Clone)]
struct S3Origin {
    scheme: String,
    host: String,
    port: Option<u16>,
    bucket: String,
    prefix: String,
    path_style: bool,
}

impl S3Origin {
    fn from_config(config: &CacheS3Config) -> Result<Self, NodError> {
        config.validate()?;
        let endpoint = config.endpoint.as_deref().unwrap_or_default();
        let url = Url::parse(endpoint).map_err(|error| {
            NodError::config(format!("invalid cache.storage.s3.endpoint: {error}"))
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(NodError::config(
                "cache.storage.s3.endpoint must use http or https",
            ));
        }
        if url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(NodError::config(
                "cache.storage.s3.endpoint must be an origin without path, query, fragment or userinfo",
            ));
        }
        let host = url
            .host_str()
            .ok_or_else(|| NodError::config("cache.storage.s3.endpoint host is missing"))?
            .to_string();
        let bucket = config
            .bucket
            .clone()
            .ok_or_else(|| NodError::config("cache.storage.s3.bucket is required"))?;
        Ok(Self {
            scheme: url.scheme().to_string(),
            host,
            port: url.port(),
            bucket,
            prefix: config.key_prefix(),
            path_style: config.path_style,
        })
    }

    fn host_header(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{}", self.host_with_bucket(), port),
            None => self.host_with_bucket(),
        }
    }

    fn host_with_bucket(&self) -> String {
        if self.path_style {
            self.host.clone()
        } else {
            format!("{}.{}", self.bucket, self.host)
        }
    }

    fn url_and_uri(
        &self,
        key: Option<&str>,
        query: &[(&str, &str)],
    ) -> Result<(String, String), NodError> {
        let encoded_key = match key {
            Some(key) => {
                validate_object_key(key)?;
                let full = format!("{}{}", self.prefix, key);
                full.split('/')
                    .map(uri_encode)
                    .collect::<Vec<_>>()
                    .join("/")
            }
            None => String::new(),
        };
        let path = if self.path_style {
            if encoded_key.is_empty() {
                format!("/{}", self.bucket)
            } else {
                format!("/{}/{}", self.bucket, encoded_key)
            }
        } else if encoded_key.is_empty() {
            "/".to_string()
        } else {
            format!("/{encoded_key}")
        };
        let authority = match self.port {
            Some(port) => format!("{}:{}", self.host_with_bucket(), port),
            None => self.host_with_bucket(),
        };
        let mut pairs: Vec<(String, String)> = query
            .iter()
            .map(|(name, value)| (query_encode(name), query_encode(value)))
            .collect();
        pairs.sort();
        let query_string = pairs
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("&");
        let mut url = format!("{}://{}{}", self.scheme, authority, path);
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }
        Ok((url, path))
    }
}

fn uri_encode(value: &str) -> String {
    encode_component(value, false)
}

fn query_encode(value: &str) -> String {
    encode_component(value, true)
}

fn encode_component(value: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && byte == b'/')
        {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; 64];
    let mut outer_pad = [0x5cu8; 64];
    for index in 0..64 {
        inner_pad[index] ^= key_block[index];
        outer_pad[index] ^= key_block[index];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(data);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_digest);
    let digest = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn hmac_hex(key: &[u8], data: &str) -> String {
    hex_encode(&hmac_sha256(key, data.as_bytes()))
}

/// Minimal S3-compatible HTTP backend.
pub struct S3ObjectBackend {
    origin: S3Origin,
    credentials: S3Credentials,
    client: reqwest::Client,
    timeout: Duration,
    max_retries: u32,
    retry_backoff: Duration,
    multipart_threshold: u64,
    multipart_part_size: u64,
    read_your_writes: bool,
    region: String,
}

impl std::fmt::Debug for S3ObjectBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3ObjectBackend")
            .field(
                "endpoint",
                &format!("{}://{}", self.origin.scheme, self.origin.host_header()),
            )
            .field("bucket", &self.origin.bucket)
            .field("prefix", &self.origin.prefix)
            .field("path_style", &self.origin.path_style)
            .field("max_retries", &self.max_retries)
            .finish_non_exhaustive()
    }
}

impl S3ObjectBackend {
    /// Builds the backend from strict `[cache.storage.s3]` config.
    pub fn from_config(config: &CacheS3Config) -> Result<Arc<Self>, NodError> {
        let origin = S3Origin::from_config(config)?;
        let credentials = S3Credentials::load(config)?;
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| {
                NodError::config(format!("cannot configure S3 HTTP TLS versions: {error}"))
            })?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(config.connect_timeout_secs.max(1)))
            .tls_backend_preconfigured(tls)
            .build()
            .map_err(|error| NodError::config(format!("cannot build S3 HTTP client: {error}")))?;
        Ok(Arc::new(Self {
            origin,
            credentials,
            client,
            timeout: Duration::from_secs(config.timeout_secs.max(1)),
            max_retries: config.max_retries,
            retry_backoff: Duration::from_millis(config.retry_backoff_ms),
            multipart_threshold: config.multipart_threshold_bytes,
            multipart_part_size: config.multipart_part_size_bytes,
            read_your_writes: config.read_your_writes,
            region: config.region.clone(),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn authorization(
        &self,
        method: &str,
        canonical_uri: &str,
        query: &[(&str, &str)],
        host: &str,
        payload_hash: &str,
        extra_headers: &[(&str, &str)],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<String, NodError> {
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date = now.format("%Y%m%d").to_string();
        let mut headers: Vec<(String, String)> = vec![
            ("host".into(), host.to_string()),
            ("x-amz-content-sha256".into(), payload_hash.to_string()),
            ("x-amz-date".into(), amz_date.clone()),
        ];
        for (name, value) in extra_headers {
            headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
        }
        headers.sort_by(|left, right| left.0.cmp(&right.0));
        let mut canonical_headers = String::new();
        let mut signed_names = Vec::with_capacity(headers.len());
        for (name, value) in &headers {
            canonical_headers.push_str(name);
            canonical_headers.push(':');
            canonical_headers.push_str(&value.split_whitespace().collect::<Vec<_>>().join(" "));
            canonical_headers.push('\n');
            signed_names.push(name.clone());
        }
        let signed_headers = signed_names.join(";");
        let mut pairs: Vec<(String, String)> = query
            .iter()
            .map(|(name, value)| (query_encode(name), query_encode(value)))
            .collect();
        pairs.sort();
        let canonical_query = pairs
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("&");
        let canonical_request = format!(
            "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
        );
        let credential_scope = format!("{date}/{}/s3/aws4_request", self.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );
        let secret = self.credentials.secret_access_key.as_str()?;
        let access = self.credentials.access_key_id.as_str()?;
        let k_date = hmac_sha256(format!("AWS4{secret}").as_bytes(), date.as_bytes());
        let k_region = hmac_sha256(&k_date, self.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hmac_hex(&k_signing, &string_to_sign);
        Ok(format!(
            "AWS4-HMAC-SHA256 Credential={access}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
        ))
    }

    async fn send_signed(
        &self,
        method: Method,
        key: Option<&str>,
        query: &[(&str, &str)],
        extra_headers: &[(&str, &str)],
        body: &[u8],
        max_response_bytes: u64,
    ) -> Result<S3HttpResponse, NodError> {
        let (url, canonical_uri) = self.origin.url_and_uri(key, query)?;
        let host = self.origin.host_header();
        let payload_hash = sha256_hex(body);
        let mut attempt = 0u32;
        loop {
            let now = chrono::Utc::now();
            let authorization = self.authorization(
                method.as_str(),
                &canonical_uri,
                query,
                &host,
                &payload_hash,
                extra_headers,
                now,
            )?;
            let mut builder = self
                .client
                .request(method.clone(), &url)
                .header("authorization", authorization)
                .header("x-amz-content-sha256", &payload_hash)
                .header("x-amz-date", now.format("%Y%m%dT%H%M%SZ").to_string());
            for (name, value) in extra_headers {
                builder = builder.header(*name, *value);
            }
            if !body.is_empty() || matches!(method, Method::PUT | Method::POST) {
                builder = builder.body(body.to_vec());
            }
            let timeout = self.timeout;
            let result = tokio::time::timeout(timeout, async {
                let response = builder.send().await.map_err(|error| {
                    if error.is_timeout() {
                        NodError::timeout("cache S3 request timed out")
                    } else {
                        NodError::artifact(
                            "cache.s3.unavailable",
                            format!("S3 request failed: {error}"),
                        )
                    }
                })?;
                let status = response.status().as_u16();
                let headers = response
                    .headers()
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .to_str()
                            .ok()
                            .map(|value| (name.as_str().to_ascii_lowercase(), value.to_string()))
                    })
                    .collect::<BTreeMap<_, _>>();
                if status == 204 || status == 304 {
                    return Ok::<_, NodError>(S3HttpResponse {
                        status,
                        headers,
                        body: Vec::new(),
                    });
                }
                if method == Method::HEAD {
                    return Ok(S3HttpResponse {
                        status,
                        headers,
                        body: Vec::new(),
                    });
                }
                let mut stream = response.bytes_stream();
                let mut out = Vec::new();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|error| {
                        NodError::artifact(
                            "cache.s3.unavailable",
                            format!("S3 response body failed: {error}"),
                        )
                    })?;
                    if out.len() as u64 + chunk.len() as u64 > max_response_bytes {
                        return Err(ArtifactError::LimitExceeded(format!(
                            "S3 response body exceeds {max_response_bytes} bytes"
                        ))
                        .into());
                    }
                    out.extend_from_slice(&chunk);
                }
                Ok(S3HttpResponse {
                    status,
                    headers,
                    body: out,
                })
            })
            .await
            .map_err(|_| NodError::timeout("cache S3 request timed out"))?;
            match result {
                Ok(response) => {
                    let retryable = matches!(response.status, 408 | 429 | 500 | 502 | 503 | 504);
                    if retryable && attempt < self.max_retries {
                        self.sleep_backoff(attempt).await;
                        attempt += 1;
                        continue;
                    }
                    return Ok(response);
                }
                Err(error) => {
                    let retryable = match &error {
                        NodError::Timeout { .. } => true,
                        NodError::Artifact { code, .. } => code == "cache.s3.unavailable",
                        _ => false,
                    };
                    if retryable && attempt < self.max_retries {
                        self.sleep_backoff(attempt).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }

    async fn sleep_backoff(&self, attempt: u32) {
        if self.retry_backoff.is_zero() {
            return;
        }
        let multiplier = 1u32.checked_shl(attempt.min(10)).unwrap_or(u32::MAX);
        let delay = self.retry_backoff.saturating_mul(multiplier);
        let capped = delay.min(Duration::from_secs(30));
        tokio::time::sleep(capped).await;
    }

    fn parse_error(response: &S3HttpResponse) -> NodError {
        let xml = String::from_utf8_lossy(&response.body);
        let code = extract_tag(&xml, "Code").unwrap_or_default();
        let message = extract_tag(&xml, "Message").unwrap_or_default();
        let detail = if code.is_empty() {
            format!("S3 backend returned HTTP {}", response.status)
        } else {
            format!("S3 backend returned HTTP {} ({code})", response.status)
        };
        match response.status {
            401 | 403 => NodError::auth(detail),
            404 => NodError::artifact("cache.s3.not_found", detail),
            409 | 412 => NodError::artifact("cache.s3.conditional", detail),
            408 | 500 | 502 | 503 | 504 => NodError::artifact("cache.s3.unavailable", detail),
            429 => NodError::rate_limited(detail, None),
            400 | 416 => NodError::artifact("cache.s3.invalid_request", detail),
            _ => {
                let _ = message;
                NodError::artifact("cache.s3.unavailable", detail)
            }
        }
    }

    fn required_etag(headers: &BTreeMap<String, String>) -> Result<String, NodError> {
        let Some(raw) = headers.get("etag") else {
            return Err(NodError::artifact(
                "cache.s3.invalid_response",
                "S3 response omitted ETag",
            ));
        };
        validate_etag(raw)
    }

    async fn confirm_read_your_writes(
        &self,
        key: &str,
        expected_size: u64,
        expected_etag: Option<&str>,
    ) -> Result<ObjectMeta, NodError> {
        let meta = self.head(key).await?.ok_or_else(|| {
            NodError::artifact(
                "cache.s3.read_your_writes",
                "written object is not visible to a subsequent HEAD",
            )
        })?;
        if meta.size != expected_size {
            return Err(NodError::artifact(
                "cache.s3.read_your_writes",
                format!(
                    "written object size {} does not match HEAD size {}",
                    expected_size, meta.size
                ),
            ));
        }
        if let (Some(expected), Some(actual)) = (expected_etag, meta.etag.as_deref()) {
            if expected != actual {
                return Err(NodError::artifact(
                    "cache.s3.etag_mismatch",
                    "PUT/Complete ETag does not match subsequent HEAD ETag",
                ));
            }
        }
        Ok(meta)
    }

    async fn initiate_multipart(&self, key: &str) -> Result<String, NodError> {
        let response = self
            .send_signed(
                Method::POST,
                Some(key),
                &[("uploads", "")],
                &[],
                &[],
                1024 * 1024,
            )
            .await?;
        if response.status != 200 {
            return Err(Self::parse_error(&response));
        }
        let xml = String::from_utf8_lossy(&response.body);
        let upload_id = extract_tag(&xml, "UploadId").ok_or_else(|| {
            NodError::artifact(
                "cache.s3.invalid_response",
                "multipart initiate response omitted UploadId",
            )
        })?;
        if upload_id.is_empty() || upload_id.len() > 512 {
            return Err(NodError::artifact(
                "cache.s3.invalid_response",
                "multipart UploadId is invalid",
            ));
        }
        Ok(upload_id)
    }

    async fn abort_multipart(&self, key: &str, upload_id: &str) {
        let _ = self
            .send_signed(
                Method::DELETE,
                Some(key),
                &[("uploadId", upload_id)],
                &[],
                &[],
                64 * 1024,
            )
            .await;
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        bytes: &[u8],
    ) -> Result<String, NodError> {
        let part = part_number.to_string();
        let response = self
            .send_signed(
                Method::PUT,
                Some(key),
                &[("partNumber", part.as_str()), ("uploadId", upload_id)],
                &[],
                bytes,
                1024 * 1024,
            )
            .await?;
        if response.status != 200 && response.status != 201 {
            return Err(Self::parse_error(&response));
        }
        Self::required_etag(&response.headers)
    }

    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> Result<String, NodError> {
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (number, etag) in parts {
            xml.push_str(&format!(
                "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>",
                xml_escape(etag)
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");
        let response = self
            .send_signed(
                Method::POST,
                Some(key),
                &[("uploadId", upload_id)],
                &[("if-none-match", "*")],
                xml.as_bytes(),
                1024 * 1024,
            )
            .await?;
        if response.status == 412 || response.status == 409 {
            return Err(NodError::artifact(
                "cache.s3.conditional",
                "multipart complete observed an existing object",
            ));
        }
        if response.status != 200 {
            return Err(Self::parse_error(&response));
        }
        let body = String::from_utf8_lossy(&response.body);
        if let Some(etag) = extract_tag(&body, "ETag") {
            return validate_etag(&etag);
        }
        Self::required_etag(&response.headers)
    }

    async fn read_file_part(path: &Path, offset: u64, len: u64) -> Result<Vec<u8>, NodError> {
        let mut file = std::fs::File::open(path).map_err(|error| {
            NodError::artifact(
                "cache.io",
                format!("cannot open object source {}: {error}", path.display()),
            )
        })?;
        file.seek(SeekFrom::Start(offset)).map_err(|error| {
            NodError::artifact("cache.io", format!("cannot seek object source: {error}"))
        })?;
        let len = usize::try_from(len)
            .map_err(|_| NodError::artifact("cache.io", "multipart part exceeds usize"))?;
        let mut out = vec![0u8; len];
        file.read_exact(&mut out).map_err(|error| {
            NodError::artifact(
                "cache.io",
                format!("cannot read object source part: {error}"),
            )
        })?;
        Ok(out)
    }
}

#[derive(Debug, Clone)]
struct S3HttpResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn validate_etag(raw: &str) -> Result<String, NodError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ETAG_LEN
        || trimmed.chars().any(|character| character.is_control())
    {
        return Err(NodError::artifact(
            "cache.s3.invalid_response",
            "S3 returned an invalid ETag",
        ));
    }
    Ok(trimmed.to_string())
}

fn extract_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml_unescape(&xml[start..end]))
}

fn extract_all_tags(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(relative) = xml[cursor..].find(&open) {
        let start = cursor + relative + open.len();
        let Some(relative_end) = xml[start..].find(&close) else {
            break;
        };
        let end = start + relative_end;
        out.push(xml_unescape(&xml[start..end]));
        cursor = end + close.len();
    }
    out
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn xml_unescape(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[async_trait]
impl CacheObjectBackend for S3ObjectBackend {
    async fn put_bytes(&self, key: &str, bytes: &[u8]) -> Result<ObjectPutOutcome, NodError> {
        validate_object_key(key)?;
        let response = self
            .send_signed(
                Method::PUT,
                Some(key),
                &[],
                &[("if-none-match", "*")],
                bytes,
                1024 * 1024,
            )
            .await?;
        match response.status {
            200 | 201 | 204 => {
                let etag = Self::required_etag(&response.headers)?;
                if self.read_your_writes {
                    let meta = self
                        .confirm_read_your_writes(key, bytes.len() as u64, Some(&etag))
                        .await?;
                    return Ok(ObjectPutOutcome {
                        created: true,
                        etag: meta.etag,
                    });
                }
                Ok(ObjectPutOutcome {
                    created: true,
                    etag: Some(etag),
                })
            }
            409 | 412 => {
                let meta = self.head(key).await?.ok_or_else(|| {
                    NodError::artifact(
                        "cache.s3.conditional",
                        "conditional write was rejected but existing object is not visible",
                    )
                })?;
                if meta.size != bytes.len() as u64 {
                    return Err(NodError::artifact(
                        "cache.s3.conditional",
                        "existing object size differs from conditional write payload",
                    ));
                }
                Ok(ObjectPutOutcome {
                    created: false,
                    etag: meta.etag,
                })
            }
            _ => Err(Self::parse_error(&response)),
        }
    }

    async fn put_file(
        &self,
        key: &str,
        path: &Path,
        size: u64,
    ) -> Result<ObjectPutOutcome, NodError> {
        validate_object_key(key)?;
        if let Some(meta) = self.head(key).await? {
            return Ok(ObjectPutOutcome {
                created: false,
                etag: meta.etag,
            });
        }
        if size <= self.multipart_threshold {
            let bytes = tokio::fs::read(path).await.map_err(|error| {
                NodError::artifact(
                    "cache.io",
                    format!("cannot read object source {}: {error}", path.display()),
                )
            })?;
            if bytes.len() as u64 != size {
                return Err(NodError::artifact(
                    "cache.io",
                    "object source size changed before upload",
                ));
            }
            return self.put_bytes(key, &bytes).await;
        }
        let upload_id = self.initiate_multipart(key).await?;
        let mut parts = Vec::new();
        let mut offset = 0u64;
        let mut part_number = 1u32;
        while offset < size {
            let remaining = size - offset;
            let len = remaining.min(self.multipart_part_size);
            let bytes = match Self::read_file_part(path, offset, len).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    self.abort_multipart(key, &upload_id).await;
                    return Err(error);
                }
            };
            match self.upload_part(key, &upload_id, part_number, &bytes).await {
                Ok(etag) => {
                    parts.push((part_number, etag));
                    offset = offset.saturating_add(len);
                    part_number = part_number.saturating_add(1);
                }
                Err(error) => {
                    self.abort_multipart(key, &upload_id).await;
                    return Err(error);
                }
            }
        }
        let etag = match self.complete_multipart(key, &upload_id, &parts).await {
            Ok(etag) => etag,
            Err(error) => {
                self.abort_multipart(key, &upload_id).await;
                if matches!(error, NodError::Artifact { ref code, .. } if code == "cache.s3.conditional")
                {
                    if let Some(meta) = self.head(key).await? {
                        return Ok(ObjectPutOutcome {
                            created: false,
                            etag: meta.etag,
                        });
                    }
                }
                return Err(error);
            }
        };
        if self.read_your_writes {
            let meta = self
                .confirm_read_your_writes(key, size, Some(&etag))
                .await?;
            return Ok(ObjectPutOutcome {
                created: true,
                etag: meta.etag,
            });
        }
        Ok(ObjectPutOutcome {
            created: true,
            etag: Some(etag),
        })
    }

    async fn get_bytes(&self, key: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, NodError> {
        validate_object_key(key)?;
        let response = self
            .send_signed(Method::GET, Some(key), &[], &[], &[], max_bytes)
            .await?;
        match response.status {
            200 => Ok(Some(response.body)),
            404 => Ok(None),
            _ => Err(Self::parse_error(&response)),
        }
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>, NodError> {
        validate_object_key(key)?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset
            .checked_add(len)
            .and_then(|value| value.checked_sub(1))
            .ok_or_else(|| NodError::artifact("cache.io", "S3 range overflow"))?;
        let range = format!("bytes={offset}-{end}");
        let response = self
            .send_signed(
                Method::GET,
                Some(key),
                &[],
                &[("range", range.as_str())],
                &[],
                len.saturating_add(1024),
            )
            .await?;
        match response.status {
            206 => {
                if response.body.len() as u64 != len {
                    return Err(NodError::artifact(
                        "cache.s3.invalid_response",
                        "S3 ranged response length does not match requested range",
                    ));
                }
                Ok(response.body)
            }
            200 => {
                let start = usize::try_from(offset)
                    .map_err(|_| NodError::artifact("cache.io", "S3 range offset overflow"))?;
                let end_index = start
                    .checked_add(len as usize)
                    .ok_or_else(|| NodError::artifact("cache.io", "S3 range overflow"))?;
                if response.body.len() < end_index {
                    return Err(NodError::artifact(
                        "cache.s3.invalid_response",
                        "S3 full response is shorter than requested range",
                    ));
                }
                Ok(response.body[start..end_index].to_vec())
            }
            404 => Err(NodError::artifact(
                "cache.s3.not_found",
                "S3 object is missing",
            )),
            _ => Err(Self::parse_error(&response)),
        }
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>, NodError> {
        validate_object_key(key)?;
        let response = self
            .send_signed(Method::HEAD, Some(key), &[], &[], &[], 0)
            .await?;
        match response.status {
            200 => {
                let size = response
                    .headers
                    .get("content-length")
                    .and_then(|value| value.parse::<u64>().ok())
                    .ok_or_else(|| {
                        NodError::artifact(
                            "cache.s3.invalid_response",
                            "S3 HEAD response omitted Content-Length",
                        )
                    })?;
                let etag = Self::required_etag(&response.headers)?;
                Ok(Some(ObjectMeta {
                    size,
                    etag: Some(etag),
                }))
            }
            404 => Ok(None),
            _ => Err(Self::parse_error(&response)),
        }
    }

    async fn hash_object(&self, key: &str) -> Result<Option<(NixSha256, u64)>, NodError> {
        validate_object_key(key)?;
        let (url, canonical_uri) = self.origin.url_and_uri(Some(key), &[])?;
        let host = self.origin.host_header();
        let payload_hash = EMPTY_SHA256;
        let mut attempt = 0u32;
        loop {
            let now = chrono::Utc::now();
            let authorization =
                self.authorization("GET", &canonical_uri, &[], &host, payload_hash, &[], now)?;
            let builder = self
                .client
                .get(&url)
                .header("authorization", authorization)
                .header("x-amz-content-sha256", payload_hash)
                .header("x-amz-date", now.format("%Y%m%dT%H%M%SZ").to_string());
            let timeout = self.timeout;
            let result = tokio::time::timeout(timeout, async {
                let response = builder.send().await.map_err(|error| {
                    if error.is_timeout() {
                        NodError::timeout("cache S3 request timed out")
                    } else {
                        NodError::artifact(
                            "cache.s3.unavailable",
                            format!("S3 request failed: {error}"),
                        )
                    }
                })?;
                let status = response.status().as_u16();
                if status == 404 {
                    return Ok::<_, NodError>(None);
                }
                if status != 200 {
                    return Err(NodError::artifact(
                        "cache.s3.unavailable",
                        format!("S3 backend returned HTTP {status}"),
                    ));
                }
                let mut stream = response.bytes_stream();
                let mut hasher = Sha256::new();
                let mut total = 0u64;
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|error| {
                        NodError::artifact(
                            "cache.s3.unavailable",
                            format!("S3 response body failed: {error}"),
                        )
                    })?;
                    hasher.update(&chunk);
                    total = total.saturating_add(chunk.len() as u64);
                }
                let digest = hasher.finalize();
                let mut bytes = [0u8; 32];
                bytes.copy_from_slice(&digest);
                Ok(Some((NixSha256::from_bytes(bytes), total)))
            })
            .await
            .map_err(|_| NodError::timeout("cache S3 request timed out"))?;
            match result {
                Ok(value) => return Ok(value),
                Err(error) => {
                    let retryable = match &error {
                        NodError::Timeout { .. } => true,
                        NodError::Artifact { code, .. } => code == "cache.s3.unavailable",
                        _ => false,
                    };
                    if retryable && attempt < self.max_retries {
                        self.sleep_backoff(attempt).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }

    async fn delete(&self, key: &str) -> Result<bool, NodError> {
        validate_object_key(key)?;
        if self.head(key).await?.is_none() {
            return Ok(false);
        }
        let response = self
            .send_signed(Method::DELETE, Some(key), &[], &[], &[], 1024 * 1024)
            .await?;
        match response.status {
            200 | 204 => Ok(true),
            404 => Ok(false),
            _ => Err(Self::parse_error(&response)),
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, NodError> {
        let full_prefix = format!("{}{}", self.origin.prefix, prefix);
        let mut keys = std::collections::BTreeSet::new();
        let mut continuation: Option<String> = None;
        let mut pages = 0u32;
        loop {
            pages = pages.saturating_add(1);
            if pages > 10_000 {
                return Err(NodError::artifact(
                    "cache.s3.invalid_response",
                    "S3 listing exceeded page bound",
                ));
            }
            let mut query: Vec<(&str, &str)> =
                vec![("list-type", "2"), ("prefix", full_prefix.as_str())];
            if let Some(token) = continuation.as_deref() {
                query.push(("continuation-token", token));
            }
            let response = self
                .send_signed(Method::GET, None, &query, &[], &[], 16 * 1024 * 1024)
                .await?;
            if response.status != 200 {
                return Err(Self::parse_error(&response));
            }
            let xml = String::from_utf8(response.body).map_err(|_| {
                NodError::artifact(
                    "cache.s3.invalid_response",
                    "S3 list response is not valid UTF-8 XML",
                )
            })?;
            for key in extract_all_tags(&xml, "Key") {
                if !key.starts_with(&self.origin.prefix) {
                    return Err(NodError::artifact(
                        "cache.s3.invalid_response",
                        "S3 list response returned a key outside the configured prefix",
                    ));
                }
                let relative = key.strip_prefix(&self.origin.prefix).unwrap_or_default();
                if !relative.is_empty() {
                    keys.insert(relative.to_string());
                }
            }
            let truncated = extract_tag(&xml, "IsTruncated")
                .map(|value| value.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            if !truncated {
                break;
            }
            let next = extract_tag(&xml, "NextContinuationToken").ok_or_else(|| {
                NodError::artifact(
                    "cache.s3.invalid_response",
                    "truncated S3 list response omitted NextContinuationToken",
                )
            })?;
            if continuation.as_deref() == Some(next.as_str()) {
                return Err(NodError::artifact(
                    "cache.s3.invalid_response",
                    "S3 listing returned a repeating continuation token",
                ));
            }
            continuation = Some(next);
        }
        Ok(keys.into_iter().collect())
    }
}
