//! Build-system adapters (Nix first) and build campaign state persistence.

pub mod nix;
pub mod state;

pub use nix::{
    compare_nix_rebuild_digests, nix_descriptor, parse_nix_action_payload, NixActionPayload,
    NixAdapterConfig, NixBuildAdapter, NixBuildExecutor, NixBuildPlanner, NixBuildVerifier,
    NixFixedOutput, NixOutputPayload, NIX_ACTION_KIND, NIX_ACTION_SCHEMA_VERSION, NIX_ADAPTER_ID,
    NIX_ADAPTER_VERSION, NIX_REBUILD_OPT_IN_SETTING,
};
pub use state::JsonBuildCampaignStore;
