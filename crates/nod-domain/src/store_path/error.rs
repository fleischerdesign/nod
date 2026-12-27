//! Strongly-typed errors for core store-path distribution.
//!
//! Every variant maps to a stable `store.*` machine code (design §9) and is
//! converted into [`NodError::StorePath`] at the application boundary.

use thiserror::Error;

use crate::errors::NodError;

/// Store-path distribution and verification failures.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StorePathError {
    /// Malformed request, manifest, page or protocol payload.
    #[error("invalid store-path input: {0}")]
    Invalid(String),
    /// Invalid store-path syntax, traversal or NAR entry name.
    #[error("invalid Nix store path: {0}")]
    Path(String),
    /// A configured bound was exceeded.
    #[error("store-path limit exceeded: {0}")]
    Limit(String),
    /// Source node is not trusted or does not match the expected identity.
    #[error("store source node is not trusted: {0}")]
    TrustNode(String),
    /// Manifest/page signature is missing, invalid or by the wrong signer.
    #[error("store-path signature invalid: {0}")]
    TrustSignature(String),
    /// Nix path signature is missing, malformed or not trusted.
    #[error("Nix path signature not trusted: {0}")]
    TrustNix(String),
    /// Only a revoked Nix key signed the path (revocation wins over trust).
    #[error("Nix path signature key is revoked: {0}")]
    TrustNixRevoked(String),
    /// Peer or scope is not authorized for serving.
    #[error("store-path request denied: {0}")]
    Denied(String),
    /// Authorized path or closure root does not exist.
    #[error("store-path resource not found: {0}")]
    NotFound(String),
    /// Closure is incomplete or inconsistent.
    #[error("store closure invalid: {0}")]
    Closure(String),
    /// Recomputed closure digest differs from header/expected/pin.
    #[error("store closure digest mismatch: {0}")]
    ClosureMismatch(String),
    /// Source closure changed between pages/requests.
    #[error("store closure is stale: {0}")]
    ClosureStale(String),
    /// Source metadata changed relative to the verified closure/expectation.
    #[error("store path manifest is stale: {0}")]
    ManifestStale(String),
    /// Manifest metadata/chunks are inconsistent with the closure or signature.
    #[error("store path manifest mismatch: {0}")]
    ManifestMismatch(String),
    /// Content hash or size mismatch.
    #[error("store content hash mismatch: expected {expected}, got {actual}")]
    HashMismatch {
        /// Expected hash or size text.
        expected: String,
        /// Actual hash or size text.
        actual: String,
    },
    /// Invalid chunk index, length, base64, duplicate or ordering.
    #[error("invalid store chunk: {0}")]
    Chunk(String),
    /// A locally valid store path has a different NAR hash.
    #[error("local store path conflict: {0}")]
    PathConflict(String),
    /// Insufficient free disk space.
    #[error("insufficient disk space: need {required} bytes, {available} available")]
    DiskSpace {
        /// Required bytes.
        required: u64,
        /// Available bytes.
        available: u64,
    },
    /// Staging quota or reservation exhausted.
    #[error("staging quota exceeded: {0}")]
    StagingQuota(String),
    /// Operation cancelled cooperatively.
    #[error("store-path operation cancelled")]
    Cancelled,
    /// Connect/request/path timeout.
    #[error("store-path operation timed out: {0}")]
    Timeout(String),
    /// Lock, semaphore or backpressure busy condition.
    #[error("store-path operation busy: {0}")]
    Busy(String),
    /// Source offline or transport failure.
    #[error("store-path source unavailable: {0}")]
    Unavailable(String),
    /// A required protocol feature was not negotiated.
    #[error("protocol feature unavailable: {0}")]
    UnavailableFeature(String),
    /// Protocol framing or semantic violation.
    #[error("store-path protocol violation: {0}")]
    Protocol(String),
    /// Peer exceeded a rate limit.
    #[error("store-path rate limited: {0}")]
    RateLimited(String),
    /// Idempotency key conflict or request digest mismatch.
    #[error("store-path idempotency conflict: {0}")]
    Conflict(String),
    /// Nix CLI launch or execution failure.
    #[error("Nix store command failed: {0}")]
    Nix(String),
    /// Single-path Nix import failed.
    #[error("Nix store import failed: {0}")]
    Import(String),
    /// Nix store database lock or database error.
    #[error("Nix store database error: {0}")]
    StoreDb(String),
    /// Permission or read-only store failure.
    #[error("Nix store permission error: {0}")]
    StorePermissions(String),
    /// GC-root lease/registration/removal failure.
    #[error("GC root error: {0}")]
    GcRoot(String),
    /// Local filesystem/state I/O failure.
    #[error("store-path I/O error: {0}")]
    Io(String),
}

impl StorePathError {
    /// Stable `store.*` machine code.
    pub fn code(&self) -> &'static str {
        match self {
            StorePathError::Invalid(_) => "store.invalid",
            StorePathError::Path(_) => "store.path",
            StorePathError::Limit(_) => "store.limit",
            StorePathError::TrustNode(_) => "store.trust.node",
            StorePathError::TrustSignature(_) => "store.trust.signature",
            StorePathError::TrustNix(_) => "store.trust.nix",
            StorePathError::TrustNixRevoked(_) => "store.trust.nix.revoked",
            StorePathError::Denied(_) => "store.denied",
            StorePathError::NotFound(_) => "store.not_found",
            StorePathError::Closure(_) => "store.closure",
            StorePathError::ClosureMismatch(_) => "store.closure.mismatch",
            StorePathError::ClosureStale(_) => "store.closure.stale",
            StorePathError::ManifestStale(_) => "store.manifest.stale",
            StorePathError::ManifestMismatch(_) => "store.manifest.mismatch",
            StorePathError::HashMismatch { .. } => "store.hash_mismatch",
            StorePathError::Chunk(_) => "store.chunk",
            StorePathError::PathConflict(_) => "store.path.conflict",
            StorePathError::DiskSpace { .. } => "store.disk_space",
            StorePathError::StagingQuota(_) => "store.staging.quota",
            StorePathError::Cancelled => "store.cancelled",
            StorePathError::Timeout(_) => "store.timeout",
            StorePathError::Busy(_) => "store.busy",
            StorePathError::Unavailable(_) => "store.unavailable",
            StorePathError::UnavailableFeature(_) => "store.unavailable.feature",
            StorePathError::Protocol(_) => "store.protocol",
            StorePathError::RateLimited(_) => "store.rate_limited",
            StorePathError::Conflict(_) => "store.conflict",
            StorePathError::Nix(_) => "store.nix",
            StorePathError::Import(_) => "store.import",
            StorePathError::StoreDb(_) => "store.store_db",
            StorePathError::StorePermissions(_) => "store.store_permissions",
            StorePathError::GcRoot(_) => "store.gc_root",
            StorePathError::Io(_) => "store.io",
        }
    }

    /// Reconstructs a typed error from its stable `store.*` code (protocol
    /// error envelopes) and bounded detail text.
    pub fn from_code(code: &str, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        match code {
            "store.invalid" => StorePathError::Invalid(detail),
            "store.path" => StorePathError::Path(detail),
            "store.limit" => StorePathError::Limit(detail),
            "store.trust.node" => StorePathError::TrustNode(detail),
            "store.trust.signature" => StorePathError::TrustSignature(detail),
            "store.trust.nix" => StorePathError::TrustNix(detail),
            "store.trust.nix.revoked" => StorePathError::TrustNixRevoked(detail),
            "store.denied" => StorePathError::Denied(detail),
            "store.not_found" => StorePathError::NotFound(detail),
            "store.closure" => StorePathError::Closure(detail),
            "store.closure.mismatch" => StorePathError::ClosureMismatch(detail),
            "store.closure.stale" => StorePathError::ClosureStale(detail),
            "store.manifest.stale" => StorePathError::ManifestStale(detail),
            "store.manifest.mismatch" => StorePathError::ManifestMismatch(detail),
            "store.hash_mismatch" => match detail
                .strip_prefix("expected ")
                .and_then(|rest| rest.split_once(", got "))
            {
                Some((expected, actual)) => StorePathError::HashMismatch {
                    expected: expected.to_string(),
                    actual: actual.to_string(),
                },
                None => StorePathError::HashMismatch {
                    expected: detail,
                    actual: String::new(),
                },
            },
            "store.chunk" => StorePathError::Chunk(detail),
            "store.path.conflict" => StorePathError::PathConflict(detail),
            "store.disk_space" => match detail
                .strip_prefix("need ")
                .and_then(|rest| rest.split_once(" bytes, "))
                .and_then(|(required, available)| {
                    available
                        .strip_suffix(" available")
                        .map(|available| (required, available))
                }) {
                Some((required, available)) => StorePathError::DiskSpace {
                    required: required.parse().unwrap_or(0),
                    available: available.parse().unwrap_or(0),
                },
                None => StorePathError::DiskSpace {
                    required: 0,
                    available: 0,
                },
            },
            "store.staging.quota" => StorePathError::StagingQuota(detail),
            "store.cancelled" => StorePathError::Cancelled,
            "store.timeout" => StorePathError::Timeout(detail),
            "store.busy" => StorePathError::Busy(detail),
            "store.unavailable" => StorePathError::Unavailable(detail),
            "store.unavailable.feature" => StorePathError::UnavailableFeature(detail),
            "store.protocol" => StorePathError::Protocol(detail),
            "store.rate_limited" => StorePathError::RateLimited(detail),
            "store.conflict" => StorePathError::Conflict(detail),
            "store.nix" => StorePathError::Nix(detail),
            "store.import" => StorePathError::Import(detail),
            "store.store_db" => StorePathError::StoreDb(detail),
            "store.store_permissions" => StorePathError::StorePermissions(detail),
            "store.gc_root" => StorePathError::GcRoot(detail),
            "store.io" => StorePathError::Io(detail),
            _ => StorePathError::Protocol(format!("unexpected error code `{code}`: {detail}")),
        }
    }

    /// Safe, bounded detail text (never includes credentials or tickets).
    pub fn detail(&self) -> String {
        match self {
            StorePathError::HashMismatch { expected, actual } => {
                format!("expected {expected}, got {actual}")
            }
            StorePathError::DiskSpace {
                required,
                available,
            } => format!("need {required} bytes, {available} available"),
            StorePathError::Cancelled => "operation cancelled".to_string(),
            other => {
                let text = other.to_string();
                if text.len() > 512 {
                    let mut end = 512;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}…", &text[..end])
                } else {
                    text
                }
            }
        }
    }
}

impl From<StorePathError> for NodError {
    fn from(error: StorePathError) -> Self {
        NodError::StorePath {
            code: error.code().to_string(),
            detail: error.detail(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_variant_has_a_stable_store_code() {
        let cases: Vec<(StorePathError, &str)> = vec![
            (StorePathError::Invalid("x".into()), "store.invalid"),
            (StorePathError::Path("x".into()), "store.path"),
            (StorePathError::Limit("x".into()), "store.limit"),
            (StorePathError::TrustNode("x".into()), "store.trust.node"),
            (
                StorePathError::TrustSignature("x".into()),
                "store.trust.signature",
            ),
            (StorePathError::TrustNix("x".into()), "store.trust.nix"),
            (
                StorePathError::TrustNixRevoked("x".into()),
                "store.trust.nix.revoked",
            ),
            (StorePathError::Denied("x".into()), "store.denied"),
            (StorePathError::NotFound("x".into()), "store.not_found"),
            (StorePathError::Closure("x".into()), "store.closure"),
            (
                StorePathError::ClosureMismatch("x".into()),
                "store.closure.mismatch",
            ),
            (
                StorePathError::ClosureStale("x".into()),
                "store.closure.stale",
            ),
            (
                StorePathError::ManifestStale("x".into()),
                "store.manifest.stale",
            ),
            (
                StorePathError::ManifestMismatch("x".into()),
                "store.manifest.mismatch",
            ),
            (
                StorePathError::HashMismatch {
                    expected: "a".into(),
                    actual: "b".into(),
                },
                "store.hash_mismatch",
            ),
            (StorePathError::Chunk("x".into()), "store.chunk"),
            (
                StorePathError::PathConflict("x".into()),
                "store.path.conflict",
            ),
            (
                StorePathError::DiskSpace {
                    required: 2,
                    available: 1,
                },
                "store.disk_space",
            ),
            (
                StorePathError::StagingQuota("x".into()),
                "store.staging.quota",
            ),
            (StorePathError::Cancelled, "store.cancelled"),
            (StorePathError::Timeout("x".into()), "store.timeout"),
            (StorePathError::Busy("x".into()), "store.busy"),
            (StorePathError::Unavailable("x".into()), "store.unavailable"),
            (
                StorePathError::UnavailableFeature("x".into()),
                "store.unavailable.feature",
            ),
            (StorePathError::Protocol("x".into()), "store.protocol"),
            (
                StorePathError::RateLimited("x".into()),
                "store.rate_limited",
            ),
            (StorePathError::Conflict("x".into()), "store.conflict"),
            (StorePathError::Nix("x".into()), "store.nix"),
            (StorePathError::Import("x".into()), "store.import"),
            (StorePathError::StoreDb("x".into()), "store.store_db"),
            (
                StorePathError::StorePermissions("x".into()),
                "store.store_permissions",
            ),
            (StorePathError::GcRoot("x".into()), "store.gc_root"),
            (StorePathError::Io("x".into()), "store.io"),
        ];
        for (error, expected_code) in cases {
            assert_eq!(error.code(), expected_code);
            let nod: NodError = error.into();
            assert!(matches!(nod, NodError::StorePath { ref code, .. } if code == expected_code));
        }
    }
}
