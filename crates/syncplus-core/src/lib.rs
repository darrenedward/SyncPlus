// These domain APIs intentionally keep rich typed errors and evidence-bearing
// values together. Their layout and constructor shapes are part of the safety
// contract, so the size/argument-count lints are not actionable refactors here.
#![allow(
    clippy::if_same_then_else,
    clippy::large_enum_variant,
    clippy::result_large_err,
    clippy::too_many_arguments,
    clippy::type_complexity
)]

mod analysis;
mod backup;
mod baseline;
mod config_transfer;
mod conflict;
mod evidence;
mod local_mount;
mod mirror_deletion;
mod model;
mod parser;
mod precheck;
mod preserved_copy;
mod process;
mod reconciliation;
mod removal;
mod replacement;
mod resolution;
mod resolution_run;
mod restore;
mod runner;
mod scheduler;
mod scope_lock;
mod ssh;
mod ssh_host;
mod ssh_workflow;
mod storage;
mod transfer;
mod verification;
mod volume;
mod workflow;

pub use analysis::{
    AnalysisError, AnalysisOutcome, AnalysisRevision, ApprovedSyncScope, ConfirmedPlan,
    FreshAnalysis, InventoryItem, ItemMetadata, ItemType, OneWayPlan, PeerInventory, PeerSide,
    PlanAction, PlanActionKind, PlanError, PlanSummary, ScopeDecision, SourceInventory,
};
pub use backup::{BackupError, DatabaseBackupManager, ValidatedBackup};
pub use baseline::{
    MirrorEquality, SyncBaseline, SyncBaselineComparison, SyncBaselineItem, SyncBaselineItemState,
    SyncBaselineItemStatus,
};
pub use config_transfer::{ConfigurationImportPreview, ConfigurationTransferError};
pub use conflict::{
    ConflictEntry, ConflictEntryKey, ConflictEvidence, ConflictKind, ConflictReview,
    FileReviewClassification,
};
pub use evidence::{
    ActionId, ActionJournalEntry, ActionOutcome, ActionReason, ApplicationDatabase, FileIdentity,
    JournalEvent, MirrorResolutionOutcome, MirrorResolutionReportItem, MirrorResolutionReviewState,
    MissedScheduleDecision, MissedScheduleNotice, NotificationDeliveryError, PlanRecord,
    PreActionState, RecoveryEvidence, RecoveryResolution, RemovalResult, RunEvidenceStore,
    RunExecutionResult, RunLifecycle, RunReport, RunReportItem, RunReportStatus, RunSnapshot,
    SchedulerEvent, SchedulerEventKind, SchedulerNotification, SchedulerNotificationAction,
    SchedulerNotificationSink, StorageError,
};
pub use mirror_deletion::{
    ConfirmedMirrorDeletionPlan, MirrorDeletionAction, MirrorDeletionCandidate,
    MirrorDeletionChoice, MirrorDeletionDecision, MirrorDeletionError, MirrorDeletionEvidence,
    MirrorDeletionOutcome, MirrorDeletionPlan, MirrorDeletionResult, MirrorDeletionReview,
};
pub use model::{
    ActiveRunState, AuthorizationSnapshot, CoreError, DeletionMethod, MetadataRequirements,
    OneWaySource, PartialTransferPolicy, Peer, PeerEndpoint, ProfileSnapshot, ProfileSnapshotId,
    RetryPolicy, RunEvent, RunId, RunState, SafetyViolation, SavedSecretReference,
    SecretReferenceError, SpecialistMetadataRequirements, SshAuthentication, SshPeer, SshPeerError,
    SyncMode, SyncOptions, SyncProfile, SyncRun, TerminalOutcome,
};
pub use parser::{
    ItemizedRecord, ParseDiagnostic, ParsedOutput, ParsedTransferOutput, ProgressRecord,
    TransferOutputParser,
};
pub use precheck::{
    AccessSnapshot, DestinationNamingPolicy, ExecutionPermit, LocalPrecheckProbe, NamingConflict,
    NamingRule, PathRiskLevel, PathRiskWarning, PermissionIssue, PrecheckBlocked, PrecheckBlocker,
    PrecheckBlockerKind, PrecheckError, PrecheckErrorKind, PrecheckFailure, PrecheckLease,
    PrecheckProbe, PrecheckResult, RemoteAccessRequirements, RemotePrecheckBlocked,
    RemotePrecheckBlocker, RemotePrecheckBlockerKind, RemotePrecheckError,
    RemotePrecheckObservation, RemotePrecheckPermit, RemotePrecheckProfileError,
    RemotePrecheckRequest, RemotePrecheckResult, RemoteRsyncCapability, RemoteSha256Capability,
    RemoteTrashCapability, RemoteTrashCapabilityError, RunPrecheck, SpecialistMetadataCapabilities,
    SshRemotePrecheck, SshRemotePrecheckProbe,
};
pub use preserved_copy::{
    PreservedCopyError, PreservedCopyExecutionError, PreservedCopyExecutionItem,
    PreservedCopyExecutionOutcome, PreservedCopyExecutionReport, PreservedCopyExecutor,
    PreservedCopyPlan, PreservedCopyPlanner, PreservedCopyReportItem, PreservedCopyReviewState,
    PreservedPathInventory,
};
pub use process::{
    EnvironmentBinding, ProcessArgument, ProcessInvocation, ProcessSpecError, ProcessSpecification,
    RemoteHelperInvocation, RemoteHelperKind, RsyncFlag, SshTarget, SshTransport,
    ValidatedSyncOptions,
};
pub use reconciliation::{
    CompletionReconciliation, InventorySnapshotItem, ReconciliationFinding,
    ReconciliationFindingKind, ReconciliationReason, SourceDrainStatus, SourceInventorySnapshot,
};
pub use removal::{RecoveryMethod, RemovalReceipt, SafeDeleteError, SafeDeleteExecutor};
pub use replacement::{ReplacementError, VerifiedReplacement};
pub use resolution::{
    ConfirmedConflictResolutionPlan, ConflictDecision, ConflictResolution,
    ConflictResolutionAction, ConflictResolutionError, ConflictResolutionPlan, ResolutionOperation,
};
pub use resolution_run::{
    ConfirmedResolutionRun, FilesystemResolutionExecutor, ResolutionActionExecutor,
    ResolutionExecutionReport, ResolutionRun, ResolutionRunError, ResolutionRunOutcome,
    ResolutionRunResult,
};
pub use restore::{
    CollisionSafeRestore, RecoveryProvenance, RecoveryVerificationState, RestoreError,
    RestoreJournalEvent, RestoreOutcome,
};
pub use runner::{ProcessError, ProcessOutcome, ProcessSupervisor};
pub use scheduler::{
    BackgroundScheduler, ScheduledRun, SchedulerClock, SchedulerError, SystemSchedulerClock,
};
pub use scope_lock::{
    PeerScope, PeerScopeLock, PeerScopeLockRegistry, ScopeLockConflict, ScopeLockError,
    ScopeLockOwner,
};
pub use ssh::{
    AskpassError, AskpassProvider, CredentialAvailability, CredentialResolutionError,
    CredentialResolver, DesktopKeyring, PasswordSource, ResolvedSshCredential, SSH_KEYRING_SERVICE,
    SecretStore, SecretStoreError, SecretValue, SshRunMode, SystemCredentialAvailability,
};
pub use ssh_host::{
    HostTrustDecision, HostTrustError, HostTrustMode, HostTrustStoreError, SshHost,
    SshHostFingerprint, SshHostFingerprintError, SshHostIdentityError, SshHostIdentityProbe,
    SshHostTrustController, SshHostTrustPermit,
};
pub use ssh_workflow::{
    SshMetadataProof, SshRecoveryBoundary, SshRunBackend, SshRunError, SshTransferBoundary,
    SshTransferEvidence, SshTransferRequest,
};
pub use storage::{
    AnalysisConfiguration, ApplicationMode, ApplicationSettings, PersistedSyncProfile,
    ScheduleDefinition, SyncProfileId, ThemePreference,
};
pub use transfer::{ControlledTransfer, TransferError};
pub use verification::{
    ContentProof, FileMetadataProof, SourceObservation, VerificationError, VerifiedTransferProof,
    verify_content, verify_content_with_cancel,
};
pub use volume::{VolumeIdentity, VolumeIdentityError};
pub use workflow::{RunWorkflow, WorkflowError};

#[cfg(test)]
mod contract_tests;

#[cfg(test)]
mod process_tests;

#[cfg(test)]
mod analysis_tests;

#[cfg(test)]
mod conflict_tests;

#[cfg(test)]
mod resolution_tests;

#[cfg(test)]
mod resolution_run_tests;

#[cfg(test)]
mod preserved_copy_tests;

#[cfg(test)]
mod config_transfer_tests;
#[cfg(test)]
mod storage_tests;

#[cfg(test)]
mod sqlite_recovery_gate_tests;

#[cfg(test)]
mod baseline_tests;

#[cfg(test)]
mod mirror_deletion_tests;

#[cfg(test)]
mod evidence_tests;
#[cfg(test)]
mod precheck_tests;

#[cfg(test)]
mod scope_lock_tests;

#[cfg(test)]
mod volume_tests;

#[cfg(test)]
mod removal_tests;
#[cfg(test)]
mod restore_tests;

#[cfg(test)]
mod release_gate_tests;
#[cfg(all(test, unix))]
mod ssh_safety_matrix_tests;
