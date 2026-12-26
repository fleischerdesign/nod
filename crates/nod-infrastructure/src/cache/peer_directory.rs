//! Explicit configured peer directory/grants for cache peer serving/fetching.
//!
//! No mDNS, public DHT or implicit discovery is used. Only peers declared in
//! `[peers.<name>]` with an explicit endpoint and cache namespace grants are
//! returned; empty grants default-deny.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;

use nod_domain::cache::config::DEFAULT_CACHE_PEER_CONCURRENCY;
use nod_domain::cache::model::CacheNamespace;
use nod_domain::cache::peer::{CachePeerGrant, CachePeerStatus, CacheTier};
use nod_domain::capability::builtin;
use nod_domain::errors::NodError;
use nod_domain::identity::NodeId;
use nod_domain::node_config::{NodeConfig, NodePeerConfig};
use nod_domain::ports::cache::{CachePeerCandidate, CachePeerDiscoveryPort};
use nod_domain::store_path::validate_nix_store_path;
use nod_domain::time::Timestamp;

#[derive(Debug, Clone)]
struct ConfiguredPeer {
    name: String,
    node_id: NodeId,
    endpoint: Option<String>,
    tiers: Vec<CacheTier>,
    namespaces: Vec<CacheNamespace>,
    max_concurrent_requests: u32,
    max_bytes_per_sec: u64,
}

impl ConfiguredPeer {
    fn from_config(name: &str, peer: &NodePeerConfig) -> Result<Self, NodError> {
        let node_id = peer.node_id()?;
        let mut namespaces = Vec::new();
        for value in &peer.namespaces {
            namespaces.push(
                CacheNamespace::parse(value).map_err(|error| {
                    NodError::config(format!("peers.{name}.namespaces: {error}"))
                })?,
            );
        }
        namespaces.sort();
        namespaces.dedup();
        let mut tiers = Vec::new();
        if peer
            .expected_capabilities
            .iter()
            .any(|id| id.as_str() == builtin::STORE_SERVE)
        {
            tiers.push(CacheTier::Tier0);
        }
        if peer
            .expected_capabilities
            .iter()
            .any(|id| id.as_str() == builtin::CACHE_PEER)
        {
            tiers.push(CacheTier::Tier1b);
        }
        if peer
            .expected_capabilities
            .iter()
            .any(|id| id.as_str() == builtin::CACHE_SERVE)
        {
            tiers.push(CacheTier::Tier2);
        }
        tiers.sort();
        tiers.dedup();
        Ok(Self {
            name: name.to_string(),
            node_id,
            endpoint: peer.endpoint.clone().filter(|value| !value.is_empty()),
            tiers,
            namespaces,
            max_concurrent_requests: peer
                .max_concurrent_requests
                .unwrap_or(DEFAULT_CACHE_PEER_CONCURRENCY),
            max_bytes_per_sec: peer.max_bytes_per_sec.unwrap_or(0),
        })
    }

    fn grants(&self, namespace: &CacheNamespace) -> bool {
        self.namespaces.iter().any(|granted| granted == namespace)
    }
}

/// Static peer directory built from strict node configuration.
#[derive(Debug, Clone)]
pub struct ConfiguredCachePeerDiscovery {
    peers: BTreeMap<String, ConfiguredPeer>,
}

impl ConfiguredCachePeerDiscovery {
    /// Builds the directory from configured `[peers]` entries.
    pub fn from_config(config: &NodeConfig) -> Result<Arc<Self>, NodError> {
        let mut peers = BTreeMap::new();
        for (name, peer) in &config.peers {
            peers.insert(name.clone(), ConfiguredPeer::from_config(name, peer)?);
        }
        Ok(Arc::new(Self { peers }))
    }

    /// Builds a directory directly from peer configs (tests).
    pub fn from_peers(peers: &BTreeMap<String, NodePeerConfig>) -> Result<Arc<Self>, NodError> {
        let mut parsed = BTreeMap::new();
        for (name, peer) in peers {
            parsed.insert(name.clone(), ConfiguredPeer::from_config(name, peer)?);
        }
        Ok(Arc::new(Self { peers: parsed }))
    }
}

#[async_trait]
impl CachePeerDiscoveryPort for ConfiguredCachePeerDiscovery {
    async fn candidates(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<Vec<CachePeerCandidate>, NodError> {
        namespace.validate()?;
        validate_nix_store_path(store_path)?;
        let mut out = Vec::new();
        for peer in self.peers.values() {
            let Some(endpoint) = &peer.endpoint else {
                continue;
            };
            if !peer.grants(namespace) {
                continue;
            }
            for tier in &peer.tiers {
                out.push(CachePeerCandidate {
                    name: peer.name.clone(),
                    node_id: peer.node_id,
                    endpoint: endpoint.clone(),
                    tier: *tier,
                    expires_at: None,
                    max_concurrent_requests: peer.max_concurrent_requests,
                    max_bytes_per_sec: peer.max_bytes_per_sec,
                    rollout_wave: None,
                    previous_generation: false,
                });
            }
        }
        out.sort_by(|left, right| {
            left.tier
                .cmp(&right.tier)
                .then_with(|| left.node_id.cmp(&right.node_id))
                .then_with(|| left.name.cmp(&right.name))
        });
        Ok(out)
    }

    async fn authorize(
        &self,
        namespace: &CacheNamespace,
        peer: &NodeId,
    ) -> Result<Option<CachePeerGrant>, NodError> {
        namespace.validate()?;
        let Some(configured) = self
            .peers
            .values()
            .find(|configured| &configured.node_id == peer)
        else {
            return Ok(None);
        };
        if !configured.grants(namespace) {
            return Ok(None);
        }
        Ok(Some(CachePeerGrant {
            node_id: *peer,
            max_concurrent_requests: configured.max_concurrent_requests,
            max_bytes_per_sec: configured.max_bytes_per_sec,
        }))
    }

    async fn list_peers(
        &self,
        namespace: Option<&CacheNamespace>,
        _now: Timestamp,
    ) -> Result<Vec<CachePeerStatus>, NodError> {
        let mut out = Vec::new();
        for peer in self.peers.values() {
            if let Some(namespace) = namespace {
                if !peer.grants(namespace) {
                    continue;
                }
            }
            out.push(CachePeerStatus {
                name: peer.name.clone(),
                node_id: peer.node_id,
                endpoint: peer.endpoint.clone(),
                tiers: peer.tiers.clone(),
                namespaces: peer.namespaces.clone(),
                authoritative: true,
                available: peer.endpoint.is_some(),
                max_concurrent_requests: peer.max_concurrent_requests,
                max_bytes_per_sec: peer.max_bytes_per_sec,
            });
        }
        out.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.node_id.cmp(&right.node_id))
        });
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::capability::NodeCapabilityId;
    use nod_domain::time::from_unix_secs;

    fn peer(seed: u8, namespaces: Vec<&str>, caps: Vec<&str>) -> NodePeerConfig {
        NodePeerConfig {
            node_id: nod_domain::identity::NodeKeypair::from_secret_bytes([seed; 32])
                .node_id()
                .to_hex(),
            endpoint: Some("nod-iroh:v1:test".into()),
            expected_capabilities: caps
                .into_iter()
                .map(|id| NodeCapabilityId::parse(id).unwrap())
                .collect(),
            namespaces: namespaces.into_iter().map(String::from).collect(),
            store_serve: false,
            max_concurrent_requests: Some(2),
            max_bytes_per_sec: Some(1024),
        }
    }

    #[tokio::test]
    async fn explicit_grants_and_peer_listing_are_deterministic_and_default_deny() {
        let mut peers = BTreeMap::new();
        peers.insert(
            "cache".into(),
            peer(
                1,
                vec!["default"],
                vec![builtin::STORE_SERVE, builtin::CACHE_SERVE],
            ),
        );
        peers.insert(
            "untrusted".into(),
            peer(2, Vec::new(), vec![builtin::STORE_SERVE]),
        );
        peers.insert(
            "edge-cache".into(),
            peer(3, vec!["default"], vec![builtin::CACHE_PEER]),
        );
        let dir = ConfiguredCachePeerDiscovery::from_peers(&peers).unwrap();
        let namespace = CacheNamespace::default();
        let root = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
        let candidates = dir.candidates(&namespace, root).await.unwrap();
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[0].tier, CacheTier::Tier0);
        assert_eq!(candidates[1].tier, CacheTier::Tier1b);
        assert_eq!(candidates[2].tier, CacheTier::Tier2);
        assert_eq!(candidates[0].max_concurrent_requests, 2);
        let peer_id = NodeId::parse_hex(
            &nod_domain::identity::NodeKeypair::from_secret_bytes([2; 32])
                .node_id()
                .to_hex(),
        )
        .unwrap();
        assert!(dir.authorize(&namespace, &peer_id).await.unwrap().is_none());
        let cache_id = NodeId::parse_hex(&peers["cache"].node_id).unwrap();
        let grant = dir.authorize(&namespace, &cache_id).await.unwrap().unwrap();
        assert_eq!(grant.max_concurrent_requests, 2);
        assert_eq!(grant.max_bytes_per_sec, 1024);
        let listed = dir
            .list_peers(Some(&namespace), from_unix_secs(1))
            .await
            .unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].name, "cache");
        assert_eq!(listed[0].tiers, vec![CacheTier::Tier0, CacheTier::Tier2]);
        assert_eq!(listed[1].name, "edge-cache");
        assert_eq!(listed[1].tiers, vec![CacheTier::Tier1b]);
        let all = dir.list_peers(None, from_unix_secs(1)).await.unwrap();
        assert_eq!(all.len(), 3);
    }
}
