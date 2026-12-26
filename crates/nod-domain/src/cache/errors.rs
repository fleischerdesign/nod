//! Error mapping helpers shared by cache domain modules.

use crate::artifact::ArtifactError;
use crate::cache::model::cache_error_from_store_path;

pub(crate) fn cache_trust_nix(detail: impl Into<String>) -> ArtifactError {
    ArtifactError::Classified {
        code: "cache.trust.nix",
        detail: detail.into(),
    }
}

pub(crate) fn cache_closure(detail: impl Into<String>) -> ArtifactError {
    ArtifactError::Classified {
        code: "cache.closure",
        detail: detail.into(),
    }
}

pub(crate) fn cache_path(detail: impl Into<String>) -> ArtifactError {
    ArtifactError::Classified {
        code: "cache.path",
        detail: detail.into(),
    }
}

pub(crate) fn validate_nix_store_path(value: &str) -> Result<(), ArtifactError> {
    crate::store_path::validate_nix_store_path(value).map_err(cache_error_from_store_path)
}

pub(crate) fn parse_nix_public_key(value: &str) -> Result<(String, [u8; 32]), ArtifactError> {
    crate::store_path::parse_nix_public_key(value).map_err(cache_error_from_store_path)
}

pub(crate) fn parse_nix_signature(value: &str) -> Result<(String, [u8; 64]), ArtifactError> {
    crate::store_path::parse_nix_signature(value).map_err(cache_error_from_store_path)
}
