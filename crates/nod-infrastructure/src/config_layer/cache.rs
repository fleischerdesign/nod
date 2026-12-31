//! Process-local evaluation cache for CFG-2 (never persistent or shared).

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;

use nod_domain::config_layer::{EvalCacheKey, Observation};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::EvalCachePort;

/// Per-invocation in-memory cache keyed by canonical `EvalCacheKey`.
#[derive(Default)]
pub struct InMemoryEvalCache {
    entries: Mutex<HashMap<String, Observation>>,
}

impl InMemoryEvalCache {
    /// Creates an empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of entries currently memoized.
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .map(|entries| entries.len())
            .unwrap_or(0)
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl EvalCachePort for InMemoryEvalCache {
    async fn get(&self, key: &EvalCacheKey) -> Result<Option<Observation>, NodError> {
        let entries = self
            .entries
            .lock()
            .map_err(|_| NodError::internal("evaluation cache lock poisoned"))?;
        Ok(entries.get(&key.0).cloned())
    }

    async fn put(&self, key: EvalCacheKey, observation: Observation) -> Result<(), NodError> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| NodError::internal("evaluation cache lock poisoned"))?;
        entries.insert(key.0, observation);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::config_layer::{EvalEnvironment, SurfaceQuery};

    #[tokio::test]
    async fn cache_round_trips_by_key() {
        let cache = InMemoryEvalCache::new();
        assert!(cache.is_empty());
        let env = EvalEnvironment::default();
        let key =
            EvalCacheKey::compute("nixos", Some("a"), "src", None, &env, &SurfaceQuery::Marker);
        assert!(cache.get(&key).await.unwrap().is_none());
        let observation = Observation::Marker(nod_domain::config_layer::MarkerObservation {
            present: false,
            ids: Vec::new(),
        });
        cache.put(key.clone(), observation.clone()).await.unwrap();
        assert_eq!(cache.get(&key).await.unwrap(), Some(observation));
        assert_eq!(cache.len(), 1);
    }
}
