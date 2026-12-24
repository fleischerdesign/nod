//! Deterministic offline S3-compatible HTTP test server.
//!
//! Supports path-style PUT/GET/HEAD/DELETE/list-v2, conditional writes
//! (`If-None-Match: *`), ETags, multipart initiate/part/complete/abort and
//! deterministic fault injection (status failures, delays/slow responses,
//! truncated GET bodies, truncated PUT writes, ETag mismatch and small list
//! pages). It binds loopback only and never contacts the public internet.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::header::{CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, RANGE};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use bytes::Bytes;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const MAX_BODY: usize = 64 * 1024 * 1024;

/// Options for the deterministic S3 test server.
#[derive(Debug, Clone)]
pub struct S3TestServerOptions {
    /// Bucket name served at `/<bucket>/<key>`.
    pub bucket: String,
    /// Access key id accepted (for test diagnostics; signature is not
    /// cryptographically re-verified by this mock).
    pub access_key_id: String,
    /// Secret key used by client config (never sent over HTTP).
    pub secret_access_key: String,
    /// Default list page size.
    pub page_size: usize,
}

impl Default for S3TestServerOptions {
    fn default() -> Self {
        Self {
            bucket: "nod-cache".into(),
            access_key_id: "test-access-key".into(),
            secret_access_key: "test-secret-key".into(),
            page_size: 1000,
        }
    }
}

#[derive(Debug, Clone)]
struct StoredObject {
    bytes: Vec<u8>,
    etag: String,
}

#[derive(Debug, Clone)]
struct MultipartPart {
    bytes: Vec<u8>,
    etag: String,
}

#[derive(Debug, Clone)]
struct MultipartUpload {
    key: String,
    parts: BTreeMap<u32, MultipartPart>,
}

#[derive(Debug, Default)]
struct FaultState {
    fail_next: VecDeque<u16>,
    delay_ms: u64,
    etag_mismatch: bool,
    truncate_next_get: bool,
    truncate_next_put: bool,
    fail_part_count: usize,
    page_size: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3TestRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    pub had_authorization: bool,
}

struct ServerState {
    bucket: String,
    access_key_id: String,
    secret_access_key: String,
    objects: Mutex<HashMap<String, StoredObject>>,
    uploads: Mutex<HashMap<String, MultipartUpload>>,
    faults: Mutex<FaultState>,
    requests: Mutex<Vec<S3TestRequest>>,
    next_upload: AtomicU64,
    saw_secret_header: Mutex<bool>,
}

/// Running deterministic S3-compatible test server.
pub struct S3TestServer {
    pub endpoint: String,
    pub bucket: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    state: Arc<ServerState>,
    shutdown: watch::Sender<bool>,
    join: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for S3TestServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3TestServer")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .finish()
    }
}

impl Drop for S3TestServer {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

fn object_etag(bytes: &[u8]) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("\"{hash:016x}-{}\"", bytes.len())
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn xml_error(status: StatusCode, code: &str, message: &str) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{}</Code><Message>{}</Message></Error>",
        xml_escape(code),
        xml_escape(message)
    );
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/xml")
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn xml_response(status: StatusCode, body: String) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/xml")
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(name), percent_decode(value));
    }
    out
}

fn extract_xml_tags(xml: &str, tag: &str) -> Vec<String> {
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
        out.push(
            xml[start..end]
                .replace("&amp;", "&")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'"),
        );
        cursor = end + close.len();
    }
    out
}

impl S3TestServer {
    /// Starts a loopback server with the supplied options.
    pub async fn start(options: S3TestServerOptions) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| format!("cannot bind S3 test server: {error}"))?;
        let addr = listener
            .local_addr()
            .map_err(|error| format!("cannot read S3 test server address: {error}"))?;
        let state = Arc::new(ServerState {
            bucket: options.bucket.clone(),
            access_key_id: options.access_key_id.clone(),
            secret_access_key: options.secret_access_key.clone(),
            objects: Mutex::new(HashMap::new()),
            uploads: Mutex::new(HashMap::new()),
            faults: Mutex::new(FaultState {
                page_size: Some(options.page_size),
                ..Default::default()
            }),
            requests: Mutex::new(Vec::new()),
            next_upload: AtomicU64::new(1),
            saw_secret_header: Mutex::new(false),
        });
        let app = Router::new()
            .fallback(any(handle_request))
            .with_state(state.clone());
        let (shutdown, mut rx) = watch::channel(false);
        let join = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.changed().await;
                })
                .await;
        });
        Ok(Self {
            endpoint: format!("http://{addr}"),
            bucket: options.bucket,
            access_key_id: options.access_key_id,
            secret_access_key: options.secret_access_key,
            state,
            shutdown,
            join: Some(join),
        })
    }

    /// Starts with default bucket/credentials.
    pub async fn start_default() -> Result<Self, String> {
        Self::start(S3TestServerOptions::default()).await
    }

    /// Fails the next `count` HTTP requests with `status`.
    pub fn fail_next(&self, status: u16, count: usize) {
        if let Ok(mut faults) = self.state.faults.lock() {
            for _ in 0..count {
                faults.fail_next.push_back(status);
            }
        }
    }

    /// Delays every response by `ms` milliseconds.
    pub fn set_delay_ms(&self, ms: u64) {
        if let Ok(mut faults) = self.state.faults.lock() {
            faults.delay_ms = ms;
        }
    }

    /// Makes subsequent HEAD responses return a mismatched ETag.
    pub fn set_etag_mismatch(&self, enabled: bool) {
        if let Ok(mut faults) = self.state.faults.lock() {
            faults.etag_mismatch = enabled;
        }
    }

    /// Truncates the next GET response body (while advertising full length).
    pub fn truncate_next_get(&self) {
        if let Ok(mut faults) = self.state.faults.lock() {
            faults.truncate_next_get = true;
        }
    }

    /// Stores only half of the next PUT body (while returning success).
    pub fn truncate_next_put(&self) {
        if let Ok(mut faults) = self.state.faults.lock() {
            faults.truncate_next_put = true;
        }
    }

    /// Overrides list-v2 page size (for pagination tests).
    pub fn set_page_size(&self, page_size: usize) {
        if let Ok(mut faults) = self.state.faults.lock() {
            faults.page_size = Some(page_size.max(1));
        }
    }

    /// Clears injected faults (objects/uploads remain).
    pub fn clear_faults(&self) {
        if let Ok(mut faults) = self.state.faults.lock() {
            faults.fail_next.clear();
            faults.delay_ms = 0;
            faults.etag_mismatch = false;
            faults.truncate_next_get = false;
            faults.truncate_next_put = false;
            faults.fail_part_count = 0;
        }
    }

    /// Fails the next `count` multipart part uploads with HTTP 500.
    pub fn fail_next_part(&self, count: usize) {
        if let Ok(mut faults) = self.state.faults.lock() {
            faults.fail_part_count = count;
        }
    }

    /// Number of in-flight multipart uploads currently stored by the server.
    pub fn upload_count(&self) -> usize {
        self.state
            .uploads
            .lock()
            .map(|uploads| uploads.len())
            .unwrap_or(0)
    }

    /// Current stored object keys sorted.
    pub fn object_keys(&self) -> Vec<String> {
        self.state
            .objects
            .lock()
            .map(|objects| {
                let mut keys: Vec<String> = objects.keys().cloned().collect();
                keys.sort();
                keys
            })
            .unwrap_or_default()
    }

    /// Returns a stored object's bytes.
    pub fn object_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.state
            .objects
            .lock()
            .ok()
            .and_then(|objects| objects.get(key).map(|object| object.bytes.clone()))
    }

    /// Recorded requests (method/path/query/authorization-presence only; no
    /// headers or secrets are retained in the log).
    pub fn requests(&self) -> Vec<S3TestRequest> {
        self.state
            .requests
            .lock()
            .map(|requests| requests.clone())
            .unwrap_or_default()
    }

    /// Whether any request's Authorization header accidentally contained the
    /// secret key (must stay false).
    pub fn saw_secret_in_header(&self) -> bool {
        self.state
            .saw_secret_header
            .lock()
            .map(|value| *value)
            .unwrap_or(false)
    }

    /// Graceful shutdown.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

async fn handle_request(State(state): State<Arc<ServerState>>, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let headers = request.headers().clone();
    let body = match to_bytes(request.into_body(), MAX_BODY).await {
        Ok(bytes) => bytes.to_vec(),
        Err(_) => {
            return xml_error(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "cannot read body",
            );
        }
    };
    let auth_header = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let had_authorization =
        auth_header.starts_with("AWS4-HMAC-SHA256") && auth_header.contains(&state.access_key_id);
    if let Ok(mut request_log) = state.requests.lock() {
        request_log.push(S3TestRequest {
            method: method.to_string(),
            path: uri.path().to_string(),
            query: uri.query().unwrap_or_default().to_string(),
            had_authorization,
        });
    }
    if let Ok(mut leaked) = state.saw_secret_header.lock() {
        if auth_header.contains(&state.secret_access_key) {
            *leaked = true;
        }
    }
    let delay = state
        .faults
        .lock()
        .map(|faults| faults.delay_ms)
        .unwrap_or(0);
    if delay > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    }
    let injected = state
        .faults
        .lock()
        .ok()
        .and_then(|mut faults| faults.fail_next.pop_front());
    if let Some(status) = injected {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return xml_error(status, "InjectedFailure", "injected S3 failure");
    }
    if !had_authorization {
        return xml_error(
            StatusCode::FORBIDDEN,
            "AccessDenied",
            "missing or invalid SigV4 authorization",
        );
    }
    if let Some(payload_hash) = headers
        .get("x-amz-content-sha256")
        .and_then(|value| value.to_str().ok())
    {
        if payload_hash.len() != 64 {
            return xml_error(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "invalid x-amz-content-sha256",
            );
        }
    } else {
        return xml_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "missing x-amz-content-sha256",
        );
    }
    let path = uri.path().trim_start_matches('/');
    let (bucket, key) = match path.split_once('/') {
        Some((bucket, key)) => (bucket, key),
        None => (path, ""),
    };
    if bucket != state.bucket {
        return xml_error(StatusCode::NOT_FOUND, "NoSuchBucket", "unknown bucket");
    }
    let query = parse_query(uri.query().unwrap_or_default());
    match method {
        Method::GET
            if key.is_empty() && query.get("list-type").map(String::as_str) == Some("2") =>
        {
            handle_list(&state, &query)
        }
        Method::POST if key.is_empty() || query.contains_key("uploads") => {
            handle_initiate(&state, key)
        }
        Method::POST if query.contains_key("uploadId") => {
            handle_complete(&state, key, &query, &body)
        }
        Method::DELETE if query.contains_key("uploadId") => {
            if let Some(upload_id) = query.get("uploadId") {
                if let Ok(mut uploads) = state.uploads.lock() {
                    uploads.remove(upload_id);
                }
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Method::PUT if query.contains_key("partNumber") && query.contains_key("uploadId") => {
            handle_upload_part(&state, key, &query, &body)
        }
        Method::PUT => handle_put(&state, key, &headers, &body),
        Method::GET => handle_get(&state, key, &headers),
        Method::HEAD => handle_head(&state, key),
        Method::DELETE => handle_delete(&state, key),
        _ => xml_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "MethodNotAllowed",
            "unsupported method",
        ),
    }
}

fn handle_initiate(state: &Arc<ServerState>, key: &str) -> Response {
    if key.is_empty() {
        return xml_error(StatusCode::BAD_REQUEST, "InvalidRequest", "missing key");
    }
    let upload_id = format!(
        "upload-{}-{}",
        std::process::id(),
        state.next_upload.fetch_add(1, Ordering::SeqCst)
    );
    if let Ok(mut uploads) = state.uploads.lock() {
        uploads.insert(
            upload_id.clone(),
            MultipartUpload {
                key: key.to_string(),
                parts: BTreeMap::new(),
            },
        );
    }
    xml_response(
        StatusCode::OK,
        format!(
            "<InitiateMultipartUploadResult><Bucket>{}</Bucket><Key>{}</Key><UploadId>{}</UploadId></InitiateMultipartUploadResult>",
            xml_escape(&state.bucket),
            xml_escape(key),
            xml_escape(&upload_id)
        ),
    )
}

fn handle_upload_part(
    state: &Arc<ServerState>,
    key: &str,
    query: &BTreeMap<String, String>,
    body: &[u8],
) -> Response {
    let Some(upload_id) = query.get("uploadId") else {
        return xml_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "missing uploadId",
        );
    };
    let Some(part_number) = query
        .get("partNumber")
        .and_then(|value| value.parse::<u32>().ok())
    else {
        return xml_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "invalid partNumber",
        );
    };
    let injected = state
        .faults
        .lock()
        .ok()
        .and_then(|mut faults| {
            if faults.fail_part_count > 0 {
                faults.fail_part_count -= 1;
                Some(true)
            } else {
                None
            }
        })
        .unwrap_or(false);
    if injected {
        return xml_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InjectedPartFailure",
            "injected multipart part failure",
        );
    }
    let etag = object_etag(body);
    let mut uploads = match state.uploads.lock() {
        Ok(uploads) => uploads,
        Err(_) => return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "lock"),
    };
    let Some(upload) = uploads.get_mut(upload_id) else {
        return xml_error(StatusCode::NOT_FOUND, "NoSuchUpload", "unknown upload");
    };
    if upload.key != key {
        return xml_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "upload key mismatch",
        );
    }
    upload.parts.insert(
        part_number,
        MultipartPart {
            bytes: body.to_vec(),
            etag: etag.clone(),
        },
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(ETAG, etag)
        .body(Body::empty())
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn handle_complete(
    state: &Arc<ServerState>,
    key: &str,
    query: &BTreeMap<String, String>,
    body: &[u8],
) -> Response {
    let Some(upload_id) = query.get("uploadId") else {
        return xml_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "missing uploadId",
        );
    };
    let mut uploads = match state.uploads.lock() {
        Ok(uploads) => uploads,
        Err(_) => return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "lock"),
    };
    let Some(upload) = uploads.remove(upload_id) else {
        return xml_error(StatusCode::NOT_FOUND, "NoSuchUpload", "unknown upload");
    };
    if upload.key != key {
        return xml_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "upload key mismatch",
        );
    }
    let xml = String::from_utf8_lossy(body);
    let requested_numbers = extract_xml_tags(&xml, "PartNumber");
    let requested_etags = extract_xml_tags(&xml, "ETag");
    if requested_numbers.is_empty() || requested_numbers.len() != requested_etags.len() {
        return xml_error(StatusCode::BAD_REQUEST, "MalformedXML", "invalid part list");
    }
    let mut bytes = Vec::new();
    for (number, etag) in requested_numbers.iter().zip(requested_etags.iter()) {
        let Ok(number) = number.trim().parse::<u32>() else {
            return xml_error(
                StatusCode::BAD_REQUEST,
                "MalformedXML",
                "invalid part number",
            );
        };
        let Some(part) = upload.parts.get(&number) else {
            return xml_error(StatusCode::BAD_REQUEST, "InvalidPart", "missing part");
        };
        if part.etag != *etag {
            return xml_error(StatusCode::BAD_REQUEST, "InvalidPart", "part ETag mismatch");
        }
        bytes.extend_from_slice(&part.bytes);
    }
    let mut objects = match state.objects.lock() {
        Ok(objects) => objects,
        Err(_) => return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "lock"),
    };
    if objects.contains_key(key) {
        return xml_error(
            StatusCode::PRECONDITION_FAILED,
            "PreconditionFailed",
            "object exists",
        );
    }
    let etag = object_etag(&bytes);
    objects.insert(
        key.to_string(),
        StoredObject {
            bytes,
            etag: etag.clone(),
        },
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(ETAG, etag.clone())
        .header(CONTENT_TYPE, "application/xml")
        .body(Body::from(format!(
            "<CompleteMultipartUploadResult><Key>{}</Key><ETag>{}</ETag></CompleteMultipartUploadResult>",
            xml_escape(key),
            xml_escape(&etag)
        )))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn handle_put(state: &Arc<ServerState>, key: &str, headers: &HeaderMap, body: &[u8]) -> Response {
    if key.is_empty() {
        return xml_error(StatusCode::BAD_REQUEST, "InvalidRequest", "missing key");
    }
    let mut stored_body = body.to_vec();
    let truncate = state
        .faults
        .lock()
        .map(|mut faults| {
            let value = faults.truncate_next_put;
            faults.truncate_next_put = false;
            value
        })
        .unwrap_or(false);
    if truncate && stored_body.len() > 1 {
        stored_body.truncate(stored_body.len() / 2);
    }
    let mut objects = match state.objects.lock() {
        Ok(objects) => objects,
        Err(_) => return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "lock"),
    };
    let conditional = headers
        .get("if-none-match")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim() == "*")
        .unwrap_or(false);
    if conditional && objects.contains_key(key) {
        return xml_error(
            StatusCode::PRECONDITION_FAILED,
            "PreconditionFailed",
            "object already exists",
        );
    }
    let etag = object_etag(&stored_body);
    objects.insert(
        key.to_string(),
        StoredObject {
            bytes: stored_body,
            etag: etag.clone(),
        },
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(ETAG, etag)
        .body(Body::empty())
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn etag_for_response(state: &Arc<ServerState>, object: &StoredObject) -> String {
    let mismatch = state
        .faults
        .lock()
        .map(|faults| faults.etag_mismatch)
        .unwrap_or(false);
    if mismatch {
        "\"mismatched-etag\"".to_string()
    } else {
        object.etag.clone()
    }
}

fn handle_get(state: &Arc<ServerState>, key: &str, headers: &HeaderMap) -> Response {
    let objects = match state.objects.lock() {
        Ok(objects) => objects,
        Err(_) => return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "lock"),
    };
    let Some(object) = objects.get(key) else {
        return xml_error(StatusCode::NOT_FOUND, "NoSuchKey", "key does not exist");
    };
    let etag = etag_for_response(state, object);
    let truncate = state
        .faults
        .lock()
        .map(|mut faults| {
            let value = faults.truncate_next_get;
            faults.truncate_next_get = false;
            value
        })
        .unwrap_or(false);
    let total = object.bytes.len();
    if let Some(range) = headers.get(RANGE).and_then(|value| value.to_str().ok()) {
        let Some(rest) = range.strip_prefix("bytes=") else {
            return xml_error(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "InvalidRange",
                "bad range",
            );
        };
        let Some((start, end)) = rest.split_once('-') else {
            return xml_error(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "InvalidRange",
                "bad range",
            );
        };
        let Ok(start) = start.parse::<usize>() else {
            return xml_error(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "InvalidRange",
                "bad range",
            );
        };
        let end = end
            .parse::<usize>()
            .unwrap_or(total.saturating_sub(1))
            .min(total.saturating_sub(1));
        if start > end || start >= total {
            return xml_error(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "InvalidRange",
                "bad range",
            );
        }
        let slice = object.bytes[start..=end].to_vec();
        let length = slice.len();
        return Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(ETAG, etag)
            .header(CONTENT_LENGTH, length.to_string())
            .header(CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(slice))
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }
    if truncate && total > 1 {
        let full = total;
        let partial = object.bytes[..total / 2].to_vec();
        let stream = futures_util::stream::iter(vec![
            Ok::<Bytes, std::io::Error>(Bytes::from(partial)),
            Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "injected truncated S3 GET body",
            )),
        ]);
        return Response::builder()
            .status(StatusCode::OK)
            .header(ETAG, etag)
            .header(CONTENT_LENGTH, full.to_string())
            .body(Body::from_stream(stream))
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(ETAG, etag)
        .header(CONTENT_LENGTH, total.to_string())
        .header(CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(object.bytes.clone()))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn handle_head(state: &Arc<ServerState>, key: &str) -> Response {
    let objects = match state.objects.lock() {
        Ok(objects) => objects,
        Err(_) => return Response::new(Body::empty()),
    };
    let Some(object) = objects.get(key) else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap_or_else(|_| Response::new(Body::empty()));
    };
    let etag = etag_for_response(state, object);
    Response::builder()
        .status(StatusCode::OK)
        .header(ETAG, etag)
        .header(CONTENT_LENGTH, object.bytes.len().to_string())
        .header(CONTENT_TYPE, "application/octet-stream")
        .body(Body::empty())
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn handle_delete(state: &Arc<ServerState>, key: &str) -> Response {
    let removed = state
        .objects
        .lock()
        .ok()
        .and_then(|mut objects| objects.remove(key))
        .is_some();
    if removed {
        StatusCode::NO_CONTENT.into_response()
    } else {
        xml_error(StatusCode::NOT_FOUND, "NoSuchKey", "key does not exist")
    }
}

fn handle_list(state: &Arc<ServerState>, query: &BTreeMap<String, String>) -> Response {
    let prefix = query.get("prefix").cloned().unwrap_or_default();
    let offset = query
        .get("continuation-token")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let page_size = state
        .faults
        .lock()
        .ok()
        .and_then(|faults| faults.page_size)
        .unwrap_or(1000)
        .max(1);
    let objects = match state.objects.lock() {
        Ok(objects) => objects,
        Err(_) => return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "lock"),
    };
    let keys: Vec<&String> = objects
        .keys()
        .filter(|key| key.starts_with(&prefix))
        .collect();
    let mut keys = keys;
    keys.sort();
    let end = (offset + page_size).min(keys.len());
    let page = if offset < keys.len() {
        &keys[offset..end]
    } else {
        &[]
    };
    let truncated = end < keys.len();
    let mut xml =
        String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><Name>");
    xml.push_str(&xml_escape(&state.bucket));
    xml.push_str("</Name><Prefix>");
    xml.push_str(&xml_escape(&prefix));
    xml.push_str("</Prefix><IsTruncated>");
    xml.push_str(if truncated { "true" } else { "false" });
    xml.push_str("</IsTruncated>");
    if truncated {
        xml.push_str("<NextContinuationToken>");
        xml.push_str(&end.to_string());
        xml.push_str("</NextContinuationToken>");
    }
    for key in page {
        let object = &objects[*key];
        xml.push_str("<Contents><Key>");
        xml.push_str(&xml_escape(key));
        xml.push_str("</Key><Size>");
        xml.push_str(&object.bytes.len().to_string());
        xml.push_str("</Size><ETag>");
        xml.push_str(&xml_escape(&object.etag));
        xml.push_str("</ETag></Contents>");
    }
    xml.push_str("</ListBucketResult>");
    xml_response(StatusCode::OK, xml)
}
