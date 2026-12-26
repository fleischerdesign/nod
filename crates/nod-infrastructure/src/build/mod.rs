//! Build-system adapters (Nix first) and build campaign state persistence.

pub mod builder_state;
pub mod campaign_lock;
pub mod nix;
pub mod nix_store;
pub mod remote_transfer;
pub mod state;
pub mod transfer;
pub mod transport;

pub use builder_state::{PrivateBuildBuilderStateStore, BUILD_BUILDER_STATE_FILE};
pub use campaign_lock::{campaign_lock_path, FileBuildCampaignLock};
pub use nix::{
    compare_nix_rebuild_digests, nix_descriptor, parse_nix_action_payload, NixActionPayload,
    NixAdapterConfig, NixBuildAdapter, NixBuildExecutor, NixBuildPlanner, NixBuildVerifier,
    NixFixedOutput, NixOutputPayload, NIX_ACTION_KIND, NIX_ACTION_SCHEMA_VERSION, NIX_ADAPTER_ID,
    NIX_ADAPTER_VERSION, NIX_REBUILD_OPT_IN_SETTING,
};
pub use nix_store::LocalNixStoreAdapter;
pub use remote_transfer::RemoteBuildArtifactTransfer;
pub use state::JsonBuildCampaignStore;
pub use transfer::{build_artifacts_root, distinct_store_paths, LocalBuildArtifactTransfer};
pub use transport::NodeProtocolBuildTransport;
