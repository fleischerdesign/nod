//! Core/cache store-path serving router (core implemented now; cache scope is
//! rejected until the cache service migration slice).

use std::sync::Arc;

use async_trait::async_trait;
use nod_domain::identity::NodeId;
use nod_domain::ports::store_path::{
    StorePathChunkStream, StorePathManifestStream, StorePathServePort,
};
use nod_domain::store_path::{
    StoreClosurePage, StoreClosurePageRequest, StorePathChunkRequest, StorePathError,
    StorePathManifestChunkPage, StorePathManifestHeader, StorePathManifestRequest, StorePathScope,
};

/// Routes store-path-v1 requests by scope to the core service or optional
/// cache-scope handler.
#[derive(Clone)]
pub struct StorePathServeRouter {
    core: Option<Arc<dyn StorePathServePort>>,
    cache: Option<Arc<dyn StorePathServePort>>,
}

impl std::fmt::Debug for StorePathServeRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorePathServeRouter")
            .field("core", &self.core.is_some())
            .field("cache", &self.cache.is_some())
            .finish()
    }
}

impl StorePathServeRouter {
    /// Builds a router over core and optional cache scope handlers.
    pub fn new(
        core: Option<Arc<dyn StorePathServePort>>,
        cache: Option<Arc<dyn StorePathServePort>>,
    ) -> Self {
        Self { core, cache }
    }

    fn core_handler(&self) -> Result<Arc<dyn StorePathServePort>, StorePathError> {
        self.core.clone().ok_or_else(|| {
            StorePathError::Unavailable("core store-path serving is not configured".into())
        })
    }

    fn scope_handler(
        &self,
        scope: &StorePathScope,
    ) -> Result<Arc<dyn StorePathServePort>, StorePathError> {
        match scope {
            StorePathScope::Core => self.core_handler(),
            StorePathScope::Cache { .. } => self.cache.clone().ok_or_else(|| {
                StorePathError::Denied("cache store-path scope is not enabled on this node".into())
            }),
        }
    }
}

#[async_trait]
impl StorePathServePort for StorePathServeRouter {
    async fn closure_page(
        &self,
        peer: NodeId,
        request: StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, StorePathError> {
        self.core_handler()?.closure_page(peer, request).await
    }

    async fn manifest_stream(
        &self,
        peer: NodeId,
        request: StorePathManifestRequest,
    ) -> Result<Box<dyn StorePathManifestStream>, StorePathError> {
        let handler = self.scope_handler(&request.scope)?;
        handler.manifest_stream(peer, request).await
    }

    async fn chunks(
        &self,
        peer: NodeId,
        request: StorePathChunkRequest,
    ) -> Result<Box<dyn StorePathChunkStream>, StorePathError> {
        let handler = self.scope_handler(&request.scope)?;
        handler.chunks(peer, request).await
    }
}

#[allow(dead_code)]
fn _marker(_: &StorePathManifestHeader, _: &StorePathManifestChunkPage) {}
