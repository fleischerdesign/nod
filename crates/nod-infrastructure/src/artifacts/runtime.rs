//! Runtime assembly of the generic artifact cache, Iroh blobs data plane and
//! optional HTTP cache source.

use std::sync::Arc;

use nod_application::artifacts::ArtifactService;
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::artifact::ArtifactSourcePort;

use crate::artifacts::cache::LocalArtifactCache;
use crate::artifacts::http_cache::HttpArtifactCache;
use crate::artifacts::iroh_blobs::IrohArtifactDataPlane;
use crate::identity_store::FileOperationJournalStore;
use crate::state::shared::ensure_state_layout;
use crate::transport::{IrohBindOptions, IrohTransport};

/// Running artifact service owned by a node runtime or a CLI store command.
pub struct RuntimeArtifacts {
    cache: Arc<LocalArtifactCache>,
    data_plane: Option<Arc<IrohArtifactDataPlane>>,
    service: Arc<ArtifactService>,
}

impl RuntimeArtifacts {
    /// Starts the artifact service for `config`, attaching to `iroh` when one
    /// is running.
    pub async fn start(
        config: &NodeConfig,
        keypair: Option<&NodeKeypair>,
        iroh: Option<&Arc<IrohTransport>>,
    ) -> Result<Self, NodError> {
        if !config.artifacts.enabled {
            return Err(NodError::config(
                "artifact service is disabled; set [artifacts] enabled = true",
            ));
        }
        ensure_state_layout(&config.state.root).map_err(|error| {
            NodError::config(format!(
                "cannot prepare state directory {}: {error}",
                config.state.root.display()
            ))
        })?;
        let cache_dir = config.artifacts.resolved_cache_dir(&config.state);
        let cache = Arc::new(LocalArtifactCache::open(&cache_dir).await?);
        let trust = config.artifacts.artifact_trust_policy()?;
        let limits = config.artifacts.limits();
        let journal = Arc::new(FileOperationJournalStore::for_state(&config.state.root));
        let mut service = ArtifactService::new(cache.clone(), cache.clone())
            .with_journal(journal)
            .with_trust(trust.clone())
            .with_limits(limits);
        if let Some(keypair) = keypair {
            service = service.with_signer(Arc::new(keypair.clone()));
        }
        let data_plane = if let Some(iroh) = iroh {
            let data_plane = IrohArtifactDataPlane::new(
                cache.clone(),
                iroh.endpoint(),
                trust.trusted_nodes.clone(),
            );
            data_plane.attach(iroh)?;
            service = service.with_source(data_plane.clone() as Arc<dyn ArtifactSourcePort>);
            if let Ok(ticket) = iroh.ticket().and_then(|ticket| ticket.encode()) {
                service = service.with_local_ticket(ticket);
            }
            Some(data_plane)
        } else {
            None
        };
        if let Some(http) = &config.artifacts.http_cache {
            let http_source = HttpArtifactCache::from_config(http)?;
            service = service.with_source(http_source as Arc<dyn ArtifactSourcePort>);
        }
        let service = Arc::new(service);
        Ok(Self {
            cache,
            data_plane,
            service,
        })
    }

    /// Binds a standalone Iroh endpoint (advertising the blobs ALPN) and starts
    /// the artifact service attached to it.
    pub async fn start_standalone_iroh(
        config: &NodeConfig,
        keypair: &NodeKeypair,
    ) -> Result<(Self, Arc<IrohTransport>), NodError> {
        if !config.transport.iroh.enabled {
            return Err(NodError::config(
                "artifact Iroh transfer requires [transport.iroh] enabled = true",
            ));
        }
        let iroh = IrohTransport::bind_with_options(
            &config.transport.iroh,
            keypair,
            IrohBindOptions {
                additional_alpns: vec![::iroh_blobs::ALPN.to_vec()],
                ..Default::default()
            },
        )
        .await
        .map_err(|error| NodError::config(format!("cannot start Iroh transport: {error}")))?;
        let runtime = Self::start(config, Some(keypair), Some(&iroh)).await?;
        Ok((runtime, iroh))
    }

    /// The artifact use-case service.
    pub fn service(&self) -> Arc<ArtifactService> {
        self.service.clone()
    }

    /// The local content-addressed cache.
    pub fn cache(&self) -> Arc<LocalArtifactCache> {
        self.cache.clone()
    }

    /// The Iroh blobs data plane, when an endpoint is attached.
    pub fn data_plane(&self) -> Option<Arc<IrohArtifactDataPlane>> {
        self.data_plane.clone()
    }

    /// Shuts down the data-plane access-control task and blob store.
    pub async fn shutdown(&self) {
        if let Some(data_plane) = &self.data_plane {
            data_plane.shutdown().await;
        }
        self.cache.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::node_config::{IrohRelayMode, IrohTransportConfig, TransportConfig};
    use nod_domain::ports::transport::TransportPort;

    #[tokio::test]
    async fn standalone_serving_bind_conflict_returns_actionable_error_without_fallback() {
        let daemon_config = IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::DirectOnly,
            bind_addr: Some("127.0.0.1".into()),
            ipv4: true,
            ipv6: false,
            ..Default::default()
        };
        let daemon_keypair = NodeKeypair::from_secret_bytes([31; 32]);
        let daemon = IrohTransport::bind(&daemon_config, &daemon_keypair)
            .await
            .unwrap();
        let occupied_port = daemon
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .expect("daemon endpoint has a bound socket")
            .port();

        let config = NodeConfig {
            transport: TransportConfig {
                iroh: IrohTransportConfig {
                    port: occupied_port,
                    ..daemon_config
                },
                tls_fallback: None,
            },
            ..Default::default()
        };
        let keypair = NodeKeypair::from_secret_bytes([32; 32]);
        let error = RuntimeArtifacts::start_standalone_iroh(&config, &keypair)
            .await
            .err()
            .expect("serving runtime must fail when the configured port is occupied");
        assert!(matches!(error, NodError::Config { .. }), "got: {error:?}");
        let message = error.to_string();
        assert!(
            message.contains(&format!("127.0.0.1:{occupied_port}")),
            "got: {message}"
        );
        assert!(message.contains("already in use"), "got: {message}");
        assert!(message.contains("nod-daemon"), "got: {message}");
        assert!(
            message.contains("daemon control/rollout path"),
            "got: {message}"
        );
        assert!(
            message.contains("stop the conflicting process"),
            "got: {message}"
        );
        assert!(
            message.contains("transport.iroh.bind_addr/port"),
            "got: {message}"
        );

        daemon.close().await.unwrap();
    }
}
