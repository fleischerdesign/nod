//! Node runtime transport lifecycle: starts configured transport adapters and
//! publishes their secret-free readiness/address state into the node
//! descriptor.

use std::sync::Arc;

use nod_domain::capability::NodeTransportDescriptor;
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::{IrohRelayMode, NodeConfig};
use nod_domain::ports::transport::TransportPort;
use nod_infrastructure::artifacts::ARTIFACT_BLOBS_ALPN;
use nod_infrastructure::transport::{
    IrohBindOptions, IrohPortPolicy, IrohTransport, TlsFallbackTransport,
};

/// Running transport adapters owned by one daemon runtime.
pub struct RuntimeTransports {
    iroh: Option<Arc<IrohTransport>>,
    tls_fallback: Option<Arc<TlsFallbackTransport>>,
}

impl RuntimeTransports {
    /// Starts all transports enabled in `config`.
    ///
    /// Local-only configurations (no Iroh and no TLS fallback) return an empty
    /// set without requiring identity material.
    pub async fn start(
        config: &NodeConfig,
        keypair: Option<&NodeKeypair>,
    ) -> Result<Self, NodError> {
        let iroh = if config.transport.iroh.enabled {
            let keypair = keypair.ok_or_else(|| {
                NodError::config(
                    "transport.iroh is enabled but no node identity keypair is loaded; configure identity.key_path or identity.node_id",
                )
            })?;
            let options = IrohBindOptions {
                additional_alpns: if config.artifacts.enabled {
                    vec![ARTIFACT_BLOBS_ALPN.to_vec()]
                } else {
                    Vec::new()
                },
                // The daemon owns the stable configured port advertised in
                // inventory/flake peerEndpoint and never falls back to the
                // standalone CLI port range.
                port_policy: IrohPortPolicy::Fixed,
                ..Default::default()
            };
            Some(
                IrohTransport::bind_with_options(&config.transport.iroh, keypair, options)
                    .await
                    .map_err(|error| {
                        NodError::config(format!("cannot start Iroh transport: {error}"))
                    })?,
            )
        } else {
            None
        };

        let tls_fallback = match &config.transport.tls_fallback {
            Some(tls) if tls.enabled => {
                let keypair = keypair.ok_or_else(|| {
                    NodError::config(
                        "transport.tls_fallback is enabled but no node identity keypair is loaded; configure identity.key_path or identity.node_id",
                    )
                })?;
                Some(
                    TlsFallbackTransport::from_node_config(tls, keypair).map_err(|error| {
                        NodError::config(format!("cannot start TLS fallback transport: {error}"))
                    })?,
                )
            }
            _ => None,
        };

        Ok(Self { iroh, tls_fallback })
    }

    /// Whether an Iroh endpoint was started.
    pub fn has_iroh(&self) -> bool {
        self.iroh.is_some()
    }

    /// The running Iroh adapter, when enabled.
    pub fn iroh(&self) -> Option<&Arc<IrohTransport>> {
        self.iroh.as_ref()
    }

    /// The TLS fallback client adapter, when enabled.
    pub fn tls_fallback(&self) -> Option<&Arc<TlsFallbackTransport>> {
        self.tls_fallback.as_ref()
    }

    /// Builds the transport descriptor entries advertised in node status.
    pub fn descriptors(&self, config: &NodeConfig) -> Vec<NodeTransportDescriptor> {
        let mut descriptors = Vec::new();
        if let Some(iroh) = &self.iroh {
            let status = iroh.status();
            let connected_relays = status
                .relays
                .iter()
                .filter(|relay| relay.connected)
                .map(|relay| relay.url.clone())
                .collect();
            let detail = if status.relays.iter().any(|relay| relay.error.is_some()) {
                Some(
                    status
                        .relays
                        .iter()
                        .filter_map(|relay| {
                            relay
                                .error
                                .as_ref()
                                .map(|error| format!("{}: {error}", relay.url))
                        })
                        .collect::<Vec<_>>()
                        .join("; "),
                )
            } else {
                None
            };
            descriptors.push(NodeTransportDescriptor {
                transport: "iroh".into(),
                enabled: true,
                ready: status.ready,
                address: (!status.ticket.is_empty()).then_some(status.ticket),
                relay_mode: Some(relay_mode_label(config.transport.iroh.relay_mode).into()),
                relay_urls: config.transport.iroh.relay_urls.clone(),
                connected_relays,
                detail,
            });
        }
        if let Some(tls) = &self.tls_fallback {
            let status = tls.status();
            descriptors.push(NodeTransportDescriptor {
                transport: "tls_fallback".into(),
                enabled: true,
                ready: status.ready,
                address: Some(status.endpoint),
                relay_mode: None,
                relay_urls: Vec::new(),
                connected_relays: Vec::new(),
                detail: None,
            });
        }
        descriptors
    }

    /// Gracefully closes all started transports.
    pub async fn shutdown(&self) {
        if let Some(iroh) = &self.iroh {
            if let Err(error) = iroh.close().await {
                tracing::warn!(%error, "Iroh transport shutdown failed");
            }
        }
        if let Some(tls) = &self.tls_fallback {
            if let Err(error) = tls.close().await {
                tracing::warn!(%error, "TLS fallback transport shutdown failed");
            }
        }
    }
}

fn relay_mode_label(mode: IrohRelayMode) -> &'static str {
    match mode {
        IrohRelayMode::Disabled => "disabled",
        IrohRelayMode::DirectOnly => "direct_only",
        IrohRelayMode::Configured => "configured",
        IrohRelayMode::Default => "default",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::node_config::NodeConfig;

    #[tokio::test]
    async fn local_only_config_starts_no_transports() {
        let config = NodeConfig::default();
        let transports = RuntimeTransports::start(&config, None).await.unwrap();
        assert!(!transports.has_iroh());
        assert!(transports.tls_fallback().is_none());
        assert!(transports.descriptors(&config).is_empty());
    }

    #[tokio::test]
    async fn iroh_enabled_without_identity_fails_closed() {
        let config = NodeConfig::parse(
            "[transport.iroh]\nenabled = true\nbind_addr = \"127.0.0.1\"\nipv6 = false\n",
        )
        .unwrap();
        let error = RuntimeTransports::start(&config, None).await.err().unwrap();
        assert!(error.to_string().contains("no node identity keypair"));
    }

    #[tokio::test]
    async fn iroh_start_publishes_ready_ticket_and_shuts_down() {
        let config = NodeConfig::parse(
            "[transport.iroh]\nenabled = true\nbind_addr = \"127.0.0.1\"\nipv4 = true\nipv6 = false\nport = 0\n",
        )
        .unwrap();
        let keypair = NodeKeypair::from_secret_bytes([44; 32]);
        let transports = RuntimeTransports::start(&config, Some(&keypair))
            .await
            .unwrap();
        let descriptors = transports.descriptors(&config);
        assert_eq!(descriptors.len(), 1);
        assert_eq!(descriptors[0].transport, "iroh");
        assert!(descriptors[0].ready);
        assert_eq!(descriptors[0].relay_mode.as_deref(), Some("direct_only"));
        let ticket = descriptors[0].address.as_deref().unwrap();
        assert!(ticket.starts_with("nod-iroh:v1:"));
        let parsed = nod_infrastructure::transport::IrohEndpointTicket::parse(ticket).unwrap();
        assert_eq!(parsed.node_id().unwrap(), keypair.node_id());
        transports.shutdown().await;
        assert!(!transports.iroh().unwrap().status().ready);
    }

    fn free_loopback_port() -> u16 {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        port
    }

    fn free_loopback_range(span: u16, excluded: u16) -> nod_domain::node_config::PortRange {
        for _ in 0..256 {
            let start = free_loopback_port();
            let end = match start.checked_add(span - 1) {
                Some(end) => end,
                None => continue,
            };
            if excluded >= start && excluded <= end {
                continue;
            }
            let mut sockets = Vec::new();
            let mut free = true;
            for port in start..=end {
                match std::net::UdpSocket::bind(("127.0.0.1", port)) {
                    Ok(socket) => sockets.push(socket),
                    Err(_) => {
                        free = false;
                        break;
                    }
                }
            }
            drop(sockets);
            if free {
                return nod_domain::node_config::PortRange { start, end };
            }
        }
        panic!("could not allocate a free contiguous loopback UDP range");
    }

    #[tokio::test]
    async fn daemon_fixed_port_wins_over_configured_standalone_range() {
        let fixed_port = free_loopback_port();
        let range = free_loopback_range(2, fixed_port);
        let config = NodeConfig::parse(&format!(
            "[transport.iroh]\nenabled = true\nrelay_mode = \"direct_only\"\nbind_addr = \"127.0.0.1\"\nipv4 = true\nipv6 = false\nport = {fixed_port}\nstandalone_port_range = {{ start = {}, end = {} }}\n",
            range.start, range.end
        ))
        .unwrap();
        let keypair = NodeKeypair::from_secret_bytes([46; 32]);
        let transports = RuntimeTransports::start(&config, Some(&keypair))
            .await
            .unwrap();
        let bound_port = transports
            .iroh()
            .unwrap()
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .unwrap()
            .port();
        assert_eq!(bound_port, fixed_port);
        assert_ne!(bound_port, range.start);
        transports.shutdown().await;
    }

    #[tokio::test]
    async fn daemon_fixed_never_falls_back_to_standalone_range_on_conflict() {
        let config = NodeConfig::parse(
            "[transport.iroh]\nenabled = true\nrelay_mode = \"direct_only\"\nbind_addr = \"127.0.0.1\"\nipv4 = true\nipv6 = false\nport = 0\n",
        )
        .unwrap();
        let first_key = NodeKeypair::from_secret_bytes([47; 32]);
        let first = RuntimeTransports::start(&config, Some(&first_key))
            .await
            .unwrap();
        let occupied_port = first
            .iroh()
            .unwrap()
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .unwrap()
            .port();
        let range = free_loopback_range(2, occupied_port);
        let conflict_config = NodeConfig::parse(&format!(
            "[transport.iroh]\nenabled = true\nrelay_mode = \"direct_only\"\nbind_addr = \"127.0.0.1\"\nipv4 = true\nipv6 = false\nport = {occupied_port}\nstandalone_port_range = {{ start = {}, end = {} }}\n",
            range.start, range.end
        ))
        .unwrap();
        let error = RuntimeTransports::start(
            &conflict_config,
            Some(&NodeKeypair::from_secret_bytes([48; 32])),
        )
        .await
        .err()
        .expect("daemon fixed bind must fail instead of falling back to the standalone range");
        assert!(matches!(error, NodError::Config { .. }), "got: {error:?}");
        let message = error.to_string();
        assert!(
            message.contains(&format!("127.0.0.1:{occupied_port}")),
            "got: {message}"
        );
        assert!(message.contains("already in use"), "got: {message}");
        first.shutdown().await;
    }

    #[tokio::test]
    async fn artifacts_service_attaches_to_the_shared_iroh_endpoint() {
        let temp = tempfile::tempdir().unwrap();
        let config = NodeConfig::parse(&format!(
            "[transport.iroh]\nenabled = true\nbind_addr = \"127.0.0.1\"\nipv4 = true\nipv6 = false\nport = 0\n[state]\nroot = \"{}\"\n[artifacts]\nenabled = true\n",
            temp.path().display()
        ))
        .unwrap();
        let keypair = NodeKeypair::from_secret_bytes([45; 32]);
        let transports = RuntimeTransports::start(&config, Some(&keypair))
            .await
            .unwrap();
        let artifacts = nod_infrastructure::artifacts::RuntimeArtifacts::start(
            &config,
            Some(&keypair),
            transports.iroh(),
        )
        .await
        .unwrap();
        assert!(artifacts.data_plane().is_some());
        assert!(artifacts.service().local_ticket().is_some());
        artifacts.shutdown().await;
        transports.shutdown().await;
    }
}
