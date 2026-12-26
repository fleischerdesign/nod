//! Opt-in HTTP Nix binary-cache frontend.
//!
//! Off by default; when explicitly enabled it binds the configured `IP:port`
//! and serves `/nix-cache-info`, `/<hash>.narinfo`, GET/HEAD/Range on
//! `nar/<file>`, and the Nix write flow (`PUT nar/<file>` staging followed by
//! `PUT <hash>.narinfo` atomic commit with verification, signing, conflict
//! handling, idempotency and cleanup).

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{
    ACCEPT_RANGES, AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    RANGE, RETRY_AFTER, WWW_AUTHENTICATE,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use base64::Engine as _;
use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::sync::{watch, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use uuid::Uuid;

use nod_application::cache::{CacheOperationContext, CachePushRequest, CacheService};
use nod_domain::actor::Actor;
use nod_domain::agent::verify_token_hash;
use nod_domain::cache::config::CacheHttpReadPolicy;
use nod_domain::cache::model::{CacheCompression, CacheNamespace, StorePathProvenance};
use nod_domain::cache::nix::{validate_relative_nar_url, NarInfo, NixCacheInfo, NixSha256};
use nod_domain::errors::NodError;
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::agent_store::AgentCredentialStorePort;
use nod_domain::ports::cache::CacheStoragePort;

const NIX_BASE32: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
const STREAM_BLOCK: usize = 64 * 1024;

/// Credential kind in the HTTP auth file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpCredentialKind {
    /// HTTP Basic auth (`username` + `password`).
    Basic,
    /// `Authorization: Bearer <token>`.
    Bearer,
}

/// Permission attached to an HTTP credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpPermission {
    /// Read-only access (`GET`/`HEAD`).
    Read,
    /// Write access (`PUT`); implicitly allows reads.
    Write,
}

/// One credential entry in the hashed auth file (no plaintext secrets).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpCredential {
    /// Name or username (bounded token).
    pub name: String,
    /// Credential kind.
    pub kind: HttpCredentialKind,
    /// SHA-256 hash of the secret (`sha256:<64 lowercase hex>`).
    pub secret_hash: String,
    /// Namespaces this credential may access.
    pub namespaces: Vec<String>,
    /// Permissions (`read`, `write`).
    pub permissions: Vec<HttpPermission>,
}

impl HttpCredential {
    fn validate(&self) -> Result<(), NodError> {
        validate_auth_name(&self.name)?;
        validate_secret_hash(&self.secret_hash)?;
        if self.namespaces.is_empty() {
            return Err(NodError::config(
                "HTTP credential namespaces must not be empty",
            ));
        }
        let mut seen = BTreeSet::new();
        for namespace in &self.namespaces {
            CacheNamespace::parse(namespace).map_err(|error| {
                NodError::config(format!("invalid HTTP credential namespace: {error}"))
            })?;
            if !seen.insert(namespace.as_str()) {
                return Err(NodError::config(
                    "HTTP credential namespaces contain duplicates",
                ));
            }
        }
        if self.permissions.is_empty() {
            return Err(NodError::config(
                "HTTP credential permissions must not be empty",
            ));
        }
        Ok(())
    }

    fn allows(&self, namespace: &CacheNamespace, write: bool) -> bool {
        if !self
            .namespaces
            .iter()
            .any(|value| value == namespace.as_str())
        {
            return false;
        }
        let can_write = self.permissions.contains(&HttpPermission::Write);
        let can_read = can_write || self.permissions.contains(&HttpPermission::Read);
        if write {
            can_write
        } else {
            can_read
        }
    }
}

fn validate_auth_name(name: &str) -> Result<(), NodError> {
    if name.is_empty()
        || name.len() > 64
        || name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == ':')
    {
        return Err(NodError::config(
            "HTTP credential name must be a bounded token without `:` or whitespace",
        ));
    }
    Ok(())
}

fn validate_secret_hash(hash: &str) -> Result<(), NodError> {
    let Some(hex) = hash.strip_prefix("sha256:") else {
        return Err(NodError::config(
            "HTTP credential secret_hash must start with `sha256:`",
        ));
    };
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(NodError::config(
            "HTTP credential secret_hash must be 64 lowercase hex chars",
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthFile {
    version: u32,
    credentials: Vec<HttpCredential>,
}

/// Loaded HTTP auth configuration.
#[derive(Clone, Default)]
pub struct HttpAuthConfig {
    credentials: Vec<HttpCredential>,
    allow_agent_tokens: bool,
    agent_store: Option<Arc<dyn AgentCredentialStorePort>>,
}

impl std::fmt::Debug for HttpAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpAuthConfig")
            .field("credentials", &self.credentials.len())
            .field("allow_agent_tokens", &self.allow_agent_tokens)
            .field("has_agent_store", &self.agent_store.is_some())
            .finish()
    }
}

impl HttpAuthConfig {
    /// Builds auth config from explicit credentials (tests/embedding).
    pub fn new(
        credentials: Vec<HttpCredential>,
        allow_agent_tokens: bool,
        agent_store: Option<Arc<dyn AgentCredentialStorePort>>,
    ) -> Result<Self, NodError> {
        for credential in &credentials {
            credential.validate()?;
        }
        Ok(Self {
            credentials,
            allow_agent_tokens,
            agent_store,
        })
    }

    /// Loads auth config from an optional JSON file (mode 0600 on Unix) and
    /// optional agent credential store.
    pub fn load(
        auth_file: Option<&Path>,
        allow_agent_tokens: bool,
        agent_store: Option<Arc<dyn AgentCredentialStorePort>>,
    ) -> Result<Self, NodError> {
        let Some(path) = auth_file else {
            return Self::new(Vec::new(), allow_agent_tokens, agent_store);
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = std::fs::metadata(path).map_err(|error| {
                NodError::config(format!(
                    "cannot read HTTP auth file {}: {error}",
                    path.display()
                ))
            })?;
            if !metadata.is_file() {
                return Err(NodError::config(format!(
                    "HTTP auth file {} is not a regular file",
                    path.display()
                )));
            }
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(NodError::config(format!(
                    "HTTP auth file {} must have mode 0600",
                    path.display()
                )));
            }
        }
        let raw = std::fs::read_to_string(path).map_err(|error| {
            NodError::config(format!(
                "cannot read HTTP auth file {}: {error}",
                path.display()
            ))
        })?;
        let file: AuthFile = serde_json::from_str(&raw).map_err(|error| {
            NodError::config(format!(
                "invalid HTTP auth file {}: {error}",
                path.display()
            ))
        })?;
        if file.version != 1 {
            return Err(NodError::config(format!(
                "unsupported HTTP auth file version {}",
                file.version
            )));
        }
        Self::new(file.credentials, allow_agent_tokens, agent_store)
    }

    fn basic_authorize(
        &self,
        username: &str,
        password: &str,
        namespace: &CacheNamespace,
        write: bool,
    ) -> Result<HttpAuthContext, AuthFailure> {
        for credential in &self.credentials {
            if credential.kind != HttpCredentialKind::Basic || credential.name != username {
                continue;
            }
            if verify_token_hash(password, &credential.secret_hash) {
                if credential.allows(namespace, write) {
                    return Ok(HttpAuthContext {
                        name: credential.name.clone(),
                        actor: Actor {
                            uid: 65534,
                            user: credential.name.clone(),
                            groups: Vec::new(),
                            agent: None,
                        },
                    });
                }
                return Err(AuthFailure::Forbidden);
            }
        }
        Err(AuthFailure::Unauthorized)
    }

    async fn bearer_authorize(
        &self,
        token: &str,
        namespace: &CacheNamespace,
        write: bool,
    ) -> Result<HttpAuthContext, AuthFailure> {
        for credential in &self.credentials {
            if credential.kind != HttpCredentialKind::Bearer {
                continue;
            }
            if verify_token_hash(token, &credential.secret_hash) {
                if credential.allows(namespace, write) {
                    return Ok(HttpAuthContext {
                        name: credential.name.clone(),
                        actor: Actor {
                            uid: 65534,
                            user: credential.name.clone(),
                            groups: Vec::new(),
                            agent: Some(credential.name.clone()),
                        },
                    });
                }
                return Err(AuthFailure::Forbidden);
            }
        }
        if self.allow_agent_tokens {
            if let Some(store) = &self.agent_store {
                match store.resolve_token(token).await {
                    Ok(agent) if agent.revoked_at.is_none() => {
                        return Ok(HttpAuthContext {
                            name: agent.agent.clone(),
                            actor: Actor {
                                uid: 65534,
                                user: agent.agent.clone(),
                                groups: Vec::new(),
                                agent: Some(agent.agent),
                            },
                        });
                    }
                    _ => {}
                }
            }
        }
        Err(AuthFailure::Unauthorized)
    }
}

#[derive(Debug, Clone)]
struct HttpAuthContext {
    name: String,
    actor: Actor,
}

enum AuthFailure {
    Unauthorized,
    Forbidden,
}

/// Runtime configuration for the HTTP binary-cache server.
#[derive(Debug, Clone)]
pub struct HttpCacheServerConfig {
    /// Explicit bind address.
    pub listen: SocketAddr,
    /// Namespace served by this listener.
    pub namespace: CacheNamespace,
    /// Read auth policy.
    pub read_policy: CacheHttpReadPolicy,
    /// `nix-cache-info` priority.
    pub priority: i32,
    /// Maximum request body bytes.
    pub max_body_bytes: u64,
    /// Global requests/second limit (0 = disabled).
    pub rate_limit_per_sec: u32,
    /// Maximum concurrent requests.
    pub max_concurrent_requests: u32,
    /// Staging TTL.
    pub staging_ttl_secs: u64,
}

impl HttpCacheServerConfig {
    /// Builds HTTP server configuration from a parsed node config.
    pub fn from_node_config(config: &NodeConfig) -> Result<Self, NodError> {
        config.cache.validate()?;
        if !config.cache.enabled {
            return Err(NodError::config("cache is disabled"));
        }
        if !config.cache.http.enabled {
            return Err(NodError::config("cache.http is disabled"));
        }
        let listen = config
            .cache
            .http
            .socket_addr()?
            .ok_or_else(|| NodError::config("cache.http.listen is required"))?;
        Ok(Self {
            listen,
            namespace: config.cache.parsed_namespace()?,
            read_policy: config.cache.http.read_policy,
            priority: config.cache.http.priority,
            max_body_bytes: config.cache.http.max_body_bytes,
            rate_limit_per_sec: config.cache.http.rate_limit_per_sec,
            max_concurrent_requests: config.cache.http.max_concurrent_requests,
            staging_ttl_secs: config.cache.http.staging_ttl_secs,
        })
    }
}

struct StagedUpload {
    path: PathBuf,
    file_hash: NixSha256,
    file_size: u64,
    created_at: Instant,
    url: String,
}

struct RateLimiter {
    per_second: u32,
    state: Mutex<(f64, Instant)>,
}

impl RateLimiter {
    fn new(per_second: u32) -> Self {
        Self {
            per_second,
            state: Mutex::new((per_second as f64, Instant::now())),
        }
    }

    async fn check(&self) -> bool {
        if self.per_second == 0 {
            return true;
        }
        let mut state = self.state.lock().await;
        let now = Instant::now();
        let elapsed = now.duration_since(state.1).as_secs_f64();
        state.1 = now;
        let cap = self.per_second as f64;
        state.0 = (state.0 + elapsed * cap).min(cap);
        if state.0 >= 1.0 {
            state.0 -= 1.0;
            true
        } else {
            false
        }
    }
}

struct HttpState {
    config: HttpCacheServerConfig,
    service: Arc<CacheService>,
    storage: Arc<dyn CacheStoragePort>,
    auth: HttpAuthConfig,
    semaphore: Arc<Semaphore>,
    rate_limiter: RateLimiter,
    staging: Mutex<HashMap<String, StagedUpload>>,
}

impl HttpState {
    async fn cleanup_stale_staging(&self) {
        let ttl = Duration::from_secs(self.config.staging_ttl_secs);
        let mut staging = self.staging.lock().await;
        let now = Instant::now();
        let stale: Vec<String> = staging
            .iter()
            .filter(|(_, entry)| now.duration_since(entry.created_at) >= ttl)
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            if let Some(entry) = staging.remove(&key) {
                let _ = tokio::fs::remove_file(&entry.path).await;
            }
        }
    }

    async fn cleanup_all_staging(&self) {
        let mut staging = self.staging.lock().await;
        for (_, entry) in staging.drain() {
            let _ = tokio::fs::remove_file(&entry.path).await;
        }
    }

    async fn authorize(
        &self,
        headers: &HeaderMap,
        write: bool,
    ) -> Result<Option<HttpAuthContext>, AuthFailure> {
        let requires_auth = write || self.config.read_policy == CacheHttpReadPolicy::Authenticated;
        let header = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok());
        let Some(value) = header else {
            if requires_auth {
                return Err(AuthFailure::Unauthorized);
            }
            return Ok(None);
        };
        let value = value.trim();
        if let Some(encoded) = value.strip_prefix("Basic ") {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .map_err(|_| AuthFailure::Unauthorized)?;
            let decoded = String::from_utf8(decoded).map_err(|_| AuthFailure::Unauthorized)?;
            let (username, password) = decoded.split_once(':').ok_or(AuthFailure::Unauthorized)?;
            let context =
                self.auth
                    .basic_authorize(username, password, &self.config.namespace, write)?;
            return Ok(Some(context));
        }
        if let Some(token) = value.strip_prefix("Bearer ") {
            let context = self
                .auth
                .bearer_authorize(token.trim(), &self.config.namespace, write)
                .await?;
            return Ok(Some(context));
        }
        if requires_auth {
            Err(AuthFailure::Unauthorized)
        } else {
            Ok(None)
        }
    }

    async fn acquire(&self) -> Result<OwnedSemaphorePermit, Response> {
        if !self.rate_limiter.check().await {
            let mut response = plain_response(StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded");
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("1"));
            return Err(response);
        }
        self.semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| plain_response(StatusCode::SERVICE_UNAVAILABLE, "busy"))
    }
}

fn plain_response(status: StatusCode, body: &'static str) -> Response {
    let mut response = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(CONTENT_LENGTH, body.len().to_string())
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()));
    if status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"nod-cache\""),
        );
    }
    response
}

fn auth_failure_response(failure: AuthFailure) -> Response {
    match failure {
        AuthFailure::Unauthorized => plain_response(StatusCode::UNAUTHORIZED, "unauthorized"),
        AuthFailure::Forbidden => plain_response(StatusCode::FORBIDDEN, "forbidden"),
    }
}

fn error_response(error: &NodError) -> Response {
    let message = error.to_string().to_ascii_lowercase();
    let status = match error {
        NodError::Artifact { code, .. } => {
            if code.contains("conflict") {
                StatusCode::CONFLICT
            } else if code.contains("trust") {
                StatusCode::FORBIDDEN
            } else if code.contains("not_found") || code == "cache.namespace" {
                StatusCode::NOT_FOUND
            } else if code.contains("proof_of_possession") || code.contains("upload_txn") {
                StatusCode::CONFLICT
            } else if message.contains("quota") {
                StatusCode::INSUFFICIENT_STORAGE
            } else if code.contains("limit") {
                StatusCode::PAYLOAD_TOO_LARGE
            } else if code.contains("hash_mismatch")
                || code.contains("invalid")
                || code.contains("path")
                || code.contains("upload")
            {
                StatusCode::BAD_REQUEST
            } else if code.contains("unavailable") {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
        NodError::Config { .. } => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let body = match status {
        StatusCode::CONFLICT => "conflict",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "not found",
        StatusCode::BAD_REQUEST => "bad request",
        StatusCode::INSUFFICIENT_STORAGE => "insufficient storage",
        StatusCode::PAYLOAD_TOO_LARGE => "payload too large",
        StatusCode::SERVICE_UNAVAILABLE => "unavailable",
        _ => "internal error",
    };
    tracing::warn!(status = status.as_u16(), "cache HTTP request failed");
    plain_response(status, body)
}

fn context_for(auth: Option<&HttpAuthContext>, headers: &HeaderMap) -> CacheOperationContext {
    let correlation = headers
        .get("x-correlation-id")
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
                .take(64)
                .collect::<String>()
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let mut context = CacheOperationContext::system(Some(correlation));
    if let Some(auth) = auth {
        context.actor = Some(auth.actor.clone());
        context.actor_label = Some(auth.name.clone());
    }
    context
}

fn valid_store_hash(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| NIX_BASE32.contains(&byte))
}

fn read_compression_query(
    query: &HashMap<String, String>,
) -> Result<Option<CacheCompression>, Response> {
    match query.get("compression").map(String::as_str) {
        None => Ok(None),
        Some(value) => CacheCompression::parse(value)
            .map(Some)
            .map_err(|_| plain_response(StatusCode::BAD_REQUEST, "invalid compression")),
    }
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn read_body_limited(body: Body, max_bytes: u64) -> Result<(Vec<u8>, u64), Response> {
    let mut stream = body.into_data_stream();
    let mut data = Vec::new();
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|_| plain_response(StatusCode::BAD_REQUEST, "body read failed"))?;
        total = total.saturating_add(chunk.len() as u64);
        if total > max_bytes {
            return Err(plain_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload too large",
            ));
        }
        data.extend_from_slice(&chunk);
    }
    Ok((data, total))
}

async fn stream_stage_body(
    body: Body,
    path: &Path,
    max_bytes: u64,
) -> Result<(NixSha256, u64), Response> {
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|_| plain_response(StatusCode::INTERNAL_SERVER_ERROR, "staging failed"))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|_| plain_response(StatusCode::BAD_REQUEST, "body read failed"))?;
        total = total.saturating_add(chunk.len() as u64);
        if total > max_bytes {
            let _ = tokio::fs::remove_file(path).await;
            return Err(plain_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload too large",
            ));
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|_| plain_response(StatusCode::INTERNAL_SERVER_ERROR, "staging failed"))?;
    }
    file.flush()
        .await
        .map_err(|_| plain_response(StatusCode::INTERNAL_SERVER_ERROR, "staging failed"))?;
    file.sync_all()
        .await
        .map_err(|_| plain_response(StatusCode::INTERNAL_SERVER_ERROR, "staging failed"))?;
    let digest = hasher.finalize();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    Ok((NixSha256::from_bytes(bytes), total))
}

async fn handle_cache_info(
    State(state): State<Arc<HttpState>>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let _permit = match state.acquire().await {
        Ok(permit) => permit,
        Err(response) => return response,
    };
    if let Err(failure) = state.authorize(&headers, false).await {
        return auth_failure_response(failure);
    }
    if method != Method::GET && method != Method::HEAD {
        return method_not_allowed();
    }
    let info = NixCacheInfo {
        store_dir: nod_domain::cache::NIX_STORE_DIR.to_string(),
        want_mass_query: true,
        priority: state.config.priority,
    };
    let body = match info.render() {
        Ok(body) => body,
        Err(_) => return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    };
    let bytes = body.len();
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/x-nix-cache-info")
        .header(CONTENT_LENGTH, bytes.to_string())
        .header(CACHE_CONTROL, "public, max-age=3600")
        .body(if method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(body)
        })
        .unwrap_or_else(|_| Response::new(Body::empty()));
    if method == Method::HEAD {
        response.headers_mut().insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&bytes.to_string()).unwrap(),
        );
    }
    response
}

async fn handle_narinfo(
    State(state): State<Arc<HttpState>>,
    AxumPath(file): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    let _permit = match state.acquire().await {
        Ok(permit) => permit,
        Err(response) => return response,
    };
    state.cleanup_stale_staging().await;
    let Some(store_hash) = file.strip_suffix(".narinfo") else {
        return plain_response(StatusCode::NOT_FOUND, "not found");
    };
    if !valid_store_hash(store_hash) {
        return plain_response(StatusCode::NOT_FOUND, "not found");
    }
    match method {
        Method::GET | Method::HEAD => {
            let auth = match state.authorize(&headers, false).await {
                Ok(auth) => auth,
                Err(failure) => return auth_failure_response(failure),
            };
            let compression = match read_compression_query(&query) {
                Ok(value) => value,
                Err(response) => return response,
            };
            let context = context_for(auth.as_ref(), &headers);
            let result = state
                .service
                .resolve_narinfo(&state.config.namespace, store_hash, compression, &context)
                .await;
            match result {
                Ok(Some((info, _variant))) => {
                    let rendered = info.render();
                    let bytes = rendered.len() as u64;
                    let _ = state
                        .service
                        .record_served(
                            &state.config.namespace,
                            if method == Method::GET { bytes } else { 0 },
                            true,
                            &context,
                        )
                        .await;
                    let mut response = Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, "text/x-nix-narinfo")
                        .header(CONTENT_LENGTH, rendered.len().to_string())
                        .header(CACHE_CONTROL, "public, max-age=31536000, immutable")
                        .body(if method == Method::HEAD {
                            Body::empty()
                        } else {
                            Body::from(rendered)
                        })
                        .unwrap_or_else(|_| Response::new(Body::empty()));
                    if method == Method::HEAD {
                        response.headers_mut().insert(
                            CONTENT_LENGTH,
                            HeaderValue::from_str(&bytes.to_string()).unwrap(),
                        );
                    }
                    response
                }
                Ok(None) => {
                    let _ = state
                        .service
                        .record_served(&state.config.namespace, 0, false, &context)
                        .await;
                    plain_response(StatusCode::NOT_FOUND, "not found")
                }
                Err(error) => error_response(&error),
            }
        }
        Method::PUT => {
            let auth = match state.authorize(&headers, true).await {
                Ok(auth) => auth,
                Err(failure) => return auth_failure_response(failure),
            };
            if let Some(length) = headers
                .get(CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
            {
                if length > state.service.options().limits.max_narinfo_bytes as u64 {
                    return plain_response(StatusCode::PAYLOAD_TOO_LARGE, "payload too large");
                }
            }
            let (body_bytes, _) = match read_body_limited(
                body,
                state.service.options().limits.max_narinfo_bytes as u64,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => return response,
            };
            let text = match String::from_utf8(body_bytes) {
                Ok(text) => text,
                Err(_) => return plain_response(StatusCode::BAD_REQUEST, "bad request"),
            };
            let info = match NarInfo::parse(&text, &state.service.options().limits) {
                Ok(info) => info,
                Err(error) => {
                    return error_response(&NodError::from(error));
                }
            };
            let parsed_hash = match info.store_path_hash() {
                Ok(hash) => hash.to_string(),
                Err(_) => return plain_response(StatusCode::BAD_REQUEST, "bad request"),
            };
            if parsed_hash != store_hash {
                return plain_response(StatusCode::BAD_REQUEST, "store path hash mismatch");
            }
            let url = match validate_relative_nar_url(&info.url) {
                Ok(_) => info.url.clone(),
                Err(_) => return plain_response(StatusCode::BAD_REQUEST, "bad request"),
            };
            let deriver = match info.deriver_store_path() {
                Ok(deriver) => deriver,
                Err(_) => return plain_response(StatusCode::BAD_REQUEST, "bad request"),
            };
            let context = context_for(auth.as_ref(), &headers);
            let staged = {
                let mut staging = state.staging.lock().await;
                staging.remove(&url)
            };
            let staged = match staged {
                Some(entry) => entry,
                None => {
                    // Idempotent metadata-only retry for an already active
                    // identical path.
                    if let Ok(Some(existing)) = state
                        .service
                        .ports()
                        .index
                        .get_store_path(&state.config.namespace, &info.store_path)
                        .await
                    {
                        let same = existing.manifest.nar_hash == info.nar_hash
                            && existing.manifest.nar_size == info.nar_size
                            && existing.manifest.reference_basenames().ok()
                                == Some(info.references.clone())
                            && existing.manifest.deriver == deriver;
                        if same {
                            let _ = state
                                .service
                                .record_served(&state.config.namespace, 0, true, &context)
                                .await;
                            return Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::empty())
                                .unwrap_or_else(|_| Response::new(Body::empty()));
                        }
                    }
                    return plain_response(StatusCode::CONFLICT, "NAR not staged");
                }
            };
            let _guard = TempFileGuard::new(staged.path.clone());
            if staged.file_hash != info.file_hash || staged.file_size != info.file_size {
                return plain_response(StatusCode::BAD_REQUEST, "file hash mismatch");
            }
            let references: Vec<String> = info
                .references
                .iter()
                .map(|base| format!("/nix/store/{base}"))
                .collect();
            let request = CachePushRequest {
                namespace: state.config.namespace.clone(),
                store_path: info.store_path.clone(),
                nar_path: staged.path.clone(),
                source_compression: info.compression,
                source_file_hash: Some(info.file_hash),
                source_file_size: Some(info.file_size),
                expected_nar_hash: Some(info.nar_hash),
                expected_nar_size: Some(info.nar_size),
                references,
                deriver: deriver.clone(),
                ca: info.ca.clone(),
                sigs: info.sigs.clone(),
                provenance: StorePathProvenance {
                    builder_node_id: None,
                    builder: None,
                    derivation: deriver,
                    inputs_hash: None,
                    built_at: None,
                    source: Some("http".into()),
                    metadata: Default::default(),
                },
                context,
            };
            match state.service.push_nar(request).await {
                Ok(_report) => Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::empty())
                    .unwrap_or_else(|_| Response::new(Body::empty())),
                Err(error) => error_response(&error),
            }
        }
        _ => method_not_allowed(),
    }
}

fn method_not_allowed() -> Response {
    plain_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
}

struct ParsedRange {
    start: u64,
    end: u64,
}

fn parse_range(header: &str, total: u64) -> Result<ParsedRange, ()> {
    if total == 0 {
        return Err(());
    }
    let value = header.trim();
    let Some(spec) = value.strip_prefix("bytes=") else {
        return Err(());
    };
    if spec.contains(',') {
        return Err(());
    }
    let (start_raw, end_raw) = spec.split_once('-').ok_or(())?;
    if start_raw.is_empty() {
        let suffix = end_raw.parse::<u64>().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        let start = total.saturating_sub(suffix);
        return Ok(ParsedRange {
            start,
            end: total - 1,
        });
    }
    let start = start_raw.parse::<u64>().map_err(|_| ())?;
    if start >= total {
        return Err(());
    }
    let end = if end_raw.is_empty() {
        total - 1
    } else {
        let end = end_raw.parse::<u64>().map_err(|_| ())?;
        if end < start {
            return Err(());
        }
        end.min(total - 1)
    };
    Ok(ParsedRange { start, end })
}

fn file_stream_body(file: tokio::fs::File, len: u64) -> Body {
    let stream =
        futures_util::stream::unfold((file, len), |(mut file, mut remaining)| async move {
            if remaining == 0 {
                return None;
            }
            let want = remaining.min(STREAM_BLOCK as u64) as usize;
            let mut buffer = vec![0u8; want];
            match file.read(&mut buffer).await {
                Ok(0) => None,
                Ok(read) => {
                    remaining -= read as u64;
                    buffer.truncate(read);
                    Some((Ok(Bytes::from(buffer)), (file, remaining)))
                }
                Err(error) => Some((Err(error), (file, remaining))),
            }
        });
    Body::from_stream(stream)
}

async fn handle_nar(
    State(state): State<Arc<HttpState>>,
    AxumPath(file): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let _permit = match state.acquire().await {
        Ok(permit) => permit,
        Err(response) => return response,
    };
    state.cleanup_stale_staging().await;
    let url = format!("nar/{file}");
    if validate_relative_nar_url(&url).is_err() {
        return plain_response(StatusCode::NOT_FOUND, "not found");
    }
    match method {
        Method::GET | Method::HEAD => {
            let auth = match state.authorize(&headers, false).await {
                Ok(auth) => auth,
                Err(failure) => return auth_failure_response(failure),
            };
            let context = context_for(auth.as_ref(), &headers);
            let variant = match state
                .service
                .ports()
                .index
                .get_variant_by_url(&state.config.namespace, &url)
                .await
            {
                Ok(Some(variant)) => variant,
                Ok(None) => {
                    let _ = state
                        .service
                        .record_served(&state.config.namespace, 0, false, &context)
                        .await;
                    return plain_response(StatusCode::NOT_FOUND, "not found");
                }
                Err(error) => return error_response(&error),
            };
            let local_path = state
                .storage
                .variant_local_path(&state.config.namespace, &variant);
            let total = match &local_path {
                Some(path) => match tokio::fs::metadata(path).await {
                    Ok(metadata) => metadata.len(),
                    Err(_) => return plain_response(StatusCode::NOT_FOUND, "not found"),
                },
                None => match state
                    .storage
                    .variant_size(&state.config.namespace, &variant)
                    .await
                {
                    Ok(Some(size)) if size > 0 => size,
                    Ok(_) => return plain_response(StatusCode::NOT_FOUND, "not found"),
                    Err(error) => return error_response(&error),
                },
            };
            let range_header = headers.get(RANGE).and_then(|value| value.to_str().ok());
            let (status, start, len, content_range) = if let Some(range_header) = range_header {
                match parse_range(range_header, total) {
                    Ok(range) => {
                        let len = range.end - range.start + 1;
                        (
                            StatusCode::PARTIAL_CONTENT,
                            range.start,
                            len,
                            Some(format!("bytes {}-{}/{}", range.start, range.end, total)),
                        )
                    }
                    Err(()) => {
                        let mut response = plain_response(
                            StatusCode::RANGE_NOT_SATISFIABLE,
                            "range not satisfiable",
                        );
                        response.headers_mut().insert(
                            CONTENT_RANGE,
                            HeaderValue::from_str(&format!("bytes */{total}"))
                                .unwrap_or_else(|_| HeaderValue::from_static("bytes */0")),
                        );
                        return response;
                    }
                }
            } else {
                (StatusCode::OK, 0, total, None)
            };
            let mut builder = Response::builder()
                .status(status)
                .header(CONTENT_TYPE, variant.compression.content_type())
                .header(CONTENT_LENGTH, len.to_string())
                .header(ACCEPT_RANGES, "bytes")
                .header(ETAG, format!("\"{}\"", variant.file_hash.to_narinfo()))
                .header(CACHE_CONTROL, "public, max-age=31536000, immutable");
            if let Some(content_range) = &content_range {
                builder = builder.header(CONTENT_RANGE, content_range.clone());
            }
            let response_body = if method == Method::HEAD {
                Body::empty()
            } else if let Some(path) = &local_path {
                match tokio::fs::File::open(path).await {
                    Ok(mut file) => {
                        if file.seek(SeekFrom::Start(start)).await.is_err() {
                            return plain_response(StatusCode::NOT_FOUND, "not found");
                        }
                        file_stream_body(file, len)
                    }
                    Err(_) => {
                        return plain_response(StatusCode::NOT_FOUND, "not found");
                    }
                }
            } else {
                let storage = state.storage.clone();
                let namespace = state.config.namespace.clone();
                let stream_variant = variant.clone();
                let stream = futures_util::stream::unfold(
                    (storage, namespace, stream_variant, start, len),
                    |(storage, namespace, variant, offset, remaining)| async move {
                        if remaining == 0 {
                            return None;
                        }
                        let want = remaining.min(STREAM_BLOCK as u64);
                        match storage
                            .read_variant_range(&namespace, &variant, offset, want)
                            .await
                        {
                            Ok(bytes) => {
                                let next_offset = offset.saturating_add(bytes.len() as u64);
                                let next_remaining = remaining.saturating_sub(bytes.len() as u64);
                                Some((
                                    Ok::<Bytes, std::io::Error>(Bytes::from(bytes)),
                                    (storage, namespace, variant, next_offset, next_remaining),
                                ))
                            }
                            Err(error) => Some((
                                Err(std::io::Error::other(error.to_string())),
                                (storage, namespace, variant, offset, 0),
                            )),
                        }
                    },
                );
                Body::from_stream(stream)
            };
            let _ = state
                .service
                .record_served(
                    &state.config.namespace,
                    if method == Method::GET { len } else { 0 },
                    true,
                    &context,
                )
                .await;
            builder
                .body(response_body)
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }
        Method::PUT => {
            let auth = match state.authorize(&headers, true).await {
                Ok(auth) => auth,
                Err(failure) => return auth_failure_response(failure),
            };
            let _ = auth;
            if let Some(length) = headers
                .get(CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
            {
                if length > state.config.max_body_bytes {
                    return plain_response(StatusCode::PAYLOAD_TOO_LARGE, "payload too large");
                }
            }
            let temp_path = match state.storage.create_temp_file("upload").await {
                Ok(path) => path,
                Err(error) => return error_response(&error),
            };
            let mut guard = TempFileGuard::new(temp_path.clone());
            let (file_hash, file_size) =
                match stream_stage_body(body, &temp_path, state.config.max_body_bytes).await {
                    Ok(value) => value,
                    Err(response) => return response,
                };
            let staged = StagedUpload {
                path: temp_path,
                file_hash,
                file_size,
                created_at: Instant::now(),
                url,
            };
            let mut staging = state.staging.lock().await;
            if let Some(old) = staging.insert(staged.url.clone(), staged) {
                let _ = tokio::fs::remove_file(&old.path).await;
            }
            guard.disarm();
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::empty())
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }
        _ => method_not_allowed(),
    }
}

async fn fallback_handler() -> Response {
    plain_response(StatusCode::NOT_FOUND, "not found")
}

/// Running HTTP binary-cache server.
pub struct HttpBinaryCacheServer {
    local_addr: SocketAddr,
    shutdown: watch::Sender<bool>,
    join: Option<JoinHandle<()>>,
    state: Arc<HttpState>,
}

impl HttpBinaryCacheServer {
    /// Binds the listener and starts serving in the background.
    pub async fn start(
        config: HttpCacheServerConfig,
        service: Arc<CacheService>,
        storage: Arc<dyn CacheStoragePort>,
        auth: HttpAuthConfig,
    ) -> Result<Self, NodError> {
        let listener = tokio::net::TcpListener::bind(config.listen)
            .await
            .map_err(|error| {
                NodError::config(format!(
                    "cannot bind cache HTTP listener {}: {error}",
                    config.listen
                ))
            })?;
        let local_addr = listener.local_addr().map_err(|error| {
            NodError::config(format!("cannot read cache HTTP listener address: {error}"))
        })?;
        let state = Arc::new(HttpState {
            rate_limiter: RateLimiter::new(config.rate_limit_per_sec),
            semaphore: Arc::new(Semaphore::new(
                config.max_concurrent_requests.max(1) as usize
            )),
            config,
            service,
            storage,
            auth,
            staging: Mutex::new(HashMap::new()),
        });
        let app = Router::new()
            .route("/nix-cache-info", any(handle_cache_info))
            .route("/nar/{file}", any(handle_nar))
            .route("/{file}", any(handle_narinfo))
            .fallback(fallback_handler)
            .with_state(state.clone());
        let (shutdown, mut shutdown_rx) = watch::channel(false);
        let task_state = state.clone();
        let join = tokio::spawn(async move {
            let state = task_state;
            let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                loop {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    if shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            });
            if let Err(error) = server.await {
                tracing::warn!(%error, "cache HTTP server ended");
            }
            state.cleanup_all_staging().await;
            state.storage.cleanup_tmp().await.ok();
        });
        Ok(Self {
            local_addr,
            shutdown,
            join: Some(join),
            state,
        })
    }

    /// Bound local socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Number of staged upload files currently held in memory.
    pub async fn staged_files(&self) -> usize {
        self.state.staging.lock().await.len()
    }

    /// Gracefully stops accepting requests, waits for in-flight handlers and
    /// cleans up staging/temporary files.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

impl Drop for HttpBinaryCacheServer {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}
