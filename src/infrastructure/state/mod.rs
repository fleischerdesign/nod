//! Adapter module: reconciler state storage.

pub mod agent_store;
pub mod approval_store;
pub mod daemon_approval;
pub mod event_journal;
pub mod json_sync_state;
pub mod provider_lock;
pub(crate) mod shared;
pub mod sync_lock;

pub use agent_store::FileAgentCredentialStore;
pub use approval_store::{FileApprovalStore, PrivateApprovalStore};
pub use daemon_approval::DaemonApprovalStore;
pub use event_journal::{
    InMemoryEventLog, JsonlEventLog, TokioEventBroadcast, DEFAULT_BROADCAST_CAPACITY,
    EVENT_ARCHIVE_COUNT, MAX_EVENT_FILE_BYTES,
};
pub use json_sync_state::{JsonSyncStateStore, SyncLock};
pub use sync_lock::FileSyncLock;
