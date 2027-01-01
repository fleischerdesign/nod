//! Adapter module: reconciler state storage.

pub mod agent_store;
pub mod approval_store;
pub mod audit_store;
pub mod authority_store;
pub mod boot_assessment;
pub mod coordinator_snapshot;
pub mod daemon_approval;
pub mod daemon_audit;
pub mod enrollment_registry;
pub mod event_journal;
pub mod gitops_rollout;
pub mod integration_lock;
pub mod json_sync_state;
pub mod local_rollback;
pub mod platform_policy_store;
pub mod pull_permit;
pub mod release_authorization;
pub mod release_authorization_directory;
pub mod runtime_lock;
pub mod shared;
pub mod sync_lock;

pub use agent_store::FileAgentCredentialStore;
pub use approval_store::PrivateApprovalStore;
pub use audit_store::{AuditPublicKeyFile, LocalAuditStore, PrivateAuditStore};
pub use authority_store::PrivateAuthorityStore;
pub use boot_assessment::PrivateBootAssessmentStore;
pub use coordinator_snapshot::FileCoordinatorSnapshotStore;
pub use daemon_approval::DaemonApprovalStore;
pub use daemon_audit::DaemonAuditStore;
pub use enrollment_registry::{
    EnrollmentStoreFailpoint, FileEnrollmentRegistryStore, DEFAULT_REGISTRY_LOCK_TIMEOUT,
};
pub use event_journal::{
    InMemoryEventLog, JsonlEventLog, TokioEventBroadcast, DEFAULT_BROADCAST_CAPACITY,
    EVENT_ARCHIVE_COUNT, MAX_EVENT_FILE_BYTES,
};
pub use gitops_rollout::JsonGitOpsRolloutStore;
pub use json_sync_state::{JsonSyncStateStore, RuntimeLock, SyncLock};
pub use local_rollback::PrivateLocalRollbackStore;
pub use platform_policy_store::PrivatePlatformPolicyStore;
pub use pull_permit::PrivatePullPermitStore;
pub use release_authorization::PrivateReleaseAuthorizationStore;
pub use release_authorization_directory::ReleaseAuthorizationDirectory;
pub use runtime_lock::FileRuntimeLock;
pub use sync_lock::FileSyncLock;
