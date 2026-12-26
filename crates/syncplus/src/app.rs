use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui;
use notify_rust::Notification;

use syncplus_core::{
    ActionOutcome, AnalysisConfiguration, AnalysisOutcome, ApplicationMode, ApplicationSettings,
    AuthorizationSnapshot, BackgroundScheduler, ConfirmedPlan, ConflictDecision, ConflictEntry,
    ConflictEntryKey, ConflictResolution, ConflictReview, DeletionMethod, FreshAnalysis,
    LocalPrecheckProbe, MetadataRequirements, MissedScheduleDecision, MissedScheduleNotice,
    OneWaySource, PartialTransferPolicy, Peer, PeerEndpoint, PeerSide, PersistedSyncProfile,
    PlanActionKind, PrecheckBlockerKind, PrecheckErrorKind, PrecheckResult, RecoveryMethod,
    RemotePrecheckRequest, ResolutionRun, RetryPolicy, RunEvidenceStore, RunExecutionResult, RunId,
    RunLifecycle, RunPrecheck, RunReport, RunReportStatus, SavedSecretReference,
    ScheduleDefinition, SchedulerEvent, SchedulerEventKind, SchedulerNotification,
    SchedulerNotificationAction, SchedulerNotificationSink, SecretStore, SecretStoreError,
    SpecialistMetadataRequirements, SshAuthentication, SyncMode, SyncOptions, SyncProfile,
    SyncProfileId, ThemePreference,
};

use crate::chrome::{self, ChromeAccent, ChromeSurface, OverviewAction};
use crate::folder_dialog::PendingFolderPick;
use crate::theme::{self, BrandTheme, FIELD_HEIGHT, TypeRole, add_singleline, singleline_edit};
use crate::tray::{self, TrayCommand, TrayRuntime};
use crate::workspace::{
    self, AnalysisKind, AnalysisPhase, FolderGate, ReconnectPrompt, WorkspaceTab,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EndpointKind {
    #[default]
    Local,
    Ssh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiValidationError {
    EmptyProfileName,
    EmptyPeerName { peer: &'static str },
    EmptyLocalPath { peer: &'static str },
    EmptySshServer,
    EmptySshUsername,
    InvalidSshPort,
    EmptySshRemotePath,
    MissingIdentity,
    SshAuthenticationRequired,
    InvalidSavedSecretReference,
    SavedSecretUnavailable,
    InvalidRetryAttempts,
    InvalidRetryDelay,
    InvalidBandwidthLimit,
    InvalidScheduleInterval,
    InvalidScheduleTimezone,
    ScheduleRequiresAdvanced,
    DestinationCleanupRequiresAdvanced,
    DeletionMethodRequired,
    CloneEndpointsUnchanged,
    DuplicateEndpointPair,
    CloneAuthorizationConfirmationRequired,
    PermanentRemovalRequiresAdvanced,
    PermanentRemovalAuthorizationRequired,
    PrecheckBlocked,
    ReviewNotReady,
    StrongerConfirmationRequired,
    UnresolvedItems,
    ConflictReviewNotReady,
    ResolutionRequiresMirror,
    ProfileChangedDuringEdit,
    Resolution(String),
    Analysis(String),
    Core(String),
}

const MISSED_SCHEDULE_RUN_NOW_LABEL: &str = "Yes, Run Now";
const MISSED_SCHEDULE_NOT_NOW_LABEL: &str = "No, Not Now";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowCloseDecision {
    HideToTray,
    KeepVisible,
}

fn window_close_decision(tray_available: bool) -> WindowCloseDecision {
    if tray_available {
        WindowCloseDecision::HideToTray
    } else {
        WindowCloseDecision::KeepVisible
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitDecision {
    Exit,
    AskBeforeStopping,
}

fn quit_decision(manual_run_active: bool) -> QuitDecision {
    if manual_run_active {
        QuitDecision::AskBeforeStopping
    } else {
        QuitDecision::Exit
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppView {
    Welcome,
    Profiles,
    Settings,
    Wizard,
    Sync,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebarIcon {
    Overview,
    Profiles,
    SyncWorkspace,
    Settings,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileWizardStep {
    SyncMethod,
    SourceEndpoint,
    DestinationEndpoint,
    ReviewAndSave,
}

fn ui_palette(ui: &egui::Ui) -> BrandTheme {
    BrandTheme::from_ui(ui)
}

impl ProfileWizardStep {
    const ALL: [Self; 4] = [
        Self::SyncMethod,
        Self::SourceEndpoint,
        Self::DestinationEndpoint,
        Self::ReviewAndSave,
    ];

    const fn number(self) -> usize {
        match self {
            Self::SyncMethod => 1,
            Self::SourceEndpoint => 2,
            Self::DestinationEndpoint => 3,
            Self::ReviewAndSave => 4,
        }
    }

    const fn title(self) -> &'static str {
        match self {
            Self::SyncMethod => "Sync method",
            Self::SourceEndpoint => "Source folder",
            Self::DestinationEndpoint => "Destination folder",
            Self::ReviewAndSave => "Review & save",
        }
    }

    const fn previous(self) -> Option<Self> {
        match self {
            Self::SyncMethod => None,
            Self::SourceEndpoint => Some(Self::SyncMethod),
            Self::DestinationEndpoint => Some(Self::SourceEndpoint),
            Self::ReviewAndSave => Some(Self::DestinationEndpoint),
        }
    }

    const fn next(self) -> Option<Self> {
        match self {
            Self::SyncMethod => Some(Self::SourceEndpoint),
            Self::SourceEndpoint => Some(Self::DestinationEndpoint),
            Self::DestinationEndpoint => Some(Self::ReviewAndSave),
            Self::ReviewAndSave => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NotificationTemplate {
    title: &'static str,
    reason: &'static str,
    next_action: &'static str,
}

fn notification_template_for_status(status: RunReportStatus) -> NotificationTemplate {
    match status {
        RunReportStatus::Completed => NotificationTemplate {
            title: "Sync Run completed",
            reason: "All approved actions passed verification and reconciliation.",
            next_action: "Open the Run Report to review the safety evidence.",
        },
        RunReportStatus::Failed => NotificationTemplate {
            title: "Sync Run failed",
            reason: "At least one approved action did not complete safely.",
            next_action: "Open the Run Report and resolve the failure before retrying.",
        },
        RunReportStatus::Cancelled => NotificationTemplate {
            title: "Sync Run cancelled",
            reason: "The run stopped before all approved actions completed.",
            next_action: "Open the Run Report and review unfinished actions before retrying.",
        },
        RunReportStatus::Interrupted => NotificationTemplate {
            title: "Sync Run interrupted",
            reason: "The run stopped at an unexpected process or connection boundary.",
            next_action: "Open Recovery Review before resuming or retrying.",
        },
        RunReportStatus::CompletedWithReviewRequired | RunReportStatus::RecoveryReview => {
            NotificationTemplate {
                title: "Sync Run needs review",
                reason: "Work remains unresolved or crossed an uncertain filesystem boundary.",
                next_action: "Open the Run Report and complete Recovery Review before clearing it.",
            }
        }
        RunReportStatus::ReviewCleared => NotificationTemplate {
            title: "Sync Run review cleared",
            reason: "The required review was explicitly completed after reconciliation.",
            next_action: "Open the Run Report to review the final safety evidence.",
        },
        RunReportStatus::Blocked => NotificationTemplate {
            title: "Sync Run blocked",
            reason: "A safety precheck prevented filesystem mutation.",
            next_action: "Open the Run Report, resolve the blocker, and analyze again.",
        },
        RunReportStatus::InProgress => NotificationTemplate {
            title: "Sync Run started",
            reason: "The approved run is in progress.",
            next_action: "Keep the source protected and review the Run Report when it settles.",
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiNotification {
    title: String,
    reason: String,
    next_action: String,
    run_id: Option<RunId>,
    suppress_desktop: bool,
}

impl UiNotification {
    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }

    pub fn next_action(&self) -> &str {
        &self.next_action
    }

    pub const fn run_id(&self) -> Option<RunId> {
        self.run_id
    }
}

fn notification_for_report(report: &RunReport) -> UiNotification {
    let template = notification_template_for_status(report.status());
    UiNotification {
        title: template.title.to_owned(),
        reason: template.reason.to_owned(),
        next_action: template.next_action.to_owned(),
        run_id: Some(report.run_id()),
        suppress_desktop: suppress_desktop_for_report(report.status()),
    }
}

fn notification_for_scheduler_event(event: &SchedulerEvent) -> UiNotification {
    let notification = event.notification();
    UiNotification {
        title: notification.title().to_owned(),
        reason: notification.reason().to_owned(),
        next_action: notification.next_action().to_owned(),
        run_id: Some(notification.run_id()),
        suppress_desktop: matches!(event.kind(), SchedulerEventKind::ReviewCleared),
    }
}

fn suppress_desktop_for_report(status: RunReportStatus) -> bool {
    matches!(
        status,
        RunReportStatus::ReviewCleared | RunReportStatus::InProgress
    )
}

fn should_post_desktop_notification(window_hidden_to_tray: bool, suppress: bool) -> bool {
    window_hidden_to_tray && !suppress
}

fn desktop_notification_body(reason: &str, next_action: &str) -> String {
    format!("{reason}\n{next_action}")
}

struct DesktopNotificationSink;

impl SchedulerNotificationSink for DesktopNotificationSink {
    fn deliver(
        &mut self,
        notification: &SchedulerNotification,
    ) -> Result<(), syncplus_core::NotificationDeliveryError> {
        deliver_desktop_notification(
            notification.title(),
            notification.reason(),
            notification.next_action(),
        )
        .map_err(|_| syncplus_core::NotificationDeliveryError::Unavailable)
    }
}

fn deliver_desktop_notification(title: &str, reason: &str, next_action: &str) -> Result<(), ()> {
    Notification::new()
        .appname("SyncPlus")
        .summary(title)
        .body(&desktop_notification_body(reason, next_action))
        .show()
        .map(|_| ())
        .map_err(|_| ())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitFlow {
    None,
    ConfirmActive(RunId),
    Stopping(RunId),
}

struct ManualRunCompletion {
    run_id: RunId,
    result: Result<RunReport, String>,
}

struct ProfileAnalysisResult {
    configuration: AnalysisConfiguration,
    precheck: Result<PrecheckResult, String>,
    analysis: Option<Result<FreshAnalysis, String>>,
}

fn analysis_result_matches_current_configuration(
    result: &ProfileAnalysisResult,
    current_profile: &SyncProfile,
    application_mode: ApplicationMode,
    authorizations: AuthorizationSnapshot,
    schedule_enabled: bool,
) -> bool {
    result.configuration.matches(
        current_profile,
        application_mode,
        authorizations,
        schedule_enabled,
    )
}

enum AnalysisWorkerEvent {
    Phase(AnalysisPhase),
    Done(Box<ProfileAnalysisResult>),
}

struct ActiveAnalysis {
    receiver: Receiver<AnalysisWorkerEvent>,
    started: Instant,
    profile_name: String,
    source: String,
    destination: String,
    phase: AnalysisPhase,
    kind: AnalysisKind,
}

struct ActiveManualRun {
    run_id: RunId,
    started: Instant,
    cancel: Arc<AtomicBool>,
    receiver: Receiver<ManualRunCompletion>,
}

impl std::fmt::Display for UiValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyProfileName => formatter.write_str("Profile name is required."),
            Self::EmptyPeerName { peer } => write!(formatter, "{peer} name is required."),
            Self::EmptyLocalPath { peer } => write!(formatter, "{peer} folder is required."),
            Self::EmptySshServer => formatter.write_str("SSH server is required."),
            Self::EmptySshUsername => formatter.write_str("SSH username is required."),
            Self::InvalidSshPort => formatter.write_str("SSH port must be a number from 1 to 65535."),
            Self::EmptySshRemotePath => formatter.write_str("SSH remote folder is required."),
            Self::MissingIdentity => formatter.write_str("Key authentication requires an identity file."),
            Self::SshAuthenticationRequired => {
                formatter.write_str("Choose an SSH authentication method for this cloned endpoint before saving.")
            }
            Self::InvalidSavedSecretReference => {
                formatter.write_str("Saved password authentication requires a valid keyring reference.")
            }
            Self::SavedSecretUnavailable => {
                formatter.write_str("The saved SSH credential is unavailable in the desktop keyring.")
            }
            Self::InvalidRetryAttempts => {
                formatter.write_str("Retry attempts must be a whole number from 1 to 10.")
            }
            Self::InvalidRetryDelay => {
                formatter.write_str("Retry delay must be between 0 and 3,600,000 milliseconds.")
            }
            Self::InvalidBandwidthLimit => formatter.write_str(
                "Bandwidth limit must be empty (unlimited) or a whole number from 1 to 4,000,000 KiB/s.",
            ),
            Self::InvalidScheduleInterval => {
                formatter.write_str("Schedule interval must be a whole number from 1 minute to 7 days.")
            }
            Self::InvalidScheduleTimezone => {
                formatter.write_str("Schedule timezone must be a nonempty value of at most 128 characters.")
            }
            Self::ScheduleRequiresAdvanced => {
                formatter.write_str("Enabling a schedule requires Advanced Mode.")
            }
            Self::DestinationCleanupRequiresAdvanced => {
                formatter.write_str("Destination Cleanup is available only in Advanced Mode.")
            }
            Self::DeletionMethodRequired => {
                formatter.write_str("Choose the Deletion Method in Execution Confirmation before starting this Safe Delete run.")
            }
            Self::CloneEndpointsUnchanged => {
                formatter.write_str("A cloned profile must change at least one endpoint before it can be saved.")
            }
            Self::DuplicateEndpointPair => {
                formatter.write_str("The source and destination endpoint pair is already used by another Sync Profile.")
            }
            Self::CloneAuthorizationConfirmationRequired => formatter.write_str(
                "Review and explicitly confirm the cloned profile's unattended authorization choice before saving.",
            ),
            Self::PermanentRemovalRequiresAdvanced => {
                formatter.write_str("Permanent Removal is available only in Advanced Mode.")
            }
            Self::PermanentRemovalAuthorizationRequired => formatter.write_str(
                "Permanent Removal requires its separate explicit authorization for unattended scheduled runs.",
            ),
            Self::PrecheckBlocked => {
                formatter.write_str("The non-mutating precheck found blockers; execution is not available.")
            }
            Self::ReviewNotReady => {
                formatter.write_str("Run Fresh Analysis before requesting Execution Confirmation.")
            }
            Self::StrongerConfirmationRequired => {
                formatter.write_str("Type the exact high-risk source path before confirming this review.")
            }
            Self::UnresolvedItems => {
                formatter.write_str("Unresolved or unsupported items must be resolved before confirmation.")
            }
            Self::ConflictReviewNotReady => {
                formatter.write_str("Run Fresh Analysis for a Mirror Sync before opening Conflict Review.")
            }
            Self::ResolutionRequiresMirror => {
                formatter.write_str("Conflict Review and Resolution Runs require Mirror Sync.")
            }
            Self::ProfileChangedDuringEdit => formatter.write_str(
                "This Sync Profile changed elsewhere. Reload it before saving your edits.",
            ),
            Self::Resolution(message) => write!(formatter, "Resolution Run could not proceed: {message}"),
            Self::Analysis(message) => write!(formatter, "Fresh Analysis could not be completed: {message}"),
            Self::Core(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for UiValidationError {}

/// Run one due scheduler poll as the invoking OS user. This is the fixed
/// command surface intended for a user-level scheduler registration; it has
/// no shell, root-service, or interactive credential fallback.
pub fn run_background_scheduler_once() -> Result<usize, String> {
    let database_path = RunEvidenceStore::canonical_path().map_err(|error| error.to_string())?;
    let data_home = database_path
        .parent()
        .and_then(|path| path.parent())
        .ok_or_else(|| "canonical database has no XDG data parent".to_owned())?
        .to_path_buf();
    let mut store = RunEvidenceStore::open_canonical().map_err(|error| error.to_string())?;
    let known_event_ids = store
        .list_scheduler_events()
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|event| event.event_id())
        .collect::<BTreeSet<_>>();
    let scheduler = BackgroundScheduler::new();
    let scope_locks = scheduler.scope_lock_registry();
    let due_runs = scheduler
        .poll_due(&mut store)
        .map_err(|error| error.to_string())?;
    let mut launched = 0;
    let mut failures = Vec::new();
    for scheduled_run in due_runs {
        let recovery_method = if scheduled_run.snapshot().profile().options().deletion_method
            == Some(DeletionMethod::PermanentRemoval)
        {
            RecoveryMethod::permanent_removal()
        } else {
            RecoveryMethod::native_trash(data_home.clone())
        };
        let workflow = syncplus_core::RunWorkflow::with_scope_lock_registry(
            syncplus_core::ProcessSupervisor::default(),
            recovery_method,
            scope_locks.clone(),
        );
        match scheduled_run.execute(
            &workflow,
            &LocalPrecheckProbe::default(),
            &mut store,
            || false,
        ) {
            Ok(_) => launched += 1,
            Err(error) => failures.push(format!(
                "Sync Run {}: {error}",
                scheduled_run.run_id().value()
            )),
        }
    }
    if let Ok(events) = store.list_scheduler_events() {
        let mut sink = DesktopNotificationSink;
        for event in events {
            if !known_event_ids.contains(&event.event_id()) {
                let _ = store.deliver_scheduler_notification(event.event_id(), &mut sink);
            }
        }
    }
    if failures.is_empty() {
        Ok(launched)
    } else {
        Err(failures.join("; "))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EndpointForm {
    name: String,
    kind: EndpointKind,
    local_path: String,
    server: String,
    username: String,
    port: String,
    identity: String,
    secret_reference: String,
    remote_path: String,
    authentication: AuthenticationForm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum AuthenticationForm {
    #[default]
    Key,
    Agent,
    InteractivePassword,
    SavedPassword,
    NeedsConfiguration,
}

impl Default for EndpointForm {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: EndpointKind::Local,
            local_path: String::new(),
            server: String::new(),
            username: String::new(),
            port: "22".to_owned(),
            identity: String::new(),
            secret_reference: String::new(),
            remote_path: String::new(),
            authentication: AuthenticationForm::default(),
        }
    }
}

impl EndpointForm {
    fn source_defaults() -> Self {
        Self {
            name: "Source".to_owned(),
            ..Self::default()
        }
    }

    fn destination_defaults() -> Self {
        Self {
            name: "Destination".to_owned(),
            ..Self::default()
        }
    }

    fn from_peer(peer: &Peer) -> Self {
        let mut form = Self {
            name: peer.name().to_owned(),
            ..Self::default()
        };
        match peer.endpoint() {
            PeerEndpoint::Local { root } => form.local_path = root.display().to_string(),
            PeerEndpoint::Ssh(ssh) => {
                form.kind = EndpointKind::Ssh;
                form.server = ssh.server().to_owned();
                form.username = ssh.username().to_owned();
                form.port = ssh.port().to_string();
                form.identity = ssh
                    .identity()
                    .map(|identity| identity.display().to_string())
                    .unwrap_or_default();
                form.remote_path = ssh.remote_path().display().to_string();
                form.authentication = match ssh.authentication() {
                    SshAuthentication::Key => AuthenticationForm::Key,
                    SshAuthentication::Agent => AuthenticationForm::Agent,
                    SshAuthentication::InteractivePassword => {
                        AuthenticationForm::InteractivePassword
                    }
                    SshAuthentication::SavedPassword(reference) => {
                        form.secret_reference = reference.as_str().to_owned();
                        AuthenticationForm::SavedPassword
                    }
                };
            }
        }
        form
    }

    fn build(&self, label: &'static str) -> Result<Peer, UiValidationError> {
        if self.name.trim().is_empty() {
            return Err(UiValidationError::EmptyPeerName { peer: label });
        }
        match self.kind {
            EndpointKind::Local => {
                if self.local_path.trim().is_empty() {
                    return Err(UiValidationError::EmptyLocalPath { peer: label });
                }
                Ok(Peer::new(self.name.trim(), PathBuf::from(&self.local_path)))
            }
            EndpointKind::Ssh => {
                if self.server.trim().is_empty() {
                    return Err(UiValidationError::EmptySshServer);
                }
                if self.username.trim().is_empty() {
                    return Err(UiValidationError::EmptySshUsername);
                }
                let port = self
                    .port
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port > 0)
                    .ok_or(UiValidationError::InvalidSshPort)?;
                if self.remote_path.trim().is_empty() {
                    return Err(UiValidationError::EmptySshRemotePath);
                }
                let entered_identity =
                    (!self.identity.trim().is_empty()).then(|| PathBuf::from(self.identity.trim()));
                let authentication = match self.authentication {
                    AuthenticationForm::Key => {
                        if entered_identity.is_none() {
                            return Err(UiValidationError::MissingIdentity);
                        }
                        SshAuthentication::Key
                    }
                    AuthenticationForm::Agent => SshAuthentication::Agent,
                    AuthenticationForm::InteractivePassword => {
                        SshAuthentication::InteractivePassword
                    }
                    AuthenticationForm::SavedPassword => {
                        let reference = SavedSecretReference::new(self.secret_reference.trim())
                            .map_err(|_| UiValidationError::InvalidSavedSecretReference)?;
                        SshAuthentication::SavedPassword(reference)
                    }
                    AuthenticationForm::NeedsConfiguration => {
                        return Err(UiValidationError::SshAuthenticationRequired);
                    }
                };
                let identity = matches!(&authentication, SshAuthentication::Key)
                    .then_some(entered_identity)
                    .flatten();
                Peer::ssh(
                    self.name.trim(),
                    self.server.trim(),
                    self.username.trim(),
                    port,
                    identity,
                    authentication,
                    self.remote_path.trim(),
                )
                .map_err(|error| UiValidationError::Core(error.to_string()))
            }
        }
    }

    fn without_saved_credentials(mut self) -> Self {
        if matches!(self.authentication, AuthenticationForm::SavedPassword) {
            self.authentication = AuthenticationForm::NeedsConfiguration;
            self.secret_reference.clear();
            self.identity.clear();
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloneAuthorizationChoice {
    Reset,
    CopyUnattendedDestructive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProfileForm {
    id: Option<SyncProfileId>,
    profile_revision: Option<u64>,
    name: String,
    peer_a: EndpointForm,
    peer_b: EndpointForm,
    mode: SyncMode,
    source: OneWaySource,
    safe_delete: bool,
    deletion_method: Option<DeletionMethod>,
    destination_cleanup: bool,
    exclusions: String,
    executable_permissions: bool,
    timestamps: bool,
    ownership: bool,
    access_control_lists: bool,
    extended_attributes: bool,
    partial_transfer_policy: PartialTransferPolicy,
    retry_attempts: String,
    retry_delay_millis: String,
    bandwidth_limit_kib_per_second: String,
    schedule_enabled: bool,
    schedule_interval_minutes: String,
    schedule_timezone: String,
    clone_source: Option<SyncProfileId>,
    clone_source_endpoints: Option<(Peer, Peer)>,
    clone_source_authorizations: AuthorizationSnapshot,
    profile_authorizations: AuthorizationSnapshot,
    clone_authorization_choice: CloneAuthorizationChoice,
    clone_authorization_confirmed: bool,
}

impl Default for ProfileForm {
    fn default() -> Self {
        Self {
            id: None,
            profile_revision: None,
            name: String::new(),
            peer_a: EndpointForm::source_defaults(),
            peer_b: EndpointForm::destination_defaults(),
            mode: SyncMode::OneWay,
            source: OneWaySource::PeerA,
            safe_delete: false,
            deletion_method: None,
            destination_cleanup: false,
            exclusions: String::new(),
            executable_permissions: true,
            timestamps: false,
            ownership: false,
            access_control_lists: false,
            extended_attributes: false,
            partial_transfer_policy: PartialTransferPolicy::Cleanup,
            retry_attempts: RetryPolicy::default().max_attempts().to_string(),
            retry_delay_millis: RetryPolicy::default()
                .initial_delay()
                .as_millis()
                .to_string(),
            bandwidth_limit_kib_per_second: String::new(),
            schedule_enabled: false,
            schedule_interval_minutes: "60".to_owned(),
            schedule_timezone: "UTC".to_owned(),
            clone_source: None,
            clone_source_endpoints: None,
            clone_source_authorizations: AuthorizationSnapshot::default(),
            profile_authorizations: AuthorizationSnapshot::default(),
            clone_authorization_choice: CloneAuthorizationChoice::Reset,
            clone_authorization_confirmed: false,
        }
    }
}

impl ProfileForm {
    fn from_persisted(profile: &PersistedSyncProfile) -> Self {
        let value = profile.profile();
        let options = value.options();
        let metadata = options.metadata;
        let specialist = metadata.specialist_metadata();
        Self {
            id: Some(profile.id()),
            profile_revision: Some(profile.revision()),
            name: value.name().to_owned(),
            peer_a: EndpointForm::from_peer(value.peer_a()),
            peer_b: EndpointForm::from_peer(value.peer_b()),
            mode: value.mode(),
            source: value.source(),
            safe_delete: options.safe_delete,
            deletion_method: options.deletion_method,
            destination_cleanup: options.destination_cleanup,
            exclusions: value.exclusions().join("\n"),
            executable_permissions: metadata.executable_permissions(),
            timestamps: metadata.timestamps(),
            ownership: specialist.ownership(),
            access_control_lists: specialist.access_control_lists(),
            extended_attributes: specialist.extended_attributes(),
            partial_transfer_policy: options.partial_transfer_policy,
            retry_attempts: options.retry_policy.max_attempts().to_string(),
            retry_delay_millis: options.retry_policy.initial_delay().as_millis().to_string(),
            bandwidth_limit_kib_per_second: options
                .bandwidth_limit_kib_per_second
                .map_or_else(String::new, |limit| limit.to_string()),
            schedule_enabled: profile.schedule_enabled(),
            schedule_interval_minutes: profile
                .schedule()
                .map(|schedule| schedule.interval_minutes().to_string())
                .unwrap_or_else(|| "60".to_owned()),
            schedule_timezone: profile
                .schedule()
                .map(|schedule| schedule.timezone().to_owned())
                .unwrap_or_else(|| "UTC".to_owned()),
            clone_source: None,
            clone_source_endpoints: None,
            clone_source_authorizations: AuthorizationSnapshot::default(),
            profile_authorizations: profile.authorizations(),
            clone_authorization_choice: CloneAuthorizationChoice::Reset,
            clone_authorization_confirmed: false,
        }
    }

    fn build(&self) -> Result<SyncProfile, UiValidationError> {
        if self.name.trim().is_empty() {
            return Err(UiValidationError::EmptyProfileName);
        }
        let peer_a = self.peer_a.build("Source")?;
        let peer_b = self.peer_b.build("Destination")?;
        let retry_attempts = self
            .retry_attempts
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|attempts| (1..=RetryPolicy::MAX_ATTEMPTS).contains(attempts))
            .ok_or(UiValidationError::InvalidRetryAttempts)?;
        let retry_delay_millis = self
            .retry_delay_millis
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|delay| *delay <= 3_600_000)
            .ok_or(UiValidationError::InvalidRetryDelay)?;
        let bandwidth_limit_kib_per_second =
            if self.bandwidth_limit_kib_per_second.trim().is_empty() {
                None
            } else {
                Some(
                    self.bandwidth_limit_kib_per_second
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .filter(|limit| {
                            (1..=SyncOptions::MAX_BANDWIDTH_LIMIT_KIB_PER_SECOND).contains(limit)
                        })
                        .ok_or(UiValidationError::InvalidBandwidthLimit)?,
                )
            };
        let options = SyncOptions {
            safe_delete: self.safe_delete,
            destination_cleanup: self.destination_cleanup,
            deletion_method: self.safe_delete.then_some(self.deletion_method).flatten(),
            metadata: MetadataRequirements::new(
                true,
                self.executable_permissions,
                true,
                self.timestamps,
            )
            .with_specialist_metadata(SpecialistMetadataRequirements::new(
                self.ownership,
                self.access_control_lists,
                self.extended_attributes,
            )),
            partial_transfer_policy: self.partial_transfer_policy,
            retry_policy: RetryPolicy::new(
                retry_attempts,
                Duration::from_millis(retry_delay_millis),
            ),
            bandwidth_limit_kib_per_second,
        };
        let exclusions = self
            .exclusions
            .lines()
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        Ok(SyncProfile::new(self.name.trim(), peer_a, peer_b)
            .with_mode(self.mode)
            .with_source(self.source)
            .with_options(options)
            .with_exclusions(exclusions))
    }

    fn build_schedule(&self) -> Result<ScheduleDefinition, UiValidationError> {
        let interval_minutes = self
            .schedule_interval_minutes
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|interval| (1..=10_080).contains(interval))
            .ok_or(UiValidationError::InvalidScheduleInterval)?;
        let timezone = self.schedule_timezone.trim();
        if timezone.is_empty() || timezone.len() > 128 || timezone.contains('\0') {
            return Err(UiValidationError::InvalidScheduleTimezone);
        }
        ScheduleDefinition::new(interval_minutes, timezone, self.schedule_enabled)
            .map_err(|error| UiValidationError::Core(error.to_string()))
    }
}

#[derive(Debug, Clone)]
struct ConflictReviewState {
    review: ConflictReview,
    decisions: BTreeMap<ConflictEntryKey, ConflictResolution>,
    resolution_run: Option<ResolutionRun>,
    confirmed: bool,
    error: Option<String>,
}

impl ConflictReviewState {
    fn from_analysis(analysis: &FreshAnalysis) -> Self {
        Self {
            review: analysis.conflict_review(),
            decisions: BTreeMap::new(),
            resolution_run: None,
            confirmed: false,
            error: None,
        }
    }

    fn has_all_decisions(&self) -> bool {
        self.review
            .entries()
            .iter()
            .filter(|entry| !entry.available_resolutions().is_empty())
            .all(|entry| self.decisions.contains_key(&entry.key()))
    }
}

#[derive(Debug, Clone)]
struct PlanReviewState {
    profile: SyncProfile,
    precheck: Option<PrecheckResult>,
    analysis: Option<FreshAnalysis>,
    application_mode: ApplicationMode,
    authorizations: AuthorizationSnapshot,
    schedule_enabled: bool,
    conflicts: Option<ConflictReviewState>,
    error: Option<String>,
    stronger_confirmation_path: String,
    confirmed: bool,
    confirmed_plan: Option<ConfirmedPlan>,
}

impl PlanReviewState {
    fn analysis_configuration(&self) -> AnalysisConfiguration {
        AnalysisConfiguration::new(
            self.profile.clone(),
            self.application_mode,
            self.authorizations,
            self.schedule_enabled,
        )
    }

    fn is_blocked(&self) -> bool {
        self.error.is_some()
            || self
                .precheck
                .as_ref()
                .is_some_and(|precheck| !precheck.can_execute())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingReportAction {
    RemoveCompletedReport(RunId),
    DiscardUnresolvedRun(RunId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpTopic {
    GettingStarted,
    Modes,
    OneWaySync,
    SafeDelete,
    MirrorSync,
    ConflictReview,
    Exclusions,
    SshAuthentication,
    Recovery,
    RunReports,
    DestructiveActions,
    PlanAndConfirmation,
    ProgressAndCancellation,
    Diagnostics,
    PrecheckBlockers,
    ExecutionFailures,
    CloneProfile,
}

impl HelpTopic {
    pub fn label(self) -> &'static str {
        help_entry(self).title
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelpEntry {
    pub topic: HelpTopic,
    pub title: &'static str,
    pub what: &'static str,
    pub why: &'static str,
    pub how: &'static str,
    pub when: &'static str,
    pub consequences: &'static str,
    pub limitations: &'static str,
    pub next_action: &'static str,
}

const HELP_TOPICS: &[HelpTopic] = &[
    HelpTopic::GettingStarted,
    HelpTopic::Modes,
    HelpTopic::OneWaySync,
    HelpTopic::SafeDelete,
    HelpTopic::MirrorSync,
    HelpTopic::ConflictReview,
    HelpTopic::Exclusions,
    HelpTopic::SshAuthentication,
    HelpTopic::Recovery,
    HelpTopic::RunReports,
    HelpTopic::DestructiveActions,
    HelpTopic::PlanAndConfirmation,
    HelpTopic::ProgressAndCancellation,
    HelpTopic::Diagnostics,
    HelpTopic::PrecheckBlockers,
    HelpTopic::ExecutionFailures,
    HelpTopic::CloneProfile,
];

const HELP_GROUPS: &[(&str, &[HelpTopic])] = &[
    (
        "Start here",
        &[
            HelpTopic::GettingStarted,
            HelpTopic::Modes,
            HelpTopic::PlanAndConfirmation,
        ],
    ),
    (
        "Sync modes",
        &[
            HelpTopic::OneWaySync,
            HelpTopic::SafeDelete,
            HelpTopic::MirrorSync,
            HelpTopic::ConflictReview,
            HelpTopic::Exclusions,
        ],
    ),
    (
        "Safety & recovery",
        &[
            HelpTopic::DestructiveActions,
            HelpTopic::Recovery,
            HelpTopic::ProgressAndCancellation,
            HelpTopic::RunReports,
        ],
    ),
    (
        "Troubleshooting",
        &[
            HelpTopic::Diagnostics,
            HelpTopic::PrecheckBlockers,
            HelpTopic::ExecutionFailures,
            HelpTopic::SshAuthentication,
        ],
    ),
    ("Profiles & advanced", &[HelpTopic::CloneProfile]),
];

pub fn help_topics() -> &'static [HelpTopic] {
    HELP_TOPICS
}

pub fn help_entry(topic: HelpTopic) -> HelpEntry {
    match topic {
        HelpTopic::GettingStarted => HelpEntry {
            topic,
            title: "Getting started",
            what: "SyncPlus moves files through a named Sync Profile with a visible source, destination, reviewable plan, and explicit confirmation step.",
            why: "The first run should teach you what will happen before it changes anything. Saving a profile never starts a Sync Run.",
            how: "Create a profile, choose the sync type, select the source and destination folders, review the saved profile, then open the Sync workspace for Fresh Analysis and confirmation.",
            when: "Start here when SyncPlus is new to you or when you want a quick reminder of the safe workflow.",
            consequences: "A new profile defaults to Simple Mode and non-destructive One-Way Sync. Nothing changes until the exact reviewed plan is explicitly confirmed.",
            limitations: "SyncPlus does not accept arbitrary shell or rsync commands, silently resolve conflicts, or treat transfer counts as proof of completion.",
            next_action: "Create your first Sync Profile, then follow the four-step wizard through sync method, source, destination, and review.",
        },
        HelpTopic::Modes => HelpEntry {
            topic,
            title: "Simple and Advanced Mode",
            what: "Simple Mode is the normal safe setup for everyday synchronisation. Advanced Mode provides additional comparison, metadata, transport, performance, scheduling, and diagnostic controls. The same safety rules still apply.",
            why: "The default should make safe, non-destructive choices easy while keeping higher-risk decisions deliberate.",
            how: "Choose the mode in the top bar. Both modes use the same validated core workflow and never accept arbitrary rsync or shell arguments.",
            when: "Use Simple Mode for ordinary One-Way Sync and its recoverable Safe Delete choice. Use Advanced Mode when you need Permanent Removal, Destination Cleanup, Mirror review, metadata, or unattended authorization.",
            consequences: "Advanced controls can change more data or run without you present, so they add explicit authorization and review requirements.",
            limitations: "Advanced Mode does not bypass prechecks, Fresh Analysis, verification, host-identity review, confirmation, or Recovery Review.",
            next_action: "Start in Simple Mode, create a Sync Profile, and open the related topic before enabling any destructive option.",
        },
        HelpTopic::OneWaySync => HelpEntry {
            topic,
            title: "One-Way Sync",
            what: "One-Way Sync copies the selected source into the selected destination; the source is authoritative for differing paths.",
            why: "A single authority makes ordinary backup-style synchronization understandable and avoids inventing a winner for two changed peers.",
            how: "Select named source and destination endpoints, review the Fresh Analysis, then confirm the exact mapping and actions.",
            when: "Use it when one peer is the intended source of truth and the destination should follow it.",
            consequences: "The destination may receive copies or verified replacements. Safe Delete and Destination Cleanup are separate opt-in actions.",
            limitations: "A stale plan, changed source, failed verification, excluded item, or unresolved item keeps the affected work from being treated as complete.",
            next_action: "Review the mapping and approved scope, then run Fresh Analysis immediately before confirmation.",
        },
        HelpTopic::SafeDelete => HelpEntry {
            topic,
            title: "One-Way Safe-Delete Sync",
            what: "Safe Delete removes an approved source item only after independent SHA-256 and size checks, source-stability checks, destination verification, and a durable journal boundary.",
            why: "A successful transfer alone cannot prove that the exact source item was safely installed and recoverable.",
            how: "Choose a recoverable Trash method where possible, inspect each planned removal, and confirm only after the fresh precheck and analysis pass.",
            when: "Use it only when the source should be drained and you have reviewed the recovery method and expected consequences.",
            consequences: "A verified source item is moved to recovery or removed at the proof boundary. Any uncertainty preserves the source and requires review.",
            limitations: "There is no silent fallback from Trash to Permanent Removal. Excluded, changed, unavailable, or ambiguous items remain at the source.",
            next_action: "Keep Safe Delete off unless the source authority, recovery method, and final Run Report are understood.",
        },
        HelpTopic::MirrorSync => HelpEntry {
            topic,
            title: "Mirror Sync",
            what: "Mirror Sync compares two peers and proposes an approved result without assuming either peer is authoritative.",
            why: "Two peers can both contain unique or changed data, so absence is not deletion evidence and no implicit winner is safe.",
            how: "Run Fresh Analysis for both peers, inspect Conflict Review and baseline evidence, choose whole-file decisions, and confirm the reviewed scope.",
            when: "Use it when both peers matter and you want explicit reconciliation rather than source-to-destination copying.",
            consequences: "Keep, preserve, rename, or defer decisions remain visible in the Run Report; deferred or unresolved work keeps the run open.",
            limitations: "SyncPlus does not merge file contents, infer deletion from first-run absence, or silently choose a winner.",
            next_action: "Open Conflict Review for every proposed conflict and defer the run if the evidence is not clear.",
        },
        HelpTopic::ConflictReview => HelpEntry {
            topic,
            title: "Conflict Review",
            what: "Conflict Review is a read-only, whole-file comparison showing safe metadata, classifications, and available hashes for competing peers.",
            why: "Review keeps both versions protected until you make an explicit decision.",
            how: "Choose Keep Peer A, Keep Peer B, Preserve Both, Rename/Preserve for Review, or Defer for each entry, then start a fresh Resolution Run.",
            when: "Use it whenever Mirror Sync finds same-path differences, naming conflicts, or possible duplicate/rename candidates.",
            consequences: "Keep decisions create reviewed whole-file actions. Preserve Both, rename, and defer choices retain data and keep review open.",
            limitations: "File contents are not edited or automatically merged; equal hashes at different paths do not authorize a move or deletion.",
            next_action: "Review the peer evidence and choose one typed whole-file decision, or choose Defer when evidence is insufficient.",
        },
        HelpTopic::Exclusions => HelpEntry {
            topic,
            title: "Exclusions",
            what: "Exclusion rules keep matching items outside the Approved Sync Scope.",
            why: "An excluded item must not be synchronized or deleted accidentally.",
            how: "Enter one validated pattern per line and inspect the excluded inventory in Fresh Analysis.",
            when: "Use exclusions for caches, generated data, or other content that must remain outside this Sync Run.",
            consequences: "Excluded items remain where they are and are listed as outside scope; they do not count as successfully synchronized.",
            limitations: "Excluded Item Cleanup is a separate reviewed action. Exclusions do not authorize any deletion.",
            next_action: "Check the excluded inventory and make sure every excluded path is intentionally outside this run.",
        },
        HelpTopic::SshAuthentication => HelpEntry {
            topic,
            title: "SSH authentication",
            what: "SSH peers use structured server, account, port, path, and selected key, agent, interactive password, or Saved Secret authentication fields.",
            why: "Typed authentication keeps remote commands controlled and prevents hidden prompts or credential fallback.",
            how: "Choose the approved authentication method, review host identity and remote capability prechecks, and keep saved passwords in the desktop keyring.",
            when: "Use SSH for one local-to-SSH or SSH-to-local peer in V1; unattended runs require a noninteractive credential.",
            consequences: "Missing credentials, changed fingerprints, unavailable remote hashing, permissions, or recovery block the affected run and preserve source data.",
            limitations: "SSH-to-SSH and arbitrary remote commands are outside V1. Passwords, passphrases, private keys, and file contents are never report data.",
            next_action: "Approve a new fingerprint only after independent review; reject changed identity and fix the reported precheck blocker.",
        },
        HelpTopic::Recovery => HelpEntry {
            topic,
            title: "Recovery Review",
            what: "Recovery Review preserves source or destination state after interruption, failed verification, disconnect, crash, or an ambiguous filesystem boundary.",
            why: "SQLite records evidence but cannot make a database commit and filesystem mutation one atomic transaction.",
            how: "Open the Run Report, perform Fresh Analysis where the workflow provides it, and inspect Recovery Review and provenance before taking any explicit metadata action.",
            when: "Use it whenever a run is Interrupted, Recovery Review, pending review, or a recovery item needs restoration.",
            consequences: "Uncertainty keeps the run open and preserves user files; no uncertain deletion or replacement is treated as complete.",
            limitations: "Recovery evidence may prove only what was observed. SyncPlus never guesses completion or repeats uncertain deletion, and this surface does not provide an automatic recovery action.",
            next_action: "Read the preserved-state evidence, keep unresolved metadata available for review, and use only the explicit metadata action currently shown when appropriate.",
        },
        HelpTopic::RunReports => HelpEntry {
            topic,
            title: "Run Reports",
            what: "A Run Report retains the Profile Snapshot, plan, action outcomes, warnings, reconciliation, verification, and recovery evidence for one Sync Run.",
            why: "History must remain inspectable so a completed or unresolved result can be understood after restart.",
            how: "Select a report to inspect its status and explainable actions. Remove completed metadata or discard unresolved metadata only through the separate explicit actions.",
            when: "Review reports after every manual or unattended run, especially when the status is failed, cancelled, interrupted, blocked, or pending review.",
            consequences: "Removing metadata does not touch source or destination files. Discarding unresolved metadata loses the report's recovery evidence.",
            limitations: "Reports contain operational metadata and safe evidence, never passwords, private-key material, or file contents.",
            next_action: "Resolve every review item before marking Review Cleared; retain unresolved reports until their evidence is no longer needed.",
        },
        HelpTopic::DestructiveActions => HelpEntry {
            topic,
            title: "Destructive actions",
            what: "Safe Delete, Destination Cleanup, and Permanent Removal are named, separately reviewed actions that can remove user data.",
            why: "Deletion needs stronger intent and proof than copying, and Permanent Removal is irreversible.",
            how: "Enable Safe Delete in either mode, or use Advanced Mode for Destination Cleanup and Permanent Removal. Select the recovery method, review the exact scope, and provide the required authorization and confirmation.",
            when: "Use destructive actions only after checking the source authority, recovery capacity, path warnings, and Run Report consequences.",
            consequences: "Trash is recoverable only when verified. Permanent Removal cannot be undone and requires separate explicit authorization for unattended use.",
            limitations: "No safety gate can be bypassed. Unavailable Trash never falls back silently, and uncertain or changed items remain preserved.",
            next_action: "Prefer recoverable Trash and leave destructive options disabled until the complete plan and proof boundary are understood.",
        },
        HelpTopic::PlanAndConfirmation => HelpEntry {
            topic,
            title: "Review and confirmation",
            what: "Fresh Analysis and Execution Confirmation show the exact typed mapping, approved scope, actions, warnings, and consequences before mutation.",
            why: "A user should know what will change and why immediately before SyncPlus changes data.",
            how: "Analyze, inspect the plan and precheck, resolve conflicts or blockers, then confirm the same fresh reviewed scope.",
            when: "Run it before every file-changing action and again after profile, endpoint, filesystem, or review evidence changes.",
            consequences: "A stale analysis, required review, failed verification, or precheck blocker disables confirmation and preserves data.",
            limitations: "The technical preview is diagnostic evidence generated from typed options; it is not an editable command interface.",
            next_action: "Fix every blocker, inspect the consequences, and confirm only the exact scope that was freshly analyzed.",
        },
        HelpTopic::ProgressAndCancellation => HelpEntry {
            topic,
            title: "Progress and cancellation",
            what: "Progress shows the current Explainable Action, phase, bytes, warnings, and cancellation state for an active Sync Run.",
            why: "A stopped or partial action must not look like a completed transfer.",
            how: "Watch the active report, cancel to stop launching new actions, and inspect the durable journal before resuming.",
            when: "Use it during a long run or whenever a disconnect, drive removal, process stop, or cancellation occurs.",
            consequences: "Cancellation preserves the source and records a Cancelled Action; an unsettled boundary may require Recovery Review.",
            limitations: "Progress counts are not proof of completion. Only verified journal evidence and Completion Reconciliation can settle a run.",
            next_action: "Read the latest durable phase and open Recovery Review instead of retrying an uncertain action blindly.",
        },
        HelpTopic::Diagnostics => HelpEntry {
            topic,
            title: "Technical diagnostics",
            what: "Diagnostics identify the Sync Profile, peer, account when remote, exact scope, safety requirement, reason, and next safe action.",
            why: "A useful failure explanation should tell you what to inspect or fix without exposing sensitive material.",
            how: "Read the structured blocker or warning and follow its remediation; inspect the linked Help topic for the underlying safety rule.",
            when: "Use diagnostics for precheck blockers, identity or credential failures, permissions, capability failures, naming conflicts, and review states.",
            consequences: "A diagnostic is evidence of why execution is blocked or review-required; it is never permission to bypass the gate.",
            limitations: "Diagnostics omit passwords, passphrases, private keys, secret values, and file contents. Paths and safe metadata may still be shown.",
            next_action: "Correct the named requirement or open Recovery Review; do not paste diagnostic text into an arbitrary command.",
        },
        HelpTopic::PrecheckBlockers => HelpEntry {
            topic,
            title: "Precheck blockers and review states",
            what: "A blocker or review state explains why a Sync Run cannot safely continue or be treated as complete.",
            why: "Prechecks protect user data by stopping before mutation when a required peer, permission, identity, capability, scope, or recovery condition is not proven.",
            how: "Read the named peer, account when remote, exact scope, requirement, reason, and next action; fix the requirement and run Fresh Analysis again.",
            when: "Use this guidance for unavailable peers, unreadable sources, unwritable destinations, permission failures, identity changes, naming conflicts, stale reviews, and unresolved items.",
            consequences: "Confirmation remains unavailable and affected source data stays preserved until the blocker or review item is resolved.",
            limitations: "A blocker is not permission to bypass verification, host-identity review, confirmation, or Recovery Review. Progress or transfer counts do not override it.",
            next_action: "Follow the displayed remediation, re-run the fresh precheck and analysis, or leave the run open for Recovery Review when the state is uncertain.",
        },
        HelpTopic::ExecutionFailures => HelpEntry {
            topic,
            title: "Execution failures and verification review",
            what: "An execution failure records the action boundary, reason, and preserved state when a transfer, replacement, verification, process, or recovery step does not settle safely.",
            why: "A failed action must remain distinguishable from a completed action so SyncPlus never claims that an unverified destination or removal is safe.",
            how: "Inspect the Run Report, the affected peer and scope, the durable phase, and any reconciliation or recovery evidence before deciding what to do next.",
            when: "Use this guidance for failed transfers, verification mismatches, disconnects, unavailable peers, process errors, and actions that remain unresolved after cancellation.",
            consequences: "The affected source is preserved whenever proof is incomplete, and the run remains open for review rather than being silently retried or cleared.",
            limitations: "Progress, rsync exit status, transfer counts, size, mtime, or a single hash do not prove Safe Delete or completion. Uncertain filesystem boundaries require Recovery Review.",
            next_action: "Keep the affected item preserved, inspect its evidence and exact scope, then perform Fresh Analysis or the explicit review action supported by the report.",
        },
        HelpTopic::CloneProfile => HelpEntry {
            topic,
            title: "Clone Profile safeguards",
            what: "Clone Profile creates an editable configuration copy while clearing saved credentials and requiring an endpoint change.",
            why: "A clone must not accidentally share secrets, identity, or unattended deletion authority with its source profile.",
            how: "Review both endpoint forms, configure authentication intentionally, choose whether eligible unattended authorization is copied, and confirm that choice.",
            when: "Use cloning when a new profile is related to an existing one but should be independently reviewed and persisted.",
            consequences: "Permanent Removal authorization is never copied. Changing the clone affects future runs only; active runs keep their Profile Snapshot.",
            limitations: "Cloning does not bypass validation, Advanced Mode, authorization, precheck, Fresh Analysis, or Execution Confirmation.",
            next_action: "Change at least one endpoint, reconfigure the intended credential, and review the clone's authorization warning before saving.",
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelpSurface {
    #[allow(dead_code)]
    Profile,
    #[allow(dead_code)]
    Plan,
    ConflictReview,
    Progress,
    Report,
    Recovery,
    Clone,
}

fn help_topic_for_surface(surface: HelpSurface) -> HelpTopic {
    match surface {
        HelpSurface::Profile => HelpTopic::Modes,
        HelpSurface::Plan => HelpTopic::PlanAndConfirmation,
        HelpSurface::ConflictReview => HelpTopic::ConflictReview,
        HelpSurface::Progress => HelpTopic::ProgressAndCancellation,
        HelpSurface::Report => HelpTopic::RunReports,
        HelpSurface::Recovery => HelpTopic::Recovery,
        HelpSurface::Clone => HelpTopic::CloneProfile,
    }
}

fn help_topic_for_report_status(status: RunReportStatus) -> HelpTopic {
    match status {
        RunReportStatus::InProgress => HelpTopic::ProgressAndCancellation,
        RunReportStatus::Failed => HelpTopic::ExecutionFailures,
        RunReportStatus::Blocked => HelpTopic::PrecheckBlockers,
        RunReportStatus::Cancelled
        | RunReportStatus::Interrupted
        | RunReportStatus::RecoveryReview
        | RunReportStatus::CompletedWithReviewRequired => {
            help_topic_for_surface(HelpSurface::Recovery)
        }
        RunReportStatus::Completed | RunReportStatus::ReviewCleared => {
            help_topic_for_surface(HelpSurface::Report)
        }
    }
}

fn next_action_for_help_topic(topic: HelpTopic) -> &'static str {
    match topic {
        HelpTopic::ConflictReview => {
            "Review every whole-file conflict decision and start a fresh Resolution Run."
        }
        HelpTopic::PlanAndConfirmation => {
            "Run Fresh Analysis again, inspect the exact scope, and confirm only after it is current."
        }
        HelpTopic::SshAuthentication => {
            "Review the selected SSH method, host identity, account, and remote capabilities before confirmation."
        }
        HelpTopic::PrecheckBlockers => {
            "Follow the displayed remediation and run the fresh precheck again; do not bypass the blocker."
        }
        HelpTopic::ExecutionFailures | HelpTopic::Recovery => {
            "Keep the affected state preserved and inspect the Run Report and Recovery Review evidence."
        }
        _ => "Read the linked Help guidance and follow its safe next action.",
    }
}

fn single_line(value: impl AsRef<str>) -> String {
    value.as_ref().replace(['\r', '\n'], " ")
}

fn peer_for_path<'a>(profile: &'a SyncProfile, path: &std::path::Path) -> &'a Peer {
    if path == profile.peer_b().root() || path.starts_with(profile.peer_b().root()) {
        profile.peer_b()
    } else {
        profile.peer_a()
    }
}

fn peer_diagnostic_label(peer: &Peer) -> String {
    match peer.endpoint() {
        syncplus_core::PeerEndpoint::Local { .. } => {
            format!("{} (local)", single_line(peer.name()))
        }
        syncplus_core::PeerEndpoint::Ssh(ssh) => format!(
            "{} (account {}@{}:{})",
            single_line(peer.name()),
            single_line(ssh.username()),
            single_line(ssh.server()),
            ssh.port()
        ),
    }
}

fn diagnostic_peer<'a>(profile: &'a SyncProfile, path: Option<&std::path::Path>) -> &'a Peer {
    if let Some(path) = path {
        return peer_for_path(profile, path);
    }
    [profile.peer_a(), profile.peer_b()]
        .into_iter()
        .find(|peer| peer.is_ssh())
        .unwrap_or_else(|| mapped_peers(profile).0)
}

fn profile_scope(profile: &SyncProfile) -> String {
    let (source, destination) = mapped_peers(profile);
    if profile.mode() == SyncMode::OneWay {
        format!(
            "{} -> {}",
            source.root().display(),
            destination.root().display()
        )
    } else {
        format!(
            "Peer A {} <-> Peer B {}",
            profile.peer_a().root().display(),
            profile.peer_b().root().display()
        )
    }
}

fn format_profile_diagnostic(
    profile: &SyncProfile,
    path: Option<&std::path::Path>,
    reason: impl AsRef<str>,
    next_action: impl AsRef<str>,
) -> String {
    let peer = diagnostic_peer(profile, path);
    let account = peer
        .ssh_peer()
        .map(|ssh| single_line(ssh.username()))
        .unwrap_or_else(|| "not applicable (local peer)".to_owned());
    let scope = path.map_or_else(|| profile_scope(profile), |path| path.display().to_string());
    format!(
        "Profile: {} | Peer: {} | Account: {} | Scope: {} | Reason: {} | Next action: {}",
        single_line(profile.name()),
        peer_diagnostic_label(peer),
        account,
        single_line(scope),
        single_line(reason),
        single_line(next_action)
    )
}

fn format_form_validation_diagnostic(form: &ProfileForm, error: &UiValidationError) -> String {
    let (peer, endpoint) = match error {
        UiValidationError::EmptyPeerName { peer } | UiValidationError::EmptyLocalPath { peer } => {
            if *peer == "Source" {
                ("Source", &form.peer_a)
            } else {
                ("Destination", &form.peer_b)
            }
        }
        _ if form.peer_a.kind == EndpointKind::Ssh => ("Source", &form.peer_a),
        _ if form.peer_b.kind == EndpointKind::Ssh => ("Destination", &form.peer_b),
        _ => ("Source and destination", &form.peer_a),
    };
    let account = if endpoint.kind == EndpointKind::Ssh {
        if endpoint.username.trim().is_empty() {
            "not configured".to_owned()
        } else {
            single_line(endpoint.username.trim())
        }
    } else {
        "not applicable (local peer)".to_owned()
    };
    let scope = if endpoint.kind == EndpointKind::Ssh {
        endpoint.remote_path.trim().to_owned()
    } else {
        endpoint.local_path.trim().to_owned()
    };
    let scope = if scope.is_empty() {
        format!(
            "{} -> {}",
            form.peer_a.local_path.trim(),
            form.peer_b.local_path.trim()
        )
    } else {
        scope
    };
    format!(
        "Profile: {} | Peer: {} | Account: {} | Scope: {} | Reason: {} | Next action: correct the named typed field and validate the profile again.",
        single_line(if form.name.trim().is_empty() {
            "(unsaved profile)"
        } else {
            form.name.trim()
        }),
        peer,
        account,
        single_line(scope),
        single_line(error.to_string())
    )
}

#[cfg(test)]
fn format_precheck_diagnostic(
    profile: &SyncProfile,
    blocker: &syncplus_core::PrecheckBlocker,
) -> String {
    format_profile_diagnostic(
        profile,
        Some(blocker.path()),
        format!(
            "{} (requirement: {})",
            blocker.reason(),
            blocker.requirement()
        ),
        blocker.remediation(),
    )
}

fn peer_folder_role(profile: &SyncProfile, path: &std::path::Path) -> &'static str {
    let (source, destination) = mapped_peers(profile);
    if path == source.root() {
        if profile.mode() == SyncMode::OneWay {
            "source"
        } else {
            "Peer A"
        }
    } else if path == destination.root() {
        if profile.mode() == SyncMode::OneWay {
            "destination"
        } else {
            "Peer B"
        }
    } else {
        "selected"
    }
}

fn short_precheck_block_status(profile: &SyncProfile, precheck: &PrecheckResult) -> String {
    let unavailable = precheck
        .blockers()
        .iter()
        .filter(|blocker| blocker.kind() == PrecheckBlockerKind::PeerUnavailable)
        .collect::<Vec<_>>();
    match unavailable.as_slice() {
        [blocker] => format!(
            "The {} folder is not available. Connect or mount {}, then run Dry run again.",
            peer_folder_role(profile, blocker.path()),
            blocker.path().display()
        ),
        [_, _, ..] => {
            "The source and destination folders are not available. Connect or mount them, then run Dry run again.".to_owned()
        }
        [] => "Fresh precheck found blockers; execution is not available.".to_owned(),
    }
}

fn looks_like_missing_device(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("no such device")
        || lower.contains("os error 19")
        || lower.contains("no medium found")
        || lower.contains("stale file handle")
        || lower.contains("peer path is unavailable")
}

fn short_precheck_failure_status(message: &str) -> String {
    if looks_like_missing_device(message) {
        "The selected folder is not available. Connect or mount the drive, then run Dry run again."
            .to_owned()
    } else {
        "Fresh precheck could not complete. Nothing was changed.".to_owned()
    }
}

fn format_precheck_error(profile: &SyncProfile, error: &PrecheckErrorKind) -> String {
    match error {
        PrecheckErrorKind::InvalidSpecification(error) => format_profile_diagnostic(
            profile,
            None,
            format!("invalid profile: {error}"),
            "Correct the typed profile fields and run Fresh Analysis again.",
        ),
        PrecheckErrorKind::Probe(error) => format_profile_diagnostic(
            profile,
            Some(error.path()),
            format!("{}: {}", error.operation(), error.detail()),
            "Correct the named precheck requirement and run Fresh Analysis again.",
        ),
    }
}

fn format_ssh_precheck_boundary_diagnostic(profile: &SyncProfile) -> String {
    let (remote, request) = match RemotePrecheckRequest::from_profile(profile) {
        Ok(value) => value,
        Err(error) => {
            return format_profile_diagnostic(
                profile,
                None,
                format!("SSH precheck profile could not be derived: {error}"),
                "Correct the typed SSH profile fields and run Fresh Analysis again.",
            );
        }
    };
    let access = request.access();
    format_profile_diagnostic(
        profile,
        Some(remote.remote_path()),
        format!(
            "SSH remote precheck is not available at this desktop workflow boundary; host identity, the selected credential, account access, remote rsync, SHA-256, and recovery capability are not proven (requested read={}, write={}, remove={}, recovery={})",
            access.read(),
            access.write(),
            access.remove(),
            request.require_recovery()
        ),
        "Keep execution blocked and source data preserved until the typed SSH remote precheck returns a reviewed result for this peer.",
    )
}

const PATH_RISK_WARNING_LABEL: &str = "Path Risk Warning";
const QUIT_ACTIVE_RUN_COPY: &str = "Stop and Quit requests cancellation. The core workflow records the cancellation boundary, preserves affected source data, and may leave the Run Report in Recovery Review.";
const QUIT_STOPPING_COPY: &str = "SyncPlus will quit only after the durable cancellation boundary is recorded. The Run Report remains available for Recovery Review.";

fn format_naming_conflict_diagnostic(
    profile: &SyncProfile,
    conflict: &syncplus_core::NamingConflict,
) -> String {
    format_profile_diagnostic(
        profile,
        Some(conflict.destination_path()),
        format!(
            "destination naming rule {:?} prevents a safe mapping",
            conflict.rule()
        ),
        "Rename or exclude the item, or choose compatible destination storage, then run Fresh Analysis again.",
    )
}

pub struct SyncPlusApp {
    store: RunEvidenceStore,
    secret_store: Box<dyn SecretStore>,
    settings: ApplicationSettings,
    profiles: Vec<PersistedSyncProfile>,
    view: AppView,
    wizard_step: Option<ProfileWizardStep>,
    form: ProfileForm,
    status: String,
    review: Option<PlanReviewState>,
    run_reports: Vec<RunReport>,
    missed_schedule_notices: Vec<MissedScheduleNotice>,
    scheduler_events: Vec<SchedulerEvent>,
    selected_run_report: Option<RunId>,
    pending_report_action: Option<PendingReportAction>,
    review_details_open: bool,
    help_topic: HelpTopic,
    tray: Option<TrayRuntime>,
    tray_retry_at: Option<Instant>,
    window_hidden_to_tray: bool,
    quit_flow: QuitFlow,
    exit_requested: bool,
    active_analysis: Option<ActiveAnalysis>,
    active_manual_run: Option<ActiveManualRun>,
    manual_deletion_method: Option<DeletionMethod>,
    last_manual_run_id: Option<RunId>,
    notifications: Vec<UiNotification>,
    known_scheduler_event_ids: BTreeSet<u64>,
    workspace_tab: WorkspaceTab,
    reconnect_prompt: Option<ReconnectPrompt>,
    destination_creation_required: Option<PathBuf>,
    folder_gate: FolderGate,
    pending_folder_check: bool,
    pending_folder_pick: Option<PendingFolderPick>,
}

impl SyncPlusApp {
    pub fn new() -> Result<Self, syncplus_core::StorageError> {
        Self::new_with_store(RunEvidenceStore::open_canonical()?)
    }

    pub fn new_with_store(store: RunEvidenceStore) -> Result<Self, syncplus_core::StorageError> {
        Self::new_with_store_and_secret_store(store, syncplus_core::DesktopKeyring::new())
    }

    pub fn new_with_store_and_secret_store<S: SecretStore + 'static>(
        store: RunEvidenceStore,
        secret_store: S,
    ) -> Result<Self, syncplus_core::StorageError> {
        let settings = store.load_settings()?;
        let profiles = store.list_profiles()?;
        let run_reports = store.list_run_reports()?;
        let missed_schedule_notices = store.list_missed_schedule_notices()?;
        let scheduler_events = store.list_scheduler_events()?;
        let selected_run_report = None;
        let known_scheduler_event_ids = scheduler_events
            .iter()
            .map(SchedulerEvent::event_id)
            .collect();
        let (view, form, status) = if let Some(profile) = profiles.first() {
            (
                AppView::Sync,
                ProfileForm::from_persisted(profile),
                format!("Ready to review {}.", profile.profile().name()),
            )
        } else {
            (
                AppView::Welcome,
                ProfileForm::default(),
                "Ready. Create a Sync Profile to begin.".to_owned(),
            )
        };
        Ok(Self {
            store,
            secret_store: Box::new(secret_store),
            settings,
            profiles,
            view,
            wizard_step: None,
            form,
            status,
            review: None,
            run_reports,
            missed_schedule_notices,
            scheduler_events,
            selected_run_report,
            pending_report_action: None,
            review_details_open: false,
            help_topic: HelpTopic::GettingStarted,
            tray: None,
            tray_retry_at: None,
            window_hidden_to_tray: false,
            quit_flow: QuitFlow::None,
            exit_requested: false,
            active_analysis: None,
            active_manual_run: None,
            manual_deletion_method: None,
            last_manual_run_id: None,
            notifications: Vec::new(),
            known_scheduler_event_ids,
            workspace_tab: WorkspaceTab::Folders,
            reconnect_prompt: None,
            destination_creation_required: None,
            folder_gate: FolderGate::Unknown,
            pending_folder_check: view == AppView::Sync,
            pending_folder_pick: None,
        })
    }

    pub fn mode(&self) -> ApplicationMode {
        self.settings.mode()
    }

    pub fn theme(&self) -> ThemePreference {
        self.settings.theme()
    }

    pub fn profiles(&self) -> &[PersistedSyncProfile] {
        &self.profiles
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn run_reports(&self) -> &[RunReport] {
        &self.run_reports
    }

    pub fn missed_schedule_notices(&self) -> &[MissedScheduleNotice] {
        &self.missed_schedule_notices
    }

    pub fn scheduler_events(&self) -> &[SchedulerEvent] {
        &self.scheduler_events
    }

    pub fn notifications(&self) -> &[UiNotification] {
        &self.notifications
    }

    pub const fn window_hidden_to_tray(&self) -> bool {
        self.window_hidden_to_tray
    }

    pub fn active_manual_run_id(&self) -> Option<RunId> {
        self.active_manual_run.as_ref().map(|run| run.run_id)
    }

    pub fn selected_run_report(&self) -> Option<&RunReport> {
        self.selected_run_report.and_then(|run_id| {
            self.run_reports
                .iter()
                .find(|report| report.run_id() == run_id)
        })
    }

    pub fn help_topic(&self) -> HelpTopic {
        self.help_topic
    }

    pub fn selected_help_entry(&self) -> HelpEntry {
        help_entry(self.help_topic)
    }

    pub fn select_help_topic(&mut self, topic: HelpTopic) {
        self.help_topic = topic;
    }

    fn show_welcome(&mut self) {
        self.view = AppView::Welcome;
        self.wizard_step = None;
    }

    fn show_profiles(&mut self) {
        self.view = AppView::Profiles;
        self.wizard_step = None;
    }

    fn show_settings(&mut self) {
        self.view = AppView::Settings;
        self.wizard_step = None;
    }

    fn show_sync_workspace(&mut self) {
        self.view = AppView::Sync;
        self.wizard_step = None;
    }

    fn open_sync_workspace(&mut self) {
        if self.form.id.is_some() {
            self.show_sync_workspace();
        } else {
            self.start_new_profile();
        }
    }

    fn show_reports(&mut self) {
        self.view = AppView::Sync;
        self.workspace_tab = WorkspaceTab::Report;
        self.wizard_step = None;
    }

    fn show_help(&mut self, topic: HelpTopic) {
        self.help_topic = topic;
        self.view = AppView::Help;
        self.wizard_step = None;
    }

    fn chrome_surface(&self) -> ChromeSurface {
        match self.view {
            AppView::Welcome => ChromeSurface::Overview,
            AppView::Profiles => ChromeSurface::Profiles,
            AppView::Settings => ChromeSurface::Settings,
            AppView::Wizard | AppView::Sync => ChromeSurface::SyncWorkspace,
            AppView::Help => ChromeSurface::Help,
        }
    }

    fn recovery_review_pending(&self) -> bool {
        chrome::recovery_review_is_pending(self.run_reports.iter().map(RunReport::status))
    }

    fn last_run_status_for_active_profile(&self) -> Option<RunReportStatus> {
        self.run_reports.iter().find_map(|report| {
            (report.snapshot().profile().name() == self.form.name).then_some(report.status())
        })
    }

    fn recovery_review_pending_for_active_profile(&self) -> bool {
        chrome::recovery_review_is_pending(self.run_reports.iter().filter_map(|report| {
            (report.snapshot().profile().name() == self.form.name).then_some(report.status())
        }))
    }

    fn overview_activity(&self) -> chrome::OverviewActivity {
        let mut activity = chrome::OverviewActivity {
            files_transferred: 0,
            bytes_transferred: 0,
            active_profiles: self.profiles.len() as u64,
            completed_runs: 0,
        };
        for report in &self.run_reports {
            if report.status() == RunReportStatus::Completed {
                activity.completed_runs += 1;
            }
            for item in report.items() {
                if !matches!(item.outcome(), ActionOutcome::Completed) {
                    continue;
                }
                if !matches!(
                    item.operation(),
                    PlanActionKind::CopyToDestination | PlanActionKind::OverwriteDestination
                ) {
                    continue;
                }
                activity.files_transferred += 1;
                activity.bytes_transferred += item
                    .progress_bytes()
                    .max(item.journal().plan().planned_bytes().unwrap_or(0));
            }
        }
        activity
    }

    fn profile_form_is_dirty(&self) -> bool {
        match self.form.id.and_then(|id| {
            self.profiles
                .iter()
                .find(|profile| profile.id() == id)
                .map(ProfileForm::from_persisted)
        }) {
            Some(saved) => saved != self.form,
            None => true,
        }
    }

    fn open_recovery_review(&mut self) {
        self.show_reports();
        self.help_topic = HelpTopic::Recovery;
    }

    pub fn refresh_run_reports(&mut self) -> Result<(), UiValidationError> {
        let reports = self
            .store
            .list_run_reports()
            .map_err(|error| UiValidationError::Core(error.to_string()))?;
        let selected = self
            .selected_run_report
            .filter(|run_id| reports.iter().any(|report| report.run_id() == *run_id));
        self.run_reports = reports;
        self.missed_schedule_notices = self
            .store
            .list_missed_schedule_notices()
            .map_err(|error| UiValidationError::Core(error.to_string()))?;
        let scheduler_events = self
            .store
            .list_scheduler_events()
            .map_err(|error| UiValidationError::Core(error.to_string()))?;
        self.record_new_scheduler_notifications(&scheduler_events);
        self.scheduler_events = scheduler_events;
        self.selected_run_report = selected;
        if self
            .pending_report_action
            .is_some_and(|action| match action {
                PendingReportAction::RemoveCompletedReport(run_id)
                | PendingReportAction::DiscardUnresolvedRun(run_id) => self
                    .run_reports
                    .iter()
                    .all(|report| report.run_id() != run_id),
            })
        {
            self.pending_report_action = None;
        }
        Ok(())
    }

    fn record_new_scheduler_notifications(&mut self, events: &[SchedulerEvent]) {
        for event in events {
            if !self.known_scheduler_event_ids.insert(event.event_id()) {
                continue;
            }
            let message = notification_for_scheduler_event(event);
            if should_post_desktop_notification(
                self.window_hidden_to_tray,
                message.suppress_desktop,
            ) {
                let mut sink = DesktopNotificationSink;
                let _ = self
                    .store
                    .deliver_scheduler_notification(event.event_id(), &mut sink);
            }
            self.remember_notification(message);
        }
    }

    fn push_notification(&mut self, notification: UiNotification) {
        if should_post_desktop_notification(
            self.window_hidden_to_tray,
            notification.suppress_desktop,
        ) {
            let _ = deliver_desktop_notification(
                &notification.title,
                &notification.reason,
                &notification.next_action,
            );
        }
        self.remember_notification(notification);
    }

    fn remember_notification(&mut self, notification: UiNotification) {
        self.notifications.insert(0, notification);
        self.notifications.truncate(20);
    }

    pub fn start_manual_run(&mut self) -> Result<(), UiValidationError> {
        if !self.can_synchronise() {
            return Err(UiValidationError::Core(
                "Synchronise is unavailable until the folders are connected and Execution Confirmation is recorded.".to_owned(),
            ));
        }
        let current_profile = self.validated_profile()?;
        if !self.review_matches_current_configuration(&current_profile) {
            return Err(self.invalidate_stale_review());
        }
        if self.active_manual_run.is_some() {
            return Err(UiValidationError::Core(
                "a manual Sync Run is already active".to_owned(),
            ));
        }
        let (profile, expected) = {
            let review = self
                .review
                .as_ref()
                .ok_or(UiValidationError::ReviewNotReady)?;
            if !review.confirmed {
                return Err(UiValidationError::ReviewNotReady);
            }
            let expected = review
                .confirmed_plan
                .clone()
                .ok_or(UiValidationError::ReviewNotReady)?;
            let profile = expected.profile().clone();
            (profile, expected)
        };
        let run_id = self
            .store
            .next_run_id()
            .map_err(|error| UiValidationError::Core(error.to_string()))?;
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new()
            .name(format!("syncplus-manual-run-{}", run_id.value()))
            .spawn(move || {
                let result = execute_manual_run(run_id, profile, expected, worker_cancel);
                let _ = sender.send(ManualRunCompletion { run_id, result });
            })
            .map_err(|error| {
                UiValidationError::Core(format!("could not start Sync Run: {error}"))
            })?;
        self.active_manual_run = Some(ActiveManualRun {
            run_id,
            started: Instant::now(),
            cancel,
            receiver,
        });
        self.last_manual_run_id = Some(run_id);
        self.status = format!(
            "Manual Sync Run {} is active. Closing the window hides SyncPlus and leaves this run active.",
            run_id.value()
        );
        Ok(())
    }

    fn request_synchronise(&mut self) {
        if self.active_manual_run.is_some() {
            self.status =
                "A Manual Sync Run is already active. Review its Run Report for progress."
                    .to_owned();
            return;
        }

        match self.review.as_ref() {
            Some(review) if review.confirmed => {
                if let Err(error) = self.start_manual_run() {
                    self.status = format!("Synchronise was not started: {error}");
                }
            }
            Some(_) => {
                self.status = "Review the current read-only plan and complete Execution Confirmation before Synchronise can change files.".to_owned();
            }
            None => {
                if let Err(error) = self.analyze_profile() {
                    self.status = format_form_validation_diagnostic(&self.form, &error);
                } else {
                    self.status = "Fresh Analysis completed. Review the plan, pass Run Precheck, and confirm the exact scope before Synchronise can change files.".to_owned();
                }
            }
        }
    }

    fn request_synchronise_async(&mut self, context: &egui::Context) {
        let _ = context;
        if !self.can_synchronise() {
            self.status = "Synchronise is unavailable until the folders are connected, Fresh Analysis passes, and Execution Confirmation is recorded.".to_owned();
            return;
        }
        self.request_synchronise();
    }

    fn request_manual_cancel(&mut self, run_id: RunId) {
        if let Some(active) = self
            .active_manual_run
            .as_ref()
            .filter(|active| active.run_id == run_id)
        {
            active.cancel.store(true, Ordering::Release);
            self.status = format!(
                "Cancellation requested for Manual Sync Run {}. The core workflow is settling its durable boundary; source data remains protected until verification.",
                run_id.value()
            );
        }
    }

    fn poll_manual_run(&mut self, context: &egui::Context) {
        let completion = match self
            .active_manual_run
            .as_ref()
            .map(|active| active.receiver.try_recv())
        {
            Some(Ok(completion)) => completion,
            Some(Err(TryRecvError::Empty)) => return,
            Some(Err(TryRecvError::Disconnected)) => {
                let run_id = self
                    .active_manual_run
                    .take()
                    .expect("active run checked")
                    .run_id;
                self.manual_deletion_method = None;
                if let Some(review) = self.review.as_mut() {
                    review.confirmed = false;
                    review.confirmed_plan = None;
                }
                self.quit_flow = QuitFlow::None;
                self.status = format!(
                    "Manual Sync Run {} ended without a completion message. Keep the source preserved and inspect any available Run Report or Recovery Review evidence.",
                    run_id.value()
                );
                return;
            }
            None => return,
        };
        let waiting_to_quit = self.quit_flow == QuitFlow::Stopping(completion.run_id);
        self.active_manual_run = None;
        self.manual_deletion_method = None;
        if let Some(review) = self.review.as_mut() {
            review.confirmed = false;
            review.confirmed_plan = None;
        }
        let error_message = match completion.result {
            Ok(report) => {
                self.status = format!(
                    "Manual Sync Run {} settled as {}.",
                    completion.run_id.value(),
                    run_report_status_label(report.status())
                );
                None
            }
            Err(error) => {
                self.status = format!(
                    "Manual Sync Run {} did not settle normally: {error}",
                    completion.run_id.value()
                );
                Some(error)
            }
        };
        if let Err(error) = self.refresh_run_reports() {
            self.status = format!("Run Reports are unavailable: {error}");
        }
        let durable_terminal_report = self
            .run_reports
            .iter()
            .find(|report| report.run_id() == completion.run_id)
            .is_some_and(|report| report.status() != RunReportStatus::InProgress);
        if let Some(report) = self
            .run_reports
            .iter()
            .find(|report| report.run_id() == completion.run_id)
        {
            self.push_notification(notification_for_report(report));
        } else if error_message.is_some() {
            self.push_notification(UiNotification {
                title: "Sync Run did not settle".to_owned(),
                reason: "The workflow ended before a settled Run Report was available.".to_owned(),
                next_action: "Open Run Reports and inspect any available recovery evidence."
                    .to_owned(),
                run_id: Some(completion.run_id),
                suppress_desktop: false,
            });
        }
        if waiting_to_quit && durable_terminal_report {
            self.quit_flow = QuitFlow::None;
            self.exit_requested = true;
            context.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if waiting_to_quit {
            self.quit_flow = QuitFlow::None;
            self.status = format!(
                "Cancellation for Manual Sync Run {} could not be confirmed in a durable terminal Run Report; SyncPlus remains open for Recovery Review.",
                completion.run_id.value()
            );
        }
    }

    fn resolve_pending_folder_pick(&mut self, frame: &eframe::Frame) {
        let Some(pending) = self.pending_folder_pick.take() else {
            return;
        };
        let Some(path) = crate::folder_dialog::pick_folder(frame, &pending.title) else {
            return;
        };
        let endpoint = if pending.peer_a {
            &mut self.form.peer_a
        } else {
            &mut self.form.peer_b
        };
        endpoint.local_path = path.to_string_lossy().into_owned();
        if endpoint.name.trim().is_empty() {
            endpoint.name = pending.title.clone();
        }
        if pending.check_folders {
            self.folder_gate = FolderGate::Unknown;
            self.pending_folder_check = true;
        }
    }

    fn tick_while_running(&mut self, context: &egui::Context) {
        self.ensure_tray(context);
        self.process_tray_commands(context);
        self.poll_analysis();
        self.poll_manual_run(context);
        if self.active_manual_run.is_some() {
            let _ = self.refresh_run_reports();
        }
        if !self.exit_requested && tray::viewport_close_requested(context) {
            self.handle_close_request(context);
        }
        if self.exit_requested {
            context.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        context.request_repaint_after(Duration::from_millis(
            if self.active_manual_run.is_some() || self.active_analysis.is_some() {
                200
            } else {
                1_000
            },
        ));
    }

    fn ensure_tray(&mut self, context: &egui::Context) {
        if let Some(tray) = self.tray.as_ref() {
            tray.bind_repaint_context(context);
            return;
        }
        if !tray::should_retry_tray(self.tray_retry_at, Instant::now()) {
            return;
        }
        match TrayRuntime::start() {
            Ok(tray) => {
                tray.bind_repaint_context(context);
                self.tray = Some(tray);
                self.tray_retry_at = None;
                if self.status == tray::TRAY_UNAVAILABLE_COPY {
                    self.status = "SyncPlus is available in the system tray.".to_owned();
                }
            }
            Err(_) => {
                let first_failure = self.tray_retry_at.is_none();
                self.tray_retry_at = Some(tray::next_tray_retry(Instant::now()));
                if first_failure {
                    self.status = tray::TRAY_UNAVAILABLE_COPY.to_owned();
                }
            }
        }
    }

    fn process_tray_commands(&mut self, context: &egui::Context) {
        let commands = self
            .tray
            .as_ref()
            .map(TrayRuntime::take_commands)
            .unwrap_or_default();
        for command in commands {
            match command {
                TrayCommand::ShowWindow => self.show_window(context),
                TrayCommand::Quit => self.request_quit(context),
            }
        }
    }

    fn show_window(&mut self, context: &egui::Context) {
        self.window_hidden_to_tray = false;
        context.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        context.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    fn hide_to_tray(&mut self, context: &egui::Context) {
        self.tray_retry_at = None;
        self.ensure_tray(context);
        context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        if window_close_decision(self.tray.is_some()) == WindowCloseDecision::KeepVisible {
            self.status = tray::TRAY_UNAVAILABLE_COPY.to_owned();
            return;
        }
        self.window_hidden_to_tray = true;
        context.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        self.status = if let Some(active) = self.active_manual_run.as_ref() {
            format!(
                "SyncPlus is hidden in the system tray. Manual Sync Run {} continues; left-click the tray icon to show the window.",
                active.run_id.value()
            )
        } else {
            "SyncPlus is hidden in the system tray. Left-click the tray icon to show the window."
                .to_owned()
        };
    }

    fn request_quit(&mut self, context: &egui::Context) {
        match quit_decision(self.active_manual_run.is_some()) {
            QuitDecision::Exit => {
                self.exit_requested = true;
                context.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            QuitDecision::AskBeforeStopping => {
                let run_id = self
                    .active_manual_run
                    .as_ref()
                    .expect("active run checked")
                    .run_id;
                self.quit_flow = QuitFlow::ConfirmActive(run_id);
                self.show_window(context);
            }
        }
    }

    fn handle_close_request(&mut self, context: &egui::Context) {
        if !self.exit_requested && self.settings.hide_to_tray_on_window_close() {
            self.hide_to_tray(context);
        } else if !self.exit_requested {
            self.request_quit(context);
        }
    }

    fn draw_sidebar_actions(&mut self, ui: &mut egui::Ui, context: &egui::Context) {
        ui.separator();
        ui.add_space(8.0);
        if sidebar_exit_button(ui, "Exit").clicked() {
            self.request_quit(context);
        }
        ui.add_space(12.0);
        if context.input(|input| input.modifiers.command && input.key_pressed(egui::Key::Q)) {
            self.request_quit(context);
        }
    }

    fn draw_quit_dialog(&mut self, context: &egui::Context) {
        let mut keep_running = false;
        let mut stop_and_quit = false;
        let mut cancel = false;
        match self.quit_flow {
            QuitFlow::None => return,
            QuitFlow::ConfirmActive(run_id) => {
                egui::Window::new("Quit SyncPlus")
                    .collapsible(false)
                    .resizable(false)
                    .show(context, |ui| {
                        ui.heading("A manual Sync Run is active");
                        ui.label(format!("Manual Sync Run {} is still running.", run_id.value()));
                        ui.label("Keep running and hide leaves the run active and moves SyncPlus to the tray.");
                        ui.label(QUIT_ACTIVE_RUN_COPY);
                        ui.horizontal(|ui| {
                            if ui.button("Keep running and hide").clicked() {
                                keep_running = true;
                            }
                            if ui.button("Stop and Quit").clicked() {
                                stop_and_quit = true;
                            }
                            if ui.button("Cancel").clicked() {
                                cancel = true;
                            }
                        });
                    });
            }
            QuitFlow::Stopping(run_id) => {
                egui::Window::new("Stopping SyncPlus")
                    .collapsible(false)
                    .resizable(false)
                    .show(context, |ui| {
                        ui.heading("Waiting for the active Sync Run to settle");
                        ui.label(format!(
                            "Cancellation is settling for Manual Sync Run {}.",
                            run_id.value()
                        ));
                        ui.label(QUIT_STOPPING_COPY);
                    });
            }
        }
        if cancel {
            self.quit_flow = QuitFlow::None;
        } else if keep_running {
            self.quit_flow = QuitFlow::None;
            self.hide_to_tray(context);
        } else if stop_and_quit && let QuitFlow::ConfirmActive(run_id) = self.quit_flow {
            self.request_manual_cancel(run_id);
            self.quit_flow = QuitFlow::Stopping(run_id);
        }
    }

    pub fn request_missed_schedule_run_now(
        &mut self,
        notice_id: u64,
    ) -> Result<(), UiValidationError> {
        let notice = self
            .store
            .load_missed_schedule_notice(notice_id)
            .map_err(map_storage_error)?
            .ok_or_else(|| {
                UiValidationError::Core(format!("missed schedule notice {notice_id} was not found"))
            })?;
        if notice.decision() != MissedScheduleDecision::Pending {
            return Err(UiValidationError::Core(format!(
                "missed schedule notice {notice_id} already has a decision"
            )));
        }
        let profile_id = notice.profile_id();
        self.store
            .mark_missed_schedule_decision(notice_id, MissedScheduleDecision::RunNow)
            .map_err(map_storage_error)?;
        self.profiles = self
            .store
            .list_profiles()
            .map_err(|error| UiValidationError::Core(error.to_string()))?;
        self.select_profile(profile_id);
        let result = self.analyze_profile();
        self.refresh_run_reports()?;
        if result.is_ok() {
            self.status = "Run Now selected. Fresh Analysis and Run Precheck completed; review and request normal Execution Confirmation before any filesystem mutation.".to_owned();
        }
        result
    }

    pub fn record_missed_schedule_not_now(
        &mut self,
        notice_id: u64,
    ) -> Result<(), UiValidationError> {
        self.store
            .mark_missed_schedule_decision(notice_id, MissedScheduleDecision::NotNow)
            .map_err(map_storage_error)?;
        self.refresh_run_reports()?;
        self.status = "No, Not Now recorded. Synchronization did not succeed; the missed schedule remains visible in the durable notice history.".to_owned();
        Ok(())
    }

    pub fn select_run_report(&mut self, run_id: RunId) -> Result<(), UiValidationError> {
        if self
            .run_reports
            .iter()
            .any(|report| report.run_id() == run_id)
        {
            self.selected_run_report = Some(run_id);
            self.pending_report_action = None;
            self.status = format!("Viewing durable report for Sync Run {}.", run_id.value());
            Ok(())
        } else {
            Err(UiValidationError::Core(format!(
                "Sync Run report {} was not found",
                run_id.value()
            )))
        }
    }

    pub fn remove_completed_report(&mut self, run_id: RunId) -> Result<(), UiValidationError> {
        self.store
            .remove_completed_report(run_id)
            .map_err(map_storage_error)?;
        self.refresh_run_reports()?;
        self.status = format!(
            "Removed completed report metadata for Sync Run {}. Source and destination files were not changed.",
            run_id.value()
        );
        Ok(())
    }

    pub fn discard_unresolved_run(&mut self, run_id: RunId) -> Result<(), UiValidationError> {
        self.store
            .discard_unresolved_run(run_id)
            .map_err(map_storage_error)?;
        self.refresh_run_reports()?;
        self.status = format!(
            "Discarded unresolved report metadata for Sync Run {}. Source and destination files were not changed; Recovery Review evidence is no longer available in this report.",
            run_id.value()
        );
        Ok(())
    }

    pub fn mark_review_cleared(&mut self, run_id: RunId) -> Result<(), UiValidationError> {
        self.store
            .mark_review_cleared(run_id)
            .map_err(map_storage_error)?;
        self.refresh_run_reports()?;
        if let Some(report) = self
            .run_reports
            .iter()
            .find(|report| report.run_id() == run_id)
            .cloned()
        {
            self.push_notification(notification_for_report(&report));
        }
        self.status = format!(
            "Acknowledged the review for Sync Run {}. No source or destination files were changed.",
            run_id.value()
        );
        Ok(())
    }

    pub fn start_new_profile(&mut self) {
        self.form = ProfileForm::default();
        self.review = None;
        self.manual_deletion_method = None;
        self.view = AppView::Wizard;
        self.wizard_step = Some(ProfileWizardStep::SyncMethod);
        self.status =
            "New profile: One-Way Sync is selected and destructive actions are off.".to_owned();
    }

    pub fn clone_profile(&mut self, id: SyncProfileId) -> Result<(), UiValidationError> {
        let persisted = self
            .profiles
            .iter()
            .find(|profile| profile.id() == id)
            .cloned()
            .ok_or_else(|| UiValidationError::Core(format!("Sync Profile {id:?} was not found")))?;
        let source = persisted.profile();
        let has_unattended_authorization =
            persisted.authorizations().allow_unattended_destructive()
                || persisted
                    .authorizations()
                    .allow_unattended_permanent_removal();
        let mut form = ProfileForm::from_persisted(&persisted);
        form.id = None;
        form.profile_revision = None;
        form.name = self.next_clone_name(source.name());
        form.peer_a = form.peer_a.without_saved_credentials();
        form.peer_b = form.peer_b.without_saved_credentials();
        form.deletion_method = form.safe_delete.then_some(DeletionMethod::Trash);
        form.clone_source = Some(id);
        form.clone_source_endpoints = Some((source.peer_a().clone(), source.peer_b().clone()));
        form.clone_source_authorizations = persisted.authorizations();
        form.profile_authorizations = AuthorizationSnapshot::default();
        form.clone_authorization_choice = CloneAuthorizationChoice::Reset;
        form.clone_authorization_confirmed = !has_unattended_authorization;
        self.form = form;
        self.review = None;
        self.manual_deletion_method = None;
        self.status = format!(
            "Cloned {} as an editable copy. Review both endpoints; saved credentials and Permanent Removal authorization are not copied.",
            source.name()
        );
        Ok(())
    }

    pub fn set_mode(&mut self, mode: ApplicationMode) {
        if self.settings.mode() != mode {
            self.clear_review();
        }
        self.settings = ApplicationSettings::new(mode, self.settings.theme())
            .with_hide_to_tray_on_window_close(self.settings.hide_to_tray_on_window_close());
        if let Err(error) = self.store.save_settings(&self.settings) {
            self.status = format!("Could not save mode preference: {error}");
        } else {
            self.status = format!("{} enabled.", mode_label(mode));
        }
    }

    pub fn set_theme(&mut self, theme: ThemePreference) {
        self.settings = ApplicationSettings::new(self.settings.mode(), theme)
            .with_hide_to_tray_on_window_close(self.settings.hide_to_tray_on_window_close());
        if let Err(error) = self.store.save_settings(&self.settings) {
            self.status = format!("Could not save theme preference: {error}");
        }
    }

    fn set_hide_to_tray_on_window_close(&mut self, enabled: bool) {
        self.settings = self.settings.with_hide_to_tray_on_window_close(enabled);
        if let Err(error) = self.store.save_settings(&self.settings) {
            self.status = format!("Could not save window-close preference: {error}");
        }
    }

    pub fn validate_profile(&mut self) -> Result<(), UiValidationError> {
        self.validated_profile()?;
        self.status = "Profile is valid. No run has been started.".to_owned();
        Ok(())
    }

    pub fn save_profile(&mut self) -> Result<SyncProfileId, UiValidationError> {
        let profile = self.validated_profile()?;
        let authorizations = self.validate_clone(&profile)?;
        let schedule =
            if self.settings.mode() == ApplicationMode::Advanced || self.form.schedule_enabled {
                Some(self.form.build_schedule()?)
            } else {
                None
            };
        if self.form.schedule_enabled
            && profile.options().safe_delete
            && profile.options().deletion_method.is_none()
        {
            return Err(UiValidationError::DeletionMethodRequired);
        }
        let existing_schedule_enabled = self.form.id.and_then(|id| {
            self.profiles
                .iter()
                .find(|profile| profile.id() == id)
                .map(PersistedSyncProfile::schedule_enabled)
        });
        if self.settings.mode() != ApplicationMode::Advanced
            && schedule.as_ref().is_some_and(ScheduleDefinition::enabled)
            && existing_schedule_enabled != Some(true)
        {
            return Err(UiValidationError::ScheduleRequiresAdvanced);
        }
        if self.form.schedule_enabled
            && profile.options().deletion_method == Some(DeletionMethod::PermanentRemoval)
            && !authorizations.allow_unattended_permanent_removal()
        {
            return Err(UiValidationError::PermanentRemovalAuthorizationRequired);
        }
        let persisted = match self.form.id {
            Some(id) => self
                .store
                .update_profile_with_authorizations_if_revision(
                    id,
                    &profile,
                    authorizations,
                    self.form.profile_revision.ok_or_else(|| {
                        UiValidationError::Core(
                            "the selected profile has no revision; reload it before saving"
                                .to_owned(),
                        )
                    })?,
                )
                .map_err(map_storage_error)?,
            None => self
                .store
                .create_profile_with_authorizations(&profile, authorizations)
                .map_err(map_storage_error)?,
        };
        let id = persisted.id();
        let persisted = if self.settings.mode() == ApplicationMode::Advanced {
            if let Some(schedule) = schedule {
                self.store
                    .update_schedule(id, Some(schedule), self.settings.mode())
                    .map_err(map_storage_error)?
            } else {
                persisted
            }
        } else {
            persisted
        };
        self.form = ProfileForm::from_persisted(&persisted);
        self.review = None;
        self.manual_deletion_method = None;
        self.profiles = self
            .store
            .list_profiles()
            .map_err(|error| UiValidationError::Core(error.to_string()))?;
        self.status = "Profile saved. Changes apply to future runs; an active run keeps its Profile Snapshot.".to_owned();
        Ok(id)
    }

    fn validate_clone(
        &self,
        profile: &SyncProfile,
    ) -> Result<AuthorizationSnapshot, UiValidationError> {
        let Some(_source_id) = self.form.clone_source else {
            return Ok(self.form.profile_authorizations);
        };
        let Some((source_a, source_b)) = &self.form.clone_source_endpoints else {
            return Err(UiValidationError::Core(
                "clone source endpoints are unavailable; start the clone again".to_owned(),
            ));
        };
        if profile.peer_a().same_endpoint(source_a) && profile.peer_b().same_endpoint(source_b) {
            return Err(UiValidationError::CloneEndpointsUnchanged);
        }
        let source_authorizations = self.form.clone_source_authorizations;
        let has_unattended_authorization = source_authorizations.allow_unattended_destructive()
            || source_authorizations.allow_unattended_permanent_removal();
        if has_unattended_authorization && !self.form.clone_authorization_confirmed {
            return Err(UiValidationError::CloneAuthorizationConfirmationRequired);
        }
        if self.form.clone_authorization_choice
            == CloneAuthorizationChoice::CopyUnattendedDestructive
            && self.settings.mode() != ApplicationMode::Advanced
        {
            return Err(UiValidationError::CloneAuthorizationConfirmationRequired);
        }
        let copy_destructive = self.form.clone_authorization_choice
            == CloneAuthorizationChoice::CopyUnattendedDestructive;
        Ok(AuthorizationSnapshot::new(
            copy_destructive && source_authorizations.allow_unattended_destructive(),
            self.form
                .profile_authorizations
                .allow_unattended_permanent_removal(),
        ))
    }

    fn next_clone_name(&self, source_name: &str) -> String {
        let base = format!("{source_name} copy");
        if !self
            .profiles
            .iter()
            .any(|profile| profile.profile().name() == base)
        {
            return base;
        }
        for number in 2..=u32::MAX {
            let candidate = format!("{base} {number}");
            if !self
                .profiles
                .iter()
                .any(|profile| profile.profile().name() == candidate)
            {
                return candidate;
            }
        }
        base
    }

    fn validated_profile(&self) -> Result<SyncProfile, UiValidationError> {
        let profile = self.form.build()?;
        self.validate_profile_for_mode(&profile)?;
        for peer in [profile.peer_a(), profile.peer_b()] {
            if let Some(ssh) = peer.ssh_peer()
                && let SshAuthentication::SavedPassword(reference) = ssh.authentication()
            {
                self.secret_store
                    .load(&reference)
                    .map(|_| ())
                    .map_err(|error| match error {
                        SecretStoreError::Missing | SecretStoreError::Unavailable => {
                            UiValidationError::SavedSecretUnavailable
                        }
                    })?;
            }
        }
        Ok(profile)
    }

    fn validate_profile_for_mode(&self, profile: &SyncProfile) -> Result<(), UiValidationError> {
        syncplus_core::ProcessSpecification::from_profile_for_mode(profile, self.settings.mode())
            .map(|_| ())
            .map_err(map_profile_mode_error)
    }

    fn analyze_profile_snapshot_with_progress(
        profile: SyncProfile,
        mut on_phase: impl FnMut(AnalysisPhase),
        kind: AnalysisKind,
        application_mode: ApplicationMode,
        authorizations: AuthorizationSnapshot,
        schedule_enabled: bool,
    ) -> ProfileAnalysisResult {
        on_phase(AnalysisPhase::CheckingFolders);
        let precheck = if kind == AnalysisKind::FolderCheck {
            RunPrecheck::check_local_availability(&profile, &LocalPrecheckProbe::default())
                .map_err(|error| format_precheck_error(&profile, &error))
        } else {
            Self::fresh_local_precheck(&profile)
        };
        let analysis = match &precheck {
            Ok(result)
                if kind.inventory()
                    && !result
                        .blockers()
                        .iter()
                        .any(|blocker| blocker.kind() == PrecheckBlockerKind::PeerUnavailable) =>
            {
                on_phase(AnalysisPhase::ReadingFolders);
                Some(FreshAnalysis::analyze(&profile).map_err(|error| error.to_string()))
            }
            _ => None,
        };
        ProfileAnalysisResult {
            configuration: AnalysisConfiguration::new(
                profile,
                application_mode,
                authorizations,
                schedule_enabled,
            ),
            precheck,
            analysis,
        }
    }

    fn apply_analysis_result(
        &mut self,
        result: ProfileAnalysisResult,
    ) -> Result<(), UiValidationError> {
        let ProfileAnalysisResult {
            configuration,
            precheck,
            analysis,
        } = result;
        let profile = configuration.profile().clone();
        let application_mode = configuration.application_mode();
        let authorizations = configuration.authorizations();
        let schedule_enabled = configuration.schedule_enabled();
        self.manual_deletion_method = None;
        let precheck = match precheck {
            Ok(precheck) => precheck,
            Err(message) => {
                self.status = short_precheck_failure_status(&message);
                self.workspace_tab = WorkspaceTab::Review;
                self.reconnect_prompt = None;
                self.store_review_failure(profile, None, message.clone());
                return Err(UiValidationError::Core(message));
            }
        };

        if !precheck.can_execute() {
            let analysis = analysis.and_then(Result::ok);
            let conflicts = analysis.as_ref().and_then(|analysis| {
                (profile.mode() == SyncMode::Mirror)
                    .then(|| ConflictReviewState::from_analysis(analysis))
            });
            self.status = short_precheck_block_status(&profile, &precheck);
            self.reconnect_prompt = ReconnectPrompt::from_profile_precheck(&profile, &precheck);
            self.workspace_tab = if self.reconnect_prompt.is_some() {
                WorkspaceTab::Folders
            } else {
                WorkspaceTab::Review
            };
            self.review = Some(PlanReviewState {
                profile,
                precheck: Some(precheck),
                analysis,
                application_mode,
                authorizations,
                schedule_enabled,
                conflicts,
                error: None,
                stronger_confirmation_path: String::new(),
                confirmed: false,
                confirmed_plan: None,
            });
            return Err(UiValidationError::PrecheckBlocked);
        }

        let analysis = match analysis {
            Some(Ok(analysis)) => analysis,
            Some(Err(message)) => {
                self.store_review_failure(profile, Some(precheck), message.clone());
                self.status = format!("Fresh Analysis could not complete: {message}");
                return Err(UiValidationError::Analysis(message));
            }
            None => {
                let message = "Fresh Analysis did not return a result.".to_owned();
                self.store_review_failure(profile, Some(precheck), message.clone());
                self.status = message.clone();
                return Err(UiValidationError::Analysis(message));
            }
        };
        let conflicts = (profile.mode() == SyncMode::Mirror)
            .then(|| ConflictReviewState::from_analysis(&analysis));

        self.reconnect_prompt = None;
        self.workspace_tab = WorkspaceTab::Review;
        self.review = Some(PlanReviewState {
            profile,
            precheck: Some(precheck),
            analysis: Some(analysis),
            application_mode,
            authorizations,
            schedule_enabled,
            conflicts,
            error: None,
            stronger_confirmation_path: String::new(),
            confirmed: false,
            confirmed_plan: None,
        });
        self.status = "Fresh Analysis ready. Review the plan and consequences before confirmation."
            .to_owned();
        Ok(())
    }

    fn can_dry_run(&self) -> bool {
        self.folder_gate.dry_run_enabled() && self.active_analysis.is_none()
    }

    fn refresh_review_on_entry(&mut self, context: &egui::Context) {
        self.review = None;
        self.review_details_open = false;
        if let Err(error) = self.request_workspace_analysis(context) {
            self.status = format_form_validation_diagnostic(&self.form, &error);
        }
    }

    fn can_synchronise(&self) -> bool {
        self.folder_gate
            .synchronise_enabled(self.review.as_ref().is_some_and(|review| review.confirmed))
            && self.active_manual_run.is_none()
            && self
                .review
                .as_ref()
                .and_then(|review| review.precheck.as_ref())
                .is_some_and(PrecheckResult::can_execute)
    }

    fn start_analysis(&mut self, context: &egui::Context) -> Result<(), UiValidationError> {
        self.dispatch_analysis(context, AnalysisKind::DryRun)
    }

    fn request_workspace_analysis(
        &mut self,
        context: &egui::Context,
    ) -> Result<(), UiValidationError> {
        if self.folder_gate.check_folders_enabled() {
            self.start_folder_check(context)
        } else if self.can_dry_run() {
            self.start_analysis(context)
        } else {
            Err(UiValidationError::Core(
                "Connect the source and destination folders before Dry run.".to_owned(),
            ))
        }
    }

    fn start_folder_check(&mut self, context: &egui::Context) -> Result<(), UiValidationError> {
        if self.form.peer_a.kind == EndpointKind::Ssh || self.form.peer_b.kind == EndpointKind::Ssh
        {
            self.folder_gate = FolderGate::RemoteUnproven;
            self.reconnect_prompt = None;
            self.status =
                "SSH peers are proven on Dry run, not when the Sync Profile is opened.".to_owned();
            return Ok(());
        }
        self.folder_gate = FolderGate::Checking;
        self.dispatch_analysis(context, AnalysisKind::FolderCheck)
    }

    fn create_destination_folder(&mut self) -> Result<(), String> {
        let Some(expected) = self.destination_creation_required.clone() else {
            return Err("There is no missing destination folder awaiting creation.".to_owned());
        };
        let profile = self
            .form
            .build()
            .map_err(|error| format_form_validation_diagnostic(&self.form, &error))?;
        let destination = mapped_peers(&profile).1;
        if destination.is_ssh() || profile.effective_destination_root() != expected {
            self.destination_creation_required = None;
            self.folder_gate = FolderGate::Unknown;
            return Err(
                "The profile changed while the destination folder was awaiting creation. Run Check folders again."
                    .to_owned(),
            );
        }
        if expected.is_dir() {
            self.destination_creation_required = None;
            self.folder_gate = FolderGate::Ready;
            self.status =
                "Destination folder is ready. Source and destination are available.".to_owned();
            return Ok(());
        }
        if expected.exists() {
            return Err(format!(
                "The selected destination exists but is not a directory: {}",
                expected.display()
            ));
        }
        if expected.parent().is_none_or(|parent| !parent.is_dir()) {
            return Err(format!(
                "The parent of the selected destination is not available: {}",
                expected.display()
            ));
        }
        fs::create_dir(&expected).map_err(|error| {
            format!(
                "Could not create the destination folder {}: {error}",
                expected.display()
            )
        })?;
        if !expected.is_dir() {
            return Err(format!(
                "The destination folder was not available after creation: {}",
                expected.display()
            ));
        }
        if self.form.source == OneWaySource::PeerA {
            self.form.peer_b.local_path = expected.display().to_string();
        } else {
            self.form.peer_a.local_path = expected.display().to_string();
        }
        self.destination_creation_required = None;
        self.folder_gate = FolderGate::Ready;
        self.status = format!(
            "Destination folder created: {}. Source and destination are available.",
            expected.display()
        );
        Ok(())
    }

    fn dispatch_analysis(
        &mut self,
        context: &egui::Context,
        kind: AnalysisKind,
    ) -> Result<(), UiValidationError> {
        if self.active_analysis.is_some() {
            return Err(UiValidationError::Core(
                "Fresh Analysis is already running.".to_owned(),
            ));
        }
        let profile = self.validated_profile()?;
        let profile_name = profile.name().to_owned();
        let application_mode = self.settings.mode();
        let authorizations = self.form.profile_authorizations;
        let schedule_enabled = self.form.schedule_enabled;
        let (source_peer, _destination_peer) = mapped_peers(&profile);
        let source = source_peer.root().display().to_string();
        let destination = profile.effective_destination_root().display().to_string();
        let (sender, receiver) = mpsc::channel();
        let progress_sender = sender.clone();
        let repaint_context = context.clone();
        thread::Builder::new()
            .name("syncplus-fresh-analysis".to_owned())
            .spawn(move || {
                let result = SyncPlusApp::analyze_profile_snapshot_with_progress(
                    profile,
                    |phase| {
                        let _ = progress_sender.send(AnalysisWorkerEvent::Phase(phase));
                        repaint_context.request_repaint();
                    },
                    kind,
                    application_mode,
                    authorizations,
                    schedule_enabled,
                );
                let _ = sender.send(AnalysisWorkerEvent::Done(Box::new(result)));
                repaint_context.request_repaint();
            })
            .map_err(|error| {
                UiValidationError::Core(format!("could not start Fresh Analysis: {error}"))
            })?;
        if kind == AnalysisKind::DryRun {
            self.clear_review();
        }
        self.reconnect_prompt = None;
        self.active_analysis = Some(ActiveAnalysis {
            receiver,
            started: Instant::now(),
            profile_name: profile_name.clone(),
            source,
            destination,
            phase: AnalysisPhase::CheckingFolders,
            kind,
        });
        self.status = match kind {
            AnalysisKind::FolderCheck => {
                format!("Checking folders for {profile_name}. No files are being changed.")
            }
            AnalysisKind::DryRun => {
                format!("Fresh Analysis is running for {profile_name}. No files are being changed.")
            }
        };
        Ok(())
    }

    fn apply_folder_check_result(&mut self, result: ProfileAnalysisResult) {
        let ProfileAnalysisResult {
            configuration,
            precheck,
            ..
        } = result;
        let profile = configuration.profile().clone();
        match precheck {
            Ok(precheck) if precheck.can_execute() => {
                self.reconnect_prompt = None;
                let destination = mapped_peers(&profile).1;
                let path = profile.effective_destination_root();
                if !destination.is_ssh() && !path.is_dir() {
                    self.destination_creation_required = Some(path.clone());
                    self.folder_gate = FolderGate::Blocked;
                    self.status = format!(
                        "The destination folder does not exist yet: {}. Choose Create destination folder to continue.",
                        path.display()
                    );
                } else {
                    self.destination_creation_required = None;
                    self.folder_gate = FolderGate::Ready;
                    self.status = "Source and destination are available.".to_owned();
                }
            }
            Ok(precheck) => {
                self.destination_creation_required = None;
                self.folder_gate = FolderGate::Blocked;
                self.reconnect_prompt = ReconnectPrompt::from_profile_precheck(&profile, &precheck);
                self.status = short_precheck_block_status(&profile, &precheck);
            }
            Err(message) => {
                self.destination_creation_required = None;
                self.folder_gate = FolderGate::Blocked;
                self.status = short_precheck_failure_status(&message);
            }
        }
    }

    fn poll_analysis(&mut self) {
        enum Poll {
            Idle,
            Disconnected,
            Done(Box<ProfileAnalysisResult>, AnalysisKind),
        }
        let poll = {
            let Some(active) = self.active_analysis.as_mut() else {
                return;
            };
            loop {
                match active.receiver.try_recv() {
                    Ok(AnalysisWorkerEvent::Phase(phase)) => active.phase = phase,
                    Ok(AnalysisWorkerEvent::Done(result)) => break Poll::Done(result, active.kind),
                    Err(TryRecvError::Empty) => break Poll::Idle,
                    Err(TryRecvError::Disconnected) => break Poll::Disconnected,
                }
            }
        };
        match poll {
            Poll::Idle => {}
            Poll::Disconnected => {
                self.active_analysis = None;
                self.folder_gate = FolderGate::Unknown;
                self.status =
                    "Fresh Analysis stopped before returning a result. Run it again.".to_owned();
            }
            Poll::Done(result, kind) => {
                self.active_analysis = None;
                let current_profile = self.form.build();
                let current_configuration_matches = current_profile.as_ref().is_ok_and(|profile| {
                    analysis_result_matches_current_configuration(
                        &result,
                        profile,
                        self.settings.mode(),
                        self.form.profile_authorizations,
                        self.form.schedule_enabled,
                    )
                });
                if !current_configuration_matches {
                    self.folder_gate = FolderGate::Unknown;
                    self.status = "Fresh Analysis finished for an older profile, mode, or authorization state; run it again to review the current configuration.".to_owned();
                    return;
                }
                match kind {
                    AnalysisKind::FolderCheck => self.apply_folder_check_result(*result),
                    AnalysisKind::DryRun => {
                        let blocked = result
                            .precheck
                            .as_ref()
                            .ok()
                            .is_some_and(|precheck| !precheck.can_execute());
                        self.folder_gate = if blocked {
                            FolderGate::Blocked
                        } else if result.precheck.is_ok() {
                            FolderGate::Ready
                        } else {
                            FolderGate::Blocked
                        };
                        let _ = self.apply_analysis_result(*result);
                    }
                }
            }
        }
    }

    pub fn analyze_profile(&mut self) -> Result<(), UiValidationError> {
        let profile = self.validated_profile()?;
        let result = Self::analyze_profile_snapshot_with_progress(
            profile,
            |_| {},
            AnalysisKind::DryRun,
            self.settings.mode(),
            self.form.profile_authorizations,
            self.form.schedule_enabled,
        );
        self.apply_analysis_result(result)
    }

    pub fn conflict_entries(&self) -> Option<&[ConflictEntry]> {
        self.review
            .as_ref()
            .and_then(|review| review.conflicts.as_ref())
            .map(|conflicts| conflicts.review.entries())
    }

    pub fn conflict_resolution(
        &self,
        relative_path: impl Into<PathBuf>,
    ) -> Option<ConflictResolution> {
        let relative_path = relative_path.into();
        let review = self.review.as_ref()?;
        let conflicts = review.conflicts.as_ref()?;
        let entries = conflicts
            .review
            .entries()
            .iter()
            .filter(|entry| entry.relative_path() == relative_path)
            .collect::<Vec<_>>();
        (entries.len() == 1)
            .then(|| conflicts.decisions.get(&entries[0].key()).copied())
            .flatten()
    }

    pub fn conflict_entry_resolution(&self, key: &ConflictEntryKey) -> Option<ConflictResolution> {
        self.review
            .as_ref()
            .and_then(|review| review.conflicts.as_ref())
            .and_then(|conflicts| conflicts.decisions.get(key).copied())
    }

    pub fn set_conflict_resolution(
        &mut self,
        relative_path: impl Into<PathBuf>,
        resolution: ConflictResolution,
    ) -> Result<(), UiValidationError> {
        let relative_path = relative_path.into();
        let key = {
            let review = self
                .review
                .as_ref()
                .ok_or(UiValidationError::ConflictReviewNotReady)?;
            let conflicts = review
                .conflicts
                .as_ref()
                .ok_or(UiValidationError::ConflictReviewNotReady)?;
            let mut entries = conflicts
                .review
                .entries()
                .iter()
                .filter(|entry| entry.relative_path() == relative_path);
            let entry = entries.next().ok_or_else(|| {
                UiValidationError::Resolution(format!(
                    "no reviewed conflict exists for {}",
                    relative_path.display()
                ))
            })?;
            if entries.next().is_some() {
                return Err(UiValidationError::Resolution(format!(
                    "multiple reviewed conflicts use {}; select the typed conflict row",
                    relative_path.display()
                )));
            }
            entry.key()
        };
        self.set_conflict_entry_resolution(&key, resolution)
    }

    pub fn set_conflict_entry_resolution(
        &mut self,
        key: &ConflictEntryKey,
        resolution: ConflictResolution,
    ) -> Result<(), UiValidationError> {
        let conflicts = self
            .review
            .as_mut()
            .and_then(|review| review.conflicts.as_mut())
            .ok_or(UiValidationError::ConflictReviewNotReady)?;
        let entry = conflicts
            .review
            .entries()
            .iter()
            .find(|entry| entry.key() == *key)
            .ok_or_else(|| {
                UiValidationError::Resolution(format!(
                    "no reviewed conflict exists for {}",
                    key.relative_path().display()
                ))
            })?;
        if !entry.available_resolutions().contains(&resolution) {
            return Err(UiValidationError::Resolution(format!(
                "{} is not a safe decision for a {} conflict; preserve or defer it for review",
                resolution_label(resolution),
                conflict_kind_label(entry.kind())
            )));
        }
        conflicts.decisions.insert(key.clone(), resolution);
        conflicts.resolution_run = None;
        conflicts.confirmed = false;
        conflicts.error = None;
        self.status = format!(
            "Selected {} for {}. Start a fresh Resolution Run review before any confirmation.",
            resolution_label(resolution),
            key.relative_path().display()
        );
        Ok(())
    }

    pub fn start_resolution_run(&mut self) -> Result<(), UiValidationError> {
        let current_profile = self.validated_profile()?;
        let precheck = Self::fresh_local_precheck(&current_profile).map_err(|message| {
            self.status = format!("Fresh precheck could not complete: {message}");
            UiValidationError::Core(message)
        })?;
        if !precheck.can_execute() {
            if let Some(review) = self.review.as_mut() {
                review.precheck = Some(precheck);
                review.confirmed = false;
                review.error = Some("fresh precheck found blockers".to_owned());
            }
            self.status =
                "Fresh precheck found blockers; Resolution Run remains unavailable.".to_owned();
            return Err(UiValidationError::PrecheckBlocked);
        }
        let (reviewed_profile, reviewed_analysis, decisions) = {
            let review = self
                .review
                .as_ref()
                .ok_or(UiValidationError::ConflictReviewNotReady)?;
            let conflicts = review
                .conflicts
                .as_ref()
                .ok_or(UiValidationError::ResolutionRequiresMirror)?;
            if review.profile.mode() != SyncMode::Mirror {
                return Err(UiValidationError::ResolutionRequiresMirror);
            }
            if review.profile != current_profile {
                return Err(UiValidationError::Resolution(
                    "the profile changed; run Fresh Analysis again before reviewing conflicts"
                        .to_owned(),
                ));
            }
            if !conflicts.has_all_decisions() {
                return Err(UiValidationError::UnresolvedItems);
            }
            let decisions = conflicts
                .review
                .entries()
                .iter()
                .map(|entry| ConflictDecision::for_entry(entry, conflicts.decisions[&entry.key()]))
                .collect::<Vec<_>>();
            let reviewed_analysis = review
                .analysis
                .clone()
                .ok_or(UiValidationError::ConflictReviewNotReady)?;
            (review.profile.clone(), reviewed_analysis, decisions)
        };

        let fresh_analysis = FreshAnalysis::analyze(&reviewed_profile)
            .map_err(|error| UiValidationError::Resolution(error.to_string()))?;
        let changed_paths = reviewed_analysis
            .revision()
            .changed_paths(&fresh_analysis.revision());
        if !changed_paths.is_empty() {
            let message = format!(
                "the reviewed conflict state changed for {changed_paths:?}; run Fresh Analysis again"
            );
            if let Some(review) = self.review.as_mut()
                && let Some(conflicts) = review.conflicts.as_mut()
            {
                conflicts.confirmed = false;
                conflicts.error = Some(message.clone());
            }
            self.status = format!("Resolution Run was not started: {message}");
            return Err(UiValidationError::Resolution(message));
        }
        let plan = fresh_analysis
            .resolve_conflicts(decisions)
            .map_err(|error| UiValidationError::Resolution(error.to_string()))?;
        let resolution_run = ResolutionRun::from_analysis(&fresh_analysis, plan, None)
            .map_err(|error| UiValidationError::Resolution(error.to_string()))?;
        if let Some(review) = self.review.as_mut() {
            if let Some(conflicts) = review.conflicts.as_mut() {
                conflicts.resolution_run = Some(resolution_run);
                conflicts.confirmed = false;
                conflicts.error = None;
            }
            review.precheck = Some(precheck);
        }
        self.status = "Resolution Run review started after Fresh Analysis. Review every whole-file decision before confirmation.".to_owned();
        Ok(())
    }

    pub fn confirm_resolution_run(&mut self) -> Result<(), UiValidationError> {
        let current_profile = self.validated_profile()?;
        let precheck = Self::fresh_local_precheck(&current_profile).map_err(|message| {
            self.status = format!("Fresh precheck could not complete: {message}");
            UiValidationError::Core(message)
        })?;
        if !precheck.can_execute() {
            if let Some(review) = self.review.as_mut() {
                review.precheck = Some(precheck);
                if let Some(conflicts) = review.conflicts.as_mut() {
                    conflicts.confirmed = false;
                    conflicts.error = Some("fresh precheck found blockers".to_owned());
                }
            }
            self.status =
                "Fresh precheck found blockers; Resolution Run confirmation remains unavailable."
                    .to_owned();
            return Err(UiValidationError::PrecheckBlocked);
        }
        let resolution_run = self
            .review
            .as_ref()
            .and_then(|review| review.conflicts.as_ref())
            .and_then(|conflicts| conflicts.resolution_run.as_ref())
            .cloned()
            .ok_or(UiValidationError::ConflictReviewNotReady)?;
        if let Some(review) = self.review.as_mut() {
            review.precheck = Some(precheck);
        }
        resolution_run
            .prepare(&current_profile, None, true)
            .map_err(|error| {
                if let Some(review) = self.review.as_mut()
                    && let Some(conflicts) = review.conflicts.as_mut()
                {
                    conflicts.confirmed = false;
                    conflicts.error = Some(error.to_string());
                }
                UiValidationError::Resolution(error.to_string())
            })?;
        if let Some(review) = self.review.as_mut()
            && let Some(conflicts) = review.conflicts.as_mut()
        {
            conflicts.confirmed = true;
            conflicts.error = None;
        }
        self.status = "Resolution Run confirmation recorded for this exact reviewed scope; no filesystem mutation has started.".to_owned();
        Ok(())
    }

    pub fn resolution_is_confirmed(&self) -> bool {
        self.review
            .as_ref()
            .and_then(|review| review.conflicts.as_ref())
            .is_some_and(|conflicts| conflicts.confirmed)
    }

    pub fn confirm_review(&mut self) -> Result<(), UiValidationError> {
        if self.review.is_none() {
            return Err(UiValidationError::ReviewNotReady);
        }

        let current_profile = self.validated_profile()?;
        if !self.review_matches_current_configuration(&current_profile) {
            return Err(self.invalidate_stale_review());
        }
        let current_profile = self.profile_for_manual_confirmation(current_profile)?;
        let precheck = match Self::fresh_local_precheck(&current_profile) {
            Ok(result) => result,
            Err(message) => {
                if let Some(review) = self.review.as_mut() {
                    review.precheck = None;
                    review.confirmed = false;
                    review.confirmed_plan = None;
                    review.error = Some(message.clone());
                }
                self.status = format!("Fresh precheck could not complete: {message}");
                return Err(UiValidationError::Core(message));
            }
        };

        if let Some(review) = self.review.as_mut() {
            review.precheck = Some(precheck.clone());
            review.confirmed = false;
            review.confirmed_plan = None;
            review.error = None;
        }
        if !precheck.can_execute() {
            self.status =
                "Fresh precheck found blockers; execution remains unavailable.".to_owned();
            return Err(UiValidationError::PrecheckBlocked);
        }

        let unresolved = self
            .review
            .as_ref()
            .and_then(|review| review.analysis.as_ref())
            .is_some_and(analysis_has_unresolved_items);
        if unresolved {
            self.status =
                "Unresolved or unsupported items remain; execution is unavailable.".to_owned();
            return Err(UiValidationError::UnresolvedItems);
        }

        let stronger_confirmation = self
            .review
            .as_ref()
            .is_some_and(|review| stronger_confirmation_satisfied(review, &precheck));
        if !precheck.is_confirmation_sufficient(stronger_confirmation) {
            self.status = "The high-risk precheck warning requires the exact source path before confirmation.".to_owned();
            return Err(UiValidationError::StrongerConfirmationRequired);
        }

        let confirmation = self
            .review
            .as_ref()
            .and_then(|review| review.analysis.as_ref())
            .ok_or(UiValidationError::ReviewNotReady)
            .and_then(|analysis| {
                if current_profile.options().safe_delete {
                    let deletion_method = current_profile
                        .options()
                        .deletion_method
                        .ok_or(UiValidationError::DeletionMethodRequired)?;
                    analysis
                        .confirm_with_deletion_method(&current_profile, deletion_method)
                        .map_err(|error| UiValidationError::Analysis(error.to_string()))
                } else {
                    analysis
                        .confirm(&current_profile)
                        .map_err(|error| UiValidationError::Analysis(error.to_string()))
                }
            });
        let confirmed_plan = match confirmation {
            Ok(confirmed_plan) => confirmed_plan,
            Err(error) => {
                if let Some(review) = self.review.as_mut() {
                    review.confirmed = false;
                    review.confirmed_plan = None;
                    review.error = Some(error.to_string());
                }
                self.status = format!("Execution Confirmation is no longer valid: {error}");
                return Err(error);
            }
        };

        if let Some(review) = self.review.as_mut() {
            review.confirmed = true;
            review.confirmed_plan = Some(confirmed_plan);
        }
        self.status = "Execution Confirmation recorded for this reviewed scope; no filesystem mutation has started.".to_owned();
        Ok(())
    }

    fn review_matches_current_configuration(&self, current_profile: &SyncProfile) -> bool {
        self.review.as_ref().is_some_and(|review| {
            review.analysis_configuration().matches(
                current_profile,
                self.settings.mode(),
                self.form.profile_authorizations,
                self.form.schedule_enabled,
            )
        })
    }

    fn invalidate_stale_review(&mut self) -> UiValidationError {
        if let Some(review) = self.review.as_mut() {
            review.confirmed = false;
            review.confirmed_plan = None;
            review.error = Some(
                "Fresh Analysis is stale because the profile, mode, authorization, or schedule state changed."
                    .to_owned(),
            );
        }
        self.folder_gate = FolderGate::Unknown;
        self.status = "Execution Confirmation is unavailable until Fresh Analysis is run again for the current configuration.".to_owned();
        UiValidationError::Analysis(
            "Fresh Analysis is stale for the current configuration".to_owned(),
        )
    }

    fn profile_for_manual_confirmation(
        &self,
        profile: SyncProfile,
    ) -> Result<SyncProfile, UiValidationError> {
        if !profile.options().safe_delete {
            return Ok(profile);
        }
        let deletion_method = self
            .manual_deletion_method
            .ok_or(UiValidationError::DeletionMethodRequired)?;
        if deletion_method == DeletionMethod::PermanentRemoval
            && self.settings.mode() != ApplicationMode::Advanced
        {
            return Err(UiValidationError::PermanentRemovalRequiresAdvanced);
        }
        let options = profile
            .options()
            .with_deletion_method(Some(deletion_method));
        Ok(profile.with_options(options))
    }

    fn fresh_local_precheck(profile: &SyncProfile) -> Result<PrecheckResult, String> {
        if profile.peer_a().is_ssh() || profile.peer_b().is_ssh() {
            return Err(format_ssh_precheck_boundary_diagnostic(profile));
        }
        RunPrecheck::check(profile, &LocalPrecheckProbe::default())
            .map_err(|error| format_precheck_error(profile, &error))
    }

    fn store_review_failure(
        &mut self,
        profile: SyncProfile,
        precheck: Option<PrecheckResult>,
        message: String,
    ) {
        self.review = Some(PlanReviewState {
            profile,
            precheck,
            analysis: None,
            application_mode: self.settings.mode(),
            authorizations: self.form.profile_authorizations,
            schedule_enabled: self.form.schedule_enabled,
            conflicts: None,
            error: Some(message),
            stronger_confirmation_path: String::new(),
            confirmed: false,
            confirmed_plan: None,
        });
    }

    fn clear_review(&mut self) {
        self.review = None;
        self.review_details_open = false;
        self.manual_deletion_method = None;
        self.last_manual_run_id = None;
    }

    fn wizard_step_validation(&self, step: ProfileWizardStep) -> Result<(), UiValidationError> {
        match step {
            ProfileWizardStep::SyncMethod => {
                if self.form.name.trim().is_empty() {
                    return Err(UiValidationError::EmptyProfileName);
                }
            }
            ProfileWizardStep::SourceEndpoint => {
                self.form.peer_a.build("Source")?;
            }
            ProfileWizardStep::DestinationEndpoint => {
                self.form.peer_b.build("Destination")?;
            }
            ProfileWizardStep::ReviewAndSave => {
                let profile = self.form.build()?;
                let authorizations = self.validate_clone(&profile)?;
                let schedule = if self.settings.mode() == ApplicationMode::Advanced
                    || self.form.schedule_enabled
                {
                    Some(self.form.build_schedule()?)
                } else {
                    None
                };
                let existing_schedule_enabled = self.form.id.and_then(|id| {
                    self.profiles
                        .iter()
                        .find(|profile| profile.id() == id)
                        .map(PersistedSyncProfile::schedule_enabled)
                });
                if self.settings.mode() != ApplicationMode::Advanced
                    && schedule.as_ref().is_some_and(ScheduleDefinition::enabled)
                    && existing_schedule_enabled != Some(true)
                {
                    return Err(UiValidationError::ScheduleRequiresAdvanced);
                }
                if self.form.schedule_enabled
                    && profile.options().safe_delete
                    && profile.options().deletion_method.is_none()
                {
                    return Err(UiValidationError::DeletionMethodRequired);
                }
                self.validate_profile_for_mode(&profile)?;
                if self.form.schedule_enabled
                    && profile.options().deletion_method == Some(DeletionMethod::PermanentRemoval)
                    && !authorizations.allow_unattended_permanent_removal()
                {
                    return Err(UiValidationError::PermanentRemovalAuthorizationRequired);
                }
            }
        }
        Ok(())
    }

    fn advance_wizard_step(&mut self, step: ProfileWizardStep) -> Result<(), UiValidationError> {
        self.wizard_step_validation(step)?;
        if let Some(next) = step.next() {
            self.wizard_step = Some(next);
            self.clear_review();
        }
        Ok(())
    }

    fn retreat_wizard_step(&mut self, step: ProfileWizardStep) {
        if let Some(previous) = step.previous() {
            self.wizard_step = Some(previous);
            self.clear_review();
        }
    }

    fn select_profile(&mut self, id: SyncProfileId) {
        if let Some(profile) = self.profiles.iter().find(|profile| profile.id() == id) {
            self.form = ProfileForm::from_persisted(profile);
            self.review = None;
            self.manual_deletion_method = None;
            self.reconnect_prompt = None;
            self.destination_creation_required = None;
            self.workspace_tab = WorkspaceTab::Folders;
            self.folder_gate = FolderGate::Checking;
            self.pending_folder_check = true;
            let name = profile.profile().name().to_owned();
            self.show_sync_workspace();
            self.status = format!("Checking folders for {name}. No files are being changed.");
        }
    }

    fn apply_theme(&self, context: &egui::Context) {
        context.set_theme(egui::ThemePreference::Light);
        crate::fonts::install_regular_sans(context);
        context.all_styles_mut(|style| {
            BrandTheme::desktop().apply_to_style(style);
            style.spacing.item_spacing = egui::vec2(10.0, 8.0);
            style.spacing.button_padding = egui::vec2(14.0, 8.0);
            style.spacing.interact_size = egui::vec2(44.0, 36.0);
            style
                .text_styles
                .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
            style.text_styles.insert(
                egui::TextStyle::Button,
                egui::FontId::proportional(TypeRole::Body.size()),
            );
            style.text_styles.insert(
                egui::TextStyle::Body,
                egui::FontId::proportional(TypeRole::Body.size()),
            );
            style.text_styles.insert(
                egui::TextStyle::Small,
                egui::FontId::proportional(TypeRole::Caption.size()),
            );
            style.text_styles.insert(
                egui::TextStyle::Heading,
                egui::FontId::proportional(TypeRole::Title.size()),
            );
        });
    }

    fn draw_sidebar(&mut self, ui: &mut egui::Ui) {
        let palette = ui_palette(ui);
        let pending = self.recovery_review_pending();
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            Self::draw_brand_mark_sized(ui, 34.0);
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new("SyncPlus")
                        .strong()
                        .size(17.0)
                        .color(palette.on_canvas),
                );
                ui.label(
                    egui::RichText::new("SAFETY-FIRST FILE SYNC")
                        .small()
                        .color(palette.on_canvas_muted),
                );
            });
        });
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(14.0);
        let mut opened = None;
        let mut open_recovery = false;
        for item in chrome::sidebar_items(self.chrome_surface()) {
            let icon = match item.surface {
                ChromeSurface::Overview => SidebarIcon::Overview,
                ChromeSurface::Profiles => SidebarIcon::Profiles,
                ChromeSurface::SyncWorkspace => SidebarIcon::SyncWorkspace,
                ChromeSurface::Settings => SidebarIcon::Settings,
                ChromeSurface::Help => SidebarIcon::Help,
            };
            let icon_color = match item.accent {
                ChromeAccent::Primary => palette.on_primary,
                ChromeAccent::Muted => palette.on_canvas_muted,
            };
            let label = item.label.to_owned();
            if sidebar_nav_button(ui, &label, item.selected, icon, icon_color).clicked() {
                opened = Some(item.surface);
            }
        }
        if let Some(notice) = chrome::recovery_review_notice(pending)
            && recovery_review_notice_button(ui, notice).clicked()
        {
            open_recovery = true;
        }
        if let Some(surface) = opened {
            match surface {
                ChromeSurface::Overview => self.show_welcome(),
                ChromeSurface::Profiles => self.show_profiles(),
                ChromeSurface::SyncWorkspace => self.open_sync_workspace(),
                ChromeSurface::Settings => self.show_settings(),
                ChromeSurface::Help => self.show_help(self.help_topic),
            }
        } else if open_recovery {
            self.open_recovery_review();
        }
    }

    fn draw_profiles_page(&mut self, ui: &mut egui::Ui) {
        let mut create_profile = false;
        let mut open_profile = None;
        let palette = ui_palette(ui);
        let profile_entries = self
            .profiles
            .iter()
            .map(|profile| {
                let persisted = profile.profile();
                let source = EndpointForm::from_peer(persisted.peer_a());
                let destination = EndpointForm::from_peer(persisted.peer_b());
                (
                    profile.id(),
                    persisted.name().to_owned(),
                    sync_mode_label(persisted.mode()),
                    endpoint_summary(&source),
                    endpoint_summary(&destination),
                )
            })
            .collect::<Vec<_>>();

        egui::ScrollArea::vertical()
            .id_salt("profiles-content")
            .show(ui, |ui| {
                let content_width = ui.available_width();
                ui.vertical(|ui| {
                        ui.set_width(content_width);
                        ui.add_space(28.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                section_intro(
                                    ui,
                                    "Workspace",
                                    "Profiles",
                                    "Choose a saved Sync Profile, then open it in Sync workspace.",
                                );
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Min),
                                |ui| {
                                    if primary_button(ui, "New Sync Profile").clicked() {
                                        create_profile = true;
                                    }
                                },
                            );
                        });
                        ui.add_space(20.0);

                        if profile_entries.is_empty() {
                            card_frame(ui).show(ui, |ui| {
                                ui.vertical_centered(|ui| {
                                    Self::draw_brand_mark_sized(ui, 54.0);
                                    ui.add_space(10.0);
                                    ui.heading("No Sync Profiles yet");
                                    ui.label(
                                        egui::RichText::new(
                                            "Create a named profile to define its sync method, source, destination, and safety settings.",
                                        )
                                        .color(palette.muted),
                                    );
                                    ui.add_space(14.0);
                                    if primary_button(ui, "Create your first profile").clicked() {
                                        create_profile = true;
                                    }
                                });
                            });
                        } else {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} saved {}",
                                        profile_entries.len(),
                                        if profile_entries.len() == 1 {
                                            "profile"
                                        } else {
                                            "profiles"
                                        }
                                    ))
                                    .small()
                                    .strong()
                                    .color(palette.primary),
                                );
                                ui.label(
                                    egui::RichText::new(
                                        "Select one to open it in Sync workspace.",
                                    )
                                        .small()
                                        .color(palette.muted),
                                );
                            });
                            ui.add_space(8.0);
                            for (id, name, mode, source, destination) in profile_entries {
                                let selected = self.form.id == Some(id);
                                card_frame(ui).show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.horizontal(|ui| {
                                                status_dot(
                                                    ui,
                                                    if selected {
                                                        palette.primary
                                                    } else {
                                                        palette.companion
                                                    },
                                                );
                                                ui.label(
                                                    egui::RichText::new(&name)
                                                        .size(17.0)
                                                        .strong(),
                                                );
                                                if selected {
                                                    status_badge(ui, "Active", true);
                                                }
                                            });
                                            ui.label(
                                                egui::RichText::new(mode)
                                                    .small()
                                                    .color(palette.muted),
                                            );
                                            ui.add_space(8.0);
                                            ui.columns(2, |columns| {
                                                columns[0].vertical(|ui| {
                                                    ui.label(
                                                        egui::RichText::new("SOURCE")
                                                            .small()
                                                            .strong()
                                                            .color(palette.primary),
                                                    );
                                                    ui.label(egui::RichText::new(source).monospace());
                                                });
                                                columns[1].vertical(|ui| {
                                                    ui.label(
                                                        egui::RichText::new("DESTINATION")
                                                            .small()
                                                            .strong()
                                                            .color(palette.companion),
                                                    );
                                                    ui.label(
                                                        egui::RichText::new(destination).monospace(),
                                                    );
                                                });
                                            });
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if primary_button(ui, "Open Sync workspace")
                                                    .clicked()
                                                {
                                                    open_profile = Some(id);
                                                }
                                            },
                                        );
                                    });
                                });
                            }
                        }

                        ui.add_space(16.0);
                        egui::Frame::new()
                            .fill(palette.field)
                            .stroke(egui::Stroke::new(1.0, palette.border_subtle))
                            .corner_radius(egui::CornerRadius::same(12))
                            .inner_margin(egui::Margin::symmetric(16, 13))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    status_dot(ui, palette.primary);
                                    ui.label(egui::RichText::new("Safe by default").strong());
                                    ui.label(
                                        egui::RichText::new(
                                            "Opening a profile loads it in Sync workspace. Every run still requires Fresh Analysis, precheck, and explicit confirmation.",
                                        )
                                        .color(palette.muted),
                                    );
                                });
                            });
                        ui.add_space(20.0);
                    });
            });

        if create_profile {
            self.start_new_profile();
        } else if let Some(id) = open_profile {
            self.select_profile(id);
        }
    }

    fn draw_settings_page(&mut self, ui: &mut egui::Ui) {
        let mut mode_change = None;
        let mut tray_change = None;
        let palette = ui_palette(ui);

        egui::ScrollArea::vertical()
            .id_salt("settings-content")
            .show(ui, |ui| {
                let available_width = ui.available_width();
                let content_width = available_width.min(900.0);
                ui.horizontal(|ui| {
                    ui.add_space(((available_width - content_width) / 2.0).max(0.0));
                    ui.vertical(|ui| {
                        ui.set_width(content_width);
                        ui.add_space(28.0);
                        section_intro(
                            ui,
                            "Preferences",
                            "Settings",
                            "Control how SyncPlus presents the workflow. Safety gates remain enforced in every mode.",
                        );
                        ui.add_space(20.0);

                        card_frame(ui).show(ui, |ui| {
                            ui.heading("Workflow mode");
                            ui.label(
                                egui::RichText::new(
                                    "Simple Mode keeps the safe path visible. Advanced Mode reveals additional reviewed controls; it never bypasses prechecks or confirmation.",
                                )
                                .color(palette.muted),
                            );
                            ui.add_space(12.0);
                            ui.columns(2, |columns| {
                                for (column, mode, title, description) in [
                                    (
                                        0,
                                        ApplicationMode::Simple,
                                        "Simple Mode",
                                        "Recommended for ordinary, non-destructive syncs.",
                                    ),
                                    (
                                        1,
                                        ApplicationMode::Advanced,
                                        "Advanced Mode",
                                        "Shows reviewed options such as scheduling and recovery choices.",
                                    ),
                                ] {
                                    let selected = self.settings.mode() == mode;
                                    let width = columns[column].available_width();
                                    columns[column].vertical(|ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    egui::RichText::new(title)
                                                        .strong()
                                                        .color(if selected {
                                                            palette.text
                                                        } else {
                                                            palette.muted
                                                        }),
                                                )
                                                .fill(if selected {
                                                    palette.primary_soft
                                                } else {
                                                    palette.elevated
                                                })
                                                .stroke(egui::Stroke::new(
                                                    1.0,
                                                    if selected {
                                                        palette.primary
                                                    } else {
                                                        palette.border_subtle
                                                    },
                                                ))
                                                .corner_radius(egui::CornerRadius::same(9))
                                                .min_size(egui::vec2(width, 44.0)),
                                            )
                                            .clicked()
                                        {
                                            mode_change = Some(mode);
                                        }
                                        ui.label(
                                            egui::RichText::new(description)
                                                .small()
                                                .color(palette.muted),
                                        );
                                    });
                                }
                            });
                        });

                        ui.add_space(12.0);
                        card_frame(ui).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.heading("Window behavior");
                            ui.label(
                                egui::RichText::new(
                                    "Choose what the window close control does. The sidebar Exit button always quits SyncPlus.",
                                )
                                .color(palette.muted),
                            );
                            ui.add_space(10.0);
                            let mut hide_to_tray = self.settings.hide_to_tray_on_window_close();
                            if ui
                                .checkbox(
                                    &mut hide_to_tray,
                                    "Hide to system tray when the window is closed",
                                )
                                .changed()
                            {
                                tray_change = Some(hide_to_tray);
                            }
                            ui.label(
                                egui::RichText::new(if hide_to_tray {
                                    "Window close hides SyncPlus and leaves scheduled work running in the background."
                                } else {
                                    "Window close exits SyncPlus when no run is active; an active run still requires a quit decision."
                                })
                                .small()
                                .color(palette.muted),
                            );
                        });

                        ui.add_space(12.0);
                        card_frame(ui).show(ui, |ui| {
                            ui.heading("Safety guarantees");
                            ui.label(
                                egui::RichText::new(
                                    "These protections are deliberately enforced rather than optional toggles. They keep the product predictable when data is unavailable, changed, or ambiguous.",
                                )
                                .color(palette.muted),
                            );
                            ui.add_space(12.0);
                            for (title, description, color) in [
                                (
                                    "Fresh Analysis before every run",
                                    "The current filesystem state is reviewed before a plan can be confirmed.",
                                    palette.primary,
                                ),
                                (
                                    "Explicit confirmation before mutation",
                                    "No copy, overwrite, or removal begins from navigation or a stale plan.",
                                    palette.companion,
                                ),
                                (
                                    "Preserve data when verification is uncertain",
                                    "Failures and unexplained changes stay open for Recovery Review.",
                                    palette.warning,
                                ),
                            ] {
                                inset_frame(ui).show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        status_dot(ui, color);
                                        ui.vertical(|ui| {
                                            ui.label(egui::RichText::new(title).strong());
                                            ui.label(
                                                egui::RichText::new(description)
                                                    .small()
                                                    .color(palette.muted),
                                            );
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| status_badge(ui, "Enforced", true),
                                        );
                                    });
                                });
                            }
                        });
                        ui.add_space(20.0);
                    });
                });
            });

        if let Some(mode) = mode_change {
            self.set_mode(mode);
        }
        if let Some(enabled) = tray_change {
            self.set_hide_to_tray_on_window_close(enabled);
        }
    }

    fn draw_brand_mark_sized(ui: &mut egui::Ui, size: f32) {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
        let painter = ui.painter();
        let palette = ui_palette(ui);
        let radius = (size * 0.22).round().clamp(6.0, 20.0) as u8;
        painter.rect_filled(rect, egui::CornerRadius::same(radius), palette.surface);
        let margin = size * 0.2;
        let left = rect.left() + margin;
        let right = rect.right() - margin;
        let upper = rect.center().y - size * 0.13;
        let lower = rect.center().y + size * 0.13;
        let stroke = (size * 0.055).max(2.0);
        painter.line_segment(
            [
                egui::pos2(left, upper),
                egui::pos2(right - size * 0.045, upper),
            ],
            egui::Stroke::new(stroke, palette.primary),
        );
        painter.line_segment(
            [
                egui::pos2(right - size * 0.045, upper),
                egui::pos2(right - size * 0.155, upper - size * 0.09),
            ],
            egui::Stroke::new(stroke, palette.primary),
        );
        painter.line_segment(
            [
                egui::pos2(right - size * 0.045, upper),
                egui::pos2(right - size * 0.155, upper + size * 0.09),
            ],
            egui::Stroke::new(stroke, palette.primary),
        );
        painter.line_segment(
            [
                egui::pos2(right, lower),
                egui::pos2(left + size * 0.045, lower),
            ],
            egui::Stroke::new(stroke, palette.companion),
        );
        painter.line_segment(
            [
                egui::pos2(left + size * 0.045, lower),
                egui::pos2(left + size * 0.155, lower - size * 0.09),
            ],
            egui::Stroke::new(stroke, palette.companion),
        );
        painter.line_segment(
            [
                egui::pos2(left + size * 0.045, lower),
                egui::pos2(left + size * 0.155, lower + size * 0.09),
            ],
            egui::Stroke::new(stroke, palette.companion),
        );
    }

    fn draw_welcome(&mut self, ui: &mut egui::Ui) {
        let mut open_wizard = false;
        let mut open_sync = false;
        let mut request_sync = false;
        let mut open_recovery = false;
        let has_profile = self.form.id.is_some();
        let pending = self.recovery_review_pending_for_active_profile();
        let overview = if has_profile {
            chrome::populated_overview(
                &self.form.name,
                sync_mode_label(self.form.mode),
                self.last_run_status_for_active_profile(),
                pending,
            )
        } else {
            chrome::empty_overview()
        };
        let source = endpoint_summary(&self.form.peer_a);
        let destination = endpoint_summary(&self.form.peer_b);
        let activity = self.overview_activity();
        egui::ScrollArea::vertical()
            .id_salt("welcome-content")
            .show(ui, |ui| {
                let content_width = ui.available_width();
                ui.vertical(|ui| {
                    ui.set_width(content_width);
                    ui.add_space(28.0);
                    self.draw_fresh_analysis_banner(ui);
                    card_frame(ui).show(ui, |ui| {
                        ui.columns(2, |columns| {
                            columns[0].vertical(|ui| {
                                let palette = ui_palette(ui);
                                egui::Frame::new()
                                    .fill(palette.field)
                                    .stroke(egui::Stroke::new(1.0, palette.border))
                                    .corner_radius(egui::CornerRadius::same(18))
                                    .inner_margin(egui::Margin::symmetric(22, 22))
                                    .show(ui, |ui| {
                                        ui.vertical_centered(|ui| {
                                            Self::draw_brand_mark_sized(ui, 112.0);
                                        });
                                    });
                            });
                            columns[1].vertical(|ui| {
                                section_intro(
                                    ui,
                                    chrome::EMPTY_OVERVIEW_EYEBROW,
                                    chrome::EMPTY_OVERVIEW_TITLE,
                                    chrome::EMPTY_OVERVIEW_KICKER,
                                );
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new(chrome::EMPTY_OVERVIEW_BODY)
                                        .size(TypeRole::Body.size())
                                        .color(ui_palette(ui).muted),
                                );
                                ui.add_space(16.0);
                                if primary_button(ui, chrome::EMPTY_OVERVIEW_PRIMARY).clicked() {
                                    open_wizard = true;
                                }
                            });
                        });
                    });
                    ui.add_space(16.0);
                    draw_overview_activity(ui, activity);
                    ui.add_space(16.0);
                    card_frame(ui).show(ui, |ui| {
                        if has_profile {
                            section_intro(ui, overview.eyebrow, &overview.title, &overview.body);
                            ui.add_space(8.0);
                            active_mode_badge(ui, self.settings.mode());
                            ui.add_space(16.0);
                            draw_endpoint_pair(ui, &source, &destination);
                            ui.add_space(12.0);
                            ui.label(
                                egui::RichText::new(&overview.last_run).color(ui_palette(ui).text),
                            );
                            ui.label(
                                egui::RichText::new(format!(
                                    "Next safe action · {}",
                                    overview.next_safe_action
                                ))
                                .color(ui_palette(ui).muted),
                            );
                            if let Some(notice) = overview.recovery_notice {
                                ui.add_space(10.0);
                                let palette = ui_palette(ui);
                                egui::Frame::new()
                                    .fill(palette.danger_soft)
                                    .stroke(egui::Stroke::new(1.0, palette.danger))
                                    .corner_radius(egui::CornerRadius::same(8))
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(notice)
                                                .strong()
                                                .color(palette.on_danger_soft),
                                        );
                                    });
                            }
                            ui.add_space(16.0);
                            ui.horizontal(|ui| {
                                let sync_enabled = match overview.primary_action {
                                    OverviewAction::Synchronise => self.can_synchronise(),
                                    OverviewAction::CreateProfile
                                    | OverviewAction::OpenRecoveryReview => true,
                                };
                                if primary_button_enabled(
                                    ui,
                                    overview.primary_action.label(),
                                    sync_enabled,
                                )
                                .clicked()
                                {
                                    match overview.primary_action {
                                        OverviewAction::OpenRecoveryReview => {
                                            open_recovery = true
                                        }
                                        OverviewAction::Synchronise
                                        | OverviewAction::CreateProfile => request_sync = true,
                                    }
                                }
                                if secondary_button(ui, "Open Sync workspace").clicked() {
                                    open_sync = true;
                                }
                            });
                        } else {
                            section_intro(
                                ui,
                                "Get started",
                                "Create a Sync Profile",
                                "Choose the folders, review the plan, and confirm before anything changes.",
                            );
                            ui.add_space(16.0);
                            draw_endpoint_pair(ui, "Not selected", "Not selected");
                        }
                    });
                    ui.add_space(20.0);
                });
            });
        if open_wizard {
            self.start_new_profile();
        } else if open_sync {
            self.show_sync_workspace();
        } else if open_recovery {
            self.open_recovery_review();
        } else if request_sync {
            self.show_sync_workspace();
            self.request_synchronise_async(ui.ctx());
        }
    }

    fn draw_wizard_stepper(&self, ui: &mut egui::Ui, current: ProfileWizardStep) {
        let palette = ui_palette(ui);
        ui.columns(4, |columns| {
            for (index, step) in ProfileWizardStep::ALL.into_iter().enumerate() {
                let completed = step.number() < current.number();
                let selected = step == current;
                let color = if selected || completed {
                    palette.primary
                } else {
                    palette.muted
                };
                egui::Frame::new()
                    .fill(if selected || completed {
                        palette.primary_soft
                    } else {
                        palette.elevated
                    })
                    .stroke(egui::Stroke::new(
                        1.0,
                        if selected || completed {
                            palette.primary
                        } else {
                            palette.border
                        },
                    ))
                    .corner_radius(egui::CornerRadius::same(9))
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(&mut columns[index], |ui| {
                        ui.horizontal(|ui| {
                            egui::Frame::new()
                                .fill(if selected || completed {
                                    palette.primary
                                } else {
                                    palette.field
                                })
                                .stroke(egui::Stroke::new(1.0, color))
                                .corner_radius(egui::CornerRadius::same(7))
                                .inner_margin(egui::Margin::symmetric(7, 4))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(step.number().to_string())
                                            .strong()
                                            .color(if selected || completed {
                                                palette.on_primary
                                            } else {
                                                palette.text
                                            }),
                                    );
                                });
                            ui.vertical(|ui| {
                                ui.label(egui::RichText::new(step.title()).strong().color(color));
                                ui.label(
                                    egui::RichText::new(chrome::wizard_step_caption(
                                        selected, completed,
                                    ))
                                    .small()
                                    .color(palette.muted),
                                );
                            });
                        });
                    });
            }
        });
    }

    fn draw_wizard(&mut self, ui: &mut egui::Ui) {
        let step = self.wizard_step.unwrap_or(ProfileWizardStep::SyncMethod);
        let step_ready = self.wizard_step_validation(step).is_ok();
        let form_before_draw = self.form.clone();
        let peer_a_approved_fingerprint = approved_ssh_fingerprint(&self.store, &self.form.peer_a);
        let peer_b_approved_fingerprint = approved_ssh_fingerprint(&self.store, &self.form.peer_b);
        let palette = ui_palette(ui);
        let mut cancel = false;
        let mut previous = false;
        let mut next = false;
        let mut save = false;
        let mut profile_saved = false;
        egui::ScrollArea::vertical()
            .id_salt("profile-wizard")
            .show(ui, |ui| {
                let available_width = ui.available_width();
                let content_width = available_width.min(1040.0);
                ui.horizontal(|ui| {
                    ui.add_space(((available_width - content_width) / 2.0).max(0.0));
                    ui.vertical(|ui| {
                        ui.set_width(content_width);
                        ui.add_space(24.0);
                        card_frame(ui).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    section_intro(
                                        ui,
                                        "New profile",
                                        "Create a Sync Profile",
                                        "Set up the safe path once, then fine-tune it from the Sync workspace.",
                                    );
                                });
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                    if secondary_button(ui, "Cancel").clicked() {
                                        cancel = true;
                                    }
                                });
                            });
                            ui.add_space(8.0);
                            ui.label(egui::RichText::new("Saving only stores the profile; it never starts a Sync Run.").color(palette.muted));
                        });
                        egui::Frame::new()
                            .fill(palette.surface)
                            .stroke(egui::Stroke::new(1.0, palette.border_subtle))
                            .corner_radius(egui::CornerRadius::same(12))
                            .inner_margin(egui::Margin::symmetric(12, 10))
                            .outer_margin(egui::Margin::symmetric(0, 6))
                            .show(ui, |ui| self.draw_wizard_stepper(ui, step));
                        card_frame(ui).show(ui, |ui| match step {
                            ProfileWizardStep::SyncMethod => {
                                section_intro(
                                    ui,
                                    "Step 1 · Sync method",
                                    "Choose the sync type",
                                    "Start with the safe default, then name the profile so its future runs are easy to identify.",
                                );
                                ui.add_space(14.0);
                                ui.label(egui::RichText::new("Profile name").strong());
                                ui.label(egui::RichText::new("A short name such as “Home archive” or “Work files”.").small().color(palette.muted));
                                ui.add_space(6.0);
                                add_singleline(ui, &mut self.form.name, ui.available_width());
                                ui.add_space(18.0);
                                ui.label(egui::RichText::new("Sync method").strong());
                                ui.label(egui::RichText::new("Choose the direction model for this profile.").small().color(palette.muted));
                                ui.add_space(6.0);
                                egui::ComboBox::from_id_salt("wizard-sync-method")
                                    .selected_text(sync_mode_label(self.form.mode))
                                    .width(ui.available_width())
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut self.form.mode,
                                            SyncMode::OneWay,
                                            "One-Way Sync (recommended)",
                                        );
                                        ui.selectable_value(
                                            &mut self.form.mode,
                                            SyncMode::Mirror,
                                            "Mirror Sync (review required)",
                                        );
                                    });
                                ui.add_space(16.0);
                                ui.label(egui::RichText::new(match self.form.mode {
                                    SyncMode::OneWay => "One-Way Sync copies from the authoritative source endpoint to the other endpoint.",
                                    SyncMode::Mirror => "Mirror Sync keeps both endpoints populated and requires explicit conflict review.",
                                }).color(palette.muted));
                                if self.form.mode == SyncMode::OneWay {
                                    ui.add_space(8.0);
                                    egui::Frame::new()
                                        .fill(palette.field)
                                        .stroke(egui::Stroke::new(1.0, palette.border_subtle))
                                        .corner_radius(egui::CornerRadius::same(10))
                                        .inner_margin(egui::Margin::symmetric(12, 10))
                                        .show(ui, |ui| {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.label(egui::RichText::new("Authoritative source").strong());
                                                ui.radio_value(&mut self.form.source, OneWaySource::PeerA, "Source endpoint");
                                                ui.radio_value(&mut self.form.source, OneWaySource::PeerB, "Destination endpoint");
                                            });
                                        });
                                }
                            }
                            ProfileWizardStep::SourceEndpoint => {
                                section_intro(
                                    ui,
                                    "Step 2 · Source",
                                    "Select the source folder for this sync",
                                    "Choose the folder whose contents should be copied. The selected path is kept as a validated endpoint, not a shell command.",
                                );
                                ui.add_space(12.0);
                                if draw_endpoint(
                                    ui,
                                    "Source endpoint",
                                    &mut self.form.peer_a,
                                    self.settings.mode(),
                                    peer_a_approved_fingerprint.as_deref(),
                                ) {
                                    self.pending_folder_pick =
                                        Some(PendingFolderPick::source(false));
                                }
                                inset_frame(ui).show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        status_dot(ui, palette.companion);
                                        ui.label(egui::RichText::new("Next").strong());
                                    });
                                    ui.label(egui::RichText::new("When the source folder is selected, continue to choose the destination folder.").color(palette.muted));
                                });
                            }
                            ProfileWizardStep::DestinationEndpoint => {
                                section_intro(
                                    ui,
                                    "Step 3 · Destination",
                                    "Select the destination folder for this sync",
                                    "Choose where the selected source should be synchronized. SyncPlus verifies the destination before any Safe Delete or overwrite action can proceed.",
                                );
                                ui.add_space(12.0);
                                inset_frame(ui).show(ui, |ui| {
                                    ui.label(egui::RichText::new("Source selected").strong());
                                    ui.label(egui::RichText::new(endpoint_summary(&self.form.peer_a)).monospace().color(palette.muted));
                                });
                                if draw_endpoint(
                                    ui,
                                    "Destination endpoint",
                                    &mut self.form.peer_b,
                                    self.settings.mode(),
                                    peer_b_approved_fingerprint.as_deref(),
                                ) {
                                    self.pending_folder_pick =
                                        Some(PendingFolderPick::destination(false));
                                }
                            }
                            ProfileWizardStep::ReviewAndSave => {
                                section_intro(
                                    ui,
                                    "Step 4 · Review",
                                    "Review your Sync Profile",
                                    "Check the summary, then save. Additional options remain available from the Sync workspace.",
                                );
                                ui.add_space(12.0);
                                ui.columns(2, |columns| {
                                    columns[0].vertical(|ui| {
                                        inset_frame(ui).show(ui, |ui| {
                                            ui.label(egui::RichText::new("Profile summary").strong());
                                            ui.add_space(8.0);
                                            ui.label(format!("Name: {}", if self.form.name.trim().is_empty() { "Not entered" } else { self.form.name.trim() }));
                                            ui.label(format!("Sync type: {}", sync_mode_label(self.form.mode)));
                                            if self.form.mode == SyncMode::OneWay {
                                                ui.label(format!("Authoritative source: {}", match self.form.source {
                                                    OneWaySource::PeerA => "Source endpoint",
                                                    OneWaySource::PeerB => "Destination endpoint",
                                                }));
                                            }
                                            ui.label(format!("Source: {}", endpoint_summary(&self.form.peer_a)));
                                            ui.label(format!("Destination: {}", endpoint_summary(&self.form.peer_b)));
                                        });
                                    });
                                    columns[1].vertical(|ui| {
                                        inset_frame(ui).show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                status_dot(ui, palette.primary);
                                                ui.label(egui::RichText::new("What happens next").strong());
                                            });
                                            ui.add_space(8.0);
                                            ui.label(egui::RichText::new("After saving, the Sync workspace opens with this profile populated. Choose any additional options there, then press Synchronise to begin the required review flow.").color(palette.muted));
                                            ui.add_space(8.0);
                                            ui.label(egui::RichText::new("Synchronise will not change files until Fresh Analysis, Run Precheck, and explicit Execution Confirmation are complete.").color(palette.muted));
                                        });
                                    });
                                });
                            }
                        });
                        if step == ProfileWizardStep::SyncMethod {
                            full_width_inset_frame(ui, |ui| {
                                let one_way = self.form.mode == SyncMode::OneWay;
                                ui.horizontal_wrapped(|ui| {
                                    status_dot(ui, if one_way { palette.primary } else { palette.warning });
                                    ui.label(egui::RichText::new(if one_way {
                                        "Simple default:"
                                    } else {
                                        "Review required:"
                                    }).strong());
                                    ui.label(egui::RichText::new(match self.form.mode {
                                        SyncMode::OneWay => "One-Way Sync copies from one authoritative folder to the other endpoint.",
                                        SyncMode::Mirror => "Mirror Sync keeps both endpoints in view and requires Conflict Review.",
                                    }).color(palette.muted));
                                });
                                ui.add_space(2.0);
                                ui.horizontal_wrapped(|ui| {
                                    status_dot(ui, palette.primary);
                                    ui.label(egui::RichText::new("No changes yet:").strong());
                                    ui.label(egui::RichText::new("SyncPlus will first run Fresh Analysis and a precheck. You confirm the exact reviewed work immediately before mutation.").color(palette.muted));
                                });
                            });
                        }
                        egui::Frame::new()
                            .fill(palette.surface)
                            .stroke(egui::Stroke::new(1.0, palette.border_subtle))
                            .corner_radius(egui::CornerRadius::same(12))
                            .inner_margin(egui::Margin::symmetric(14, 10))
                            .outer_margin(egui::Margin::symmetric(0, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(format!("Step {} of 4", step.number())).color(palette.muted));
                                    if !step_ready {
                                        ui.label(
                                            egui::RichText::new("Complete the required fields to continue.")
                                                .small()
                                                .color(palette.warning),
                                        );
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if step.next().is_some() {
                                            let next_label = match step {
                                                ProfileWizardStep::SyncMethod => "Next: choose source folder",
                                                ProfileWizardStep::SourceEndpoint => "Next: choose destination folder",
                                                ProfileWizardStep::DestinationEndpoint => "Next: review and save",
                                                ProfileWizardStep::ReviewAndSave => unreachable!(),
                                            };
                                            if primary_button_enabled(ui, next_label, step_ready).clicked() {
                                                next = true;
                                            }
                                        } else if primary_button_enabled(
                                            ui,
                                            "Save profile & open Sync workspace",
                                            step_ready,
                                        )
                                        .clicked()
                                        {
                                            save = true;
                                        }
                                        if step.previous().is_some() && secondary_button(ui, "Back").clicked() {
                                            previous = true;
                                        }
                                    });
                                });
                            });
                        ui.add_space(20.0);
                    });
                });
            });
        if cancel {
            self.show_welcome();
        } else if next {
            if let Err(error) = self.advance_wizard_step(step) {
                self.status = format_form_validation_diagnostic(&self.form, &error);
            }
        } else if save {
            match self.save_profile() {
                Ok(_) => {
                    profile_saved = true;
                    self.show_sync_workspace();
                    self.status = "Profile saved. Run Fresh Analysis to review the intended work before confirmation.".to_owned();
                }
                Err(error) => {
                    self.status = format_form_validation_diagnostic(&self.form, &error);
                }
            }
        } else if previous {
            self.retreat_wizard_step(step);
        }
        if !profile_saved && self.form != form_before_draw {
            self.clear_review();
            self.status = "Profile changed. Complete the wizard, then run Fresh Analysis before confirmation.".to_owned();
        }
    }

    fn draw_profile_form(&mut self, ui: &mut egui::Ui) {
        let form_before_draw = self.form.clone();
        let mut request_validate = false;
        let mut request_save = false;
        let mut request_analyze = false;
        let mut request_retry = false;
        let mut profile_to_select = None;
        let form_is_dirty = self.profile_form_is_dirty();
        let profile_options = self
            .profiles
            .iter()
            .map(|profile| (profile.id(), profile.profile().name().to_owned()))
            .collect::<Vec<_>>();
        let selected_profile_name = self
            .form
            .id
            .and_then(|id| {
                profile_options
                    .iter()
                    .find(|(profile_id, _)| *profile_id == id)
                    .map(|(_, name)| name.as_str())
            })
            .unwrap_or("Unsaved profile draft");
        let review_blocked = self
            .review
            .as_ref()
            .is_some_and(PlanReviewState::is_blocked);
        let palette = ui_palette(ui);
        if self.workspace_tab == WorkspaceTab::Review {
            return;
        }
        card_frame(ui).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Sync workspace").size(16.0).strong());
                ui.add_space(12.0);
                ui.label(egui::RichText::new("Profile").color(palette.muted));
                egui::ComboBox::from_id_salt("workspace-profile-selector")
                    .selected_text(selected_profile_name)
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        for (id, name) in &profile_options {
                            ui.selectable_value(&mut profile_to_select, Some(*id), name);
                        }
                    });
                if form_is_dirty {
                    ui.label(
                        egui::RichText::new("Unsaved")
                            .small()
                            .color(palette.warning),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_button_enabled(
                        ui,
                        if self.folder_gate.check_folders_enabled() {
                            "Check folders"
                        } else if self.review.is_some() {
                            "Run dry run again"
                        } else {
                            "Dry run · Analyze"
                        },
                        if self.folder_gate.check_folders_enabled() {
                            self.active_analysis.is_none()
                        } else {
                            self.can_dry_run()
                        },
                    )
                    .clicked()
                    {
                        request_analyze = true;
                    }
                    if primary_button_enabled(ui, "Save profile", form_is_dirty).clicked() {
                        request_save = true;
                    }
                    if secondary_button(ui, "Validate profile").clicked() {
                        request_validate = true;
                    }
                });
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(&self.status)
                    .small()
                    .color(if review_blocked {
                        palette.danger
                    } else {
                        palette.muted
                    }),
            );
        });
        ui.add_space(10.0);
        let tab_changed = workspace::draw_tab_bar(ui, &mut self.workspace_tab, palette);
        if tab_changed && self.workspace_tab == WorkspaceTab::Review {
            self.refresh_review_on_entry(ui.ctx());
        }
        ui.add_space(8.0);
        match self.workspace_tab {
            WorkspaceTab::Folders => {
                if let Some(source_id) = self.form.clone_source {
                    let clone_authorization_choice_before = self.form.clone_authorization_choice;
                    card_frame(ui).show(ui, |ui| {
                section_intro(
                    ui,
                    "Clone review",
                    "Clone Profile safeguards",
                    "Review the copied endpoints and authorization choices before saving this separate profile.",
                );
                draw_contextual_help_link(
                    ui,
                    "Clone safeguards",
                    help_topic_for_surface(HelpSurface::Clone),
                    &mut self.help_topic,
                );
                ui.label(format!(
                    "This is an editable copy of Sync Profile {source_id:?}. Both endpoint forms below are pre-filled for review. Change at least one endpoint before saving."
                ));
                ui.label("Saving this clone changes future Sync Runs only; an active run continues using its frozen Profile Snapshot.");
                ui.label("Saved passwords, passphrases, and keyring references were cleared from the clone. Configure authentication intentionally through the approved SSH/keyring controls.");
                let source_authorizations = self.form.clone_source_authorizations;
                if source_authorizations.allow_unattended_destructive()
                    || source_authorizations.allow_unattended_permanent_removal()
                {
                    ui.label("Authorization warning: this clone does not silently inherit unattended destructive authorization.");
                    ui.radio_value(
                        &mut self.form.clone_authorization_choice,
                        CloneAuthorizationChoice::Reset,
                        "Reset unattended destructive authorization (recommended)",
                    );
                    if source_authorizations.allow_unattended_destructive()
                        && self.settings.mode() == ApplicationMode::Advanced
                    {
                            ui.radio_value(
                                &mut self.form.clone_authorization_choice,
                                CloneAuthorizationChoice::CopyUnattendedDestructive,
                                "Copy unattended destructive authorization (Advanced only)",
                            );
                    }
                    if source_authorizations.allow_unattended_permanent_removal() {
                        ui.label("Permanent Removal authorization is never copied by cloning. It requires separate Advanced Mode authorization.");
                    }
                    ui.checkbox(
                        &mut self.form.clone_authorization_confirmed,
                        "I understand and confirm this clone's explicit authorization choice.",
                    );
                }
            });
                    if self.form.clone_authorization_choice != clone_authorization_choice_before {
                        self.form.clone_authorization_confirmed = false;
                        self.form.profile_authorizations = AuthorizationSnapshot::new(
                            self.form.clone_authorization_choice
                                == CloneAuthorizationChoice::CopyUnattendedDestructive
                                && self
                                    .form
                                    .clone_source_authorizations
                                    .allow_unattended_destructive(),
                            self.form
                                .profile_authorizations
                                .allow_unattended_permanent_removal(),
                        );
                    }
                }
                ui.add_space(4.0);
                ui.columns(2, |columns| {
                    if draw_method_card(
                        &mut columns[0],
                        self.form.mode == SyncMode::OneWay,
                        workspace::ONE_WAY_TITLE,
                        workspace::ONE_WAY_CAPTION,
                    ) {
                        self.form.mode = SyncMode::OneWay;
                    }
                    if draw_method_card(
                        &mut columns[1],
                        self.form.mode == SyncMode::Mirror,
                        workspace::MIRROR_TITLE,
                        workspace::MIRROR_CAPTION,
                    ) {
                        self.form.mode = SyncMode::Mirror;
                    }
                });
                ui.add_space(10.0);
                card_frame(ui).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Task name").strong());
                        ui.add_sized(
                            egui::vec2(ui.available_width(), theme::FIELD_HEIGHT),
                            singleline_edit(&mut self.form.name).hint_text("Documents backup"),
                        );
                    });
                    ui.add_space(10.0);
                    let retry_enabled = self.active_analysis.is_none();
                    let source_error = self.reconnect_prompt.as_ref().and_then(|prompt| {
                        prompt.inline_message_for_path(&self.form.peer_a.local_path)
                    });
                    let destination_error = self.reconnect_prompt.as_ref().and_then(|prompt| {
                        prompt.inline_message_for_path(&self.form.peer_b.local_path)
                    });
                    let destination_creation_error = self
                        .destination_creation_required
                        .as_ref()
                        .filter(|path| {
                            **path
                                == self
                                    .form
                                    .build()
                                    .ok()
                                    .map(|profile| profile.effective_destination_root())
                                    .unwrap_or_else(|| PathBuf::from(&self.form.peer_b.local_path))
                        })
                        .map(|path| {
                            format!(
                                "This exact destination folder does not exist yet: {}",
                                path.display()
                            )
                        });
                    let mut source_action = FolderPickerAction::None;
                    let mut destination_action = FolderPickerAction::None;
                    ui.columns(2, |columns| {
                        source_action = draw_simple_folder_picker(
                            &mut columns[0],
                            "Source folder",
                            &mut self.form.peer_a,
                            source_error,
                            retry_enabled,
                            false,
                            self.settings.mode(),
                        );
                        destination_action = draw_simple_folder_picker(
                            &mut columns[1],
                            "Destination folder",
                            &mut self.form.peer_b,
                            destination_creation_error.as_deref().or(destination_error),
                            retry_enabled,
                            destination_creation_error.is_some(),
                            self.settings.mode(),
                        );
                    });
                    match source_action {
                        FolderPickerAction::Browse => {
                            self.pending_folder_pick = Some(PendingFolderPick::source(true));
                        }
                        FolderPickerAction::Retry => request_retry = true,
                        FolderPickerAction::CreateDestination => {
                            unreachable!("source folder picker cannot create a destination folder")
                        }
                        FolderPickerAction::None => {}
                    }
                    match destination_action {
                        FolderPickerAction::Browse => {
                            self.pending_folder_pick = Some(PendingFolderPick::destination(true));
                        }
                        FolderPickerAction::Retry => request_retry = true,
                        FolderPickerAction::CreateDestination => {
                            if let Err(error) = self.create_destination_folder() {
                                self.status = error;
                            } else if let Err(error) = self.start_folder_check(ui.ctx()) {
                                self.status = format_form_validation_diagnostic(&self.form, &error);
                            }
                        }
                        FolderPickerAction::None => {}
                    }
                    if self.form.mode == SyncMode::OneWay {
                        ui.add_space(8.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new("Authoritative source").strong());
                            ui.radio_value(
                                &mut self.form.source,
                                OneWaySource::PeerA,
                                "Source folder",
                            );
                            ui.radio_value(
                                &mut self.form.source,
                                OneWaySource::PeerB,
                                "Destination folder",
                            );
                        });
                    }
                });
            }
            WorkspaceTab::Options => {
                options_section(ui, "Exclusions", |ui| {
                    ui.label(
                        egui::RichText::new(
                            "One list, one pattern per line. File patterns such as *.tmp and folder patterns such as node_modules/ both belong here. Excluded items are not copied and not deleted.",
                        )
                        .color(palette.muted),
                    );
                    ui.add_space(8.0);
                    ui.add(
                        egui::TextEdit::multiline(&mut self.form.exclusions)
                            .desired_rows(6)
                            .hint_text("*.tmp\n*.exe\nnode_modules/\n.cache/"),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("Add a common pattern")
                            .small()
                            .color(palette.muted),
                    );
                    ui.horizontal_wrapped(|ui| {
                        for (pattern, caption) in workspace::COMMON_PATTERNS {
                            if compact_button(ui, pattern).on_hover_text(caption).clicked() {
                                workspace::append_pattern(&mut self.form.exclusions, pattern);
                            }
                        }
                    });
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(
                            "Hidden files are included unless you add a pattern such as .cache/ or .git/.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                    ui.label(
                        egui::RichText::new(
                            "Symbolic links are preserved as links and are not followed into their targets.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                });
                options_section(ui, "Safe Delete", |ui| {
                    ui.label(
                        egui::RichText::new(
                            "When enabled, each source item is removed only after independent verification. Recoverable Trash is used where supported; uncertainty always preserves the source.",
                        )
                        .color(palette.muted),
                    );
                    ui.label(
                        egui::RichText::new(
                            "If Trash is unavailable, the action stops; SyncPlus never falls back to Permanent Removal.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                    ui.add_space(8.0);
                    let safe_delete_available = self.form.mode == SyncMode::OneWay;
                    if safe_delete_available {
                        option_toggle(
                            ui,
                            &mut self.form.safe_delete,
                            "Enable Safe Delete for verified source removals",
                            OptionToggleTone::Recoverable,
                        );
                    } else {
                        ui.add_enabled_ui(false, |ui| {
                            option_toggle(
                                ui,
                                &mut self.form.safe_delete,
                                "Enable Safe Delete for verified source removals",
                                OptionToggleTone::Recoverable,
                            );
                        });
                        ui.label(
                            egui::RichText::new(
                                "Safe Delete applies only to One-Way Sync. Mirror Sync keeps both peers populated.",
                            )
                            .small()
                            .color(palette.muted),
                        );
                    }
                    if safe_delete_available && !self.form.safe_delete {
                        self.form.deletion_method = None;
                    } else if safe_delete_available {
                        if self.settings.mode() == ApplicationMode::Advanced {
                            ui.label("Deletion method:");
                            ui.radio_value(
                                &mut self.form.deletion_method,
                                Some(DeletionMethod::Trash),
                                "Move verified removals to Trash",
                            );
                            ui.radio_value(
                                &mut self.form.deletion_method,
                                Some(DeletionMethod::PermanentRemoval),
                                "Permanent Removal (irreversible; separate authorization)",
                            );
                        } else if self.form.deletion_method
                            == Some(DeletionMethod::PermanentRemoval)
                        {
                            ui.label(
                                "This profile contains an Advanced Mode setting. Switch to Advanced Mode to review or change it before continuing.",
                            );
                        } else {
                            ui.radio_value(
                                &mut self.form.deletion_method,
                                Some(DeletionMethod::Trash),
                                "Move verified removals to Trash",
                            );
                            if self.form.deletion_method.is_none() {
                                ui.label(
                                    egui::RichText::new(
                                        "Select the recoverable Trash method before enabling a schedule. Manual runs ask again at Execution Confirmation.",
                                    )
                                    .small()
                                    .color(palette.warning),
                                );
                            }
                        }
                    }
                });
                if self.settings.mode() == ApplicationMode::Advanced {
                    options_section(ui, "Advanced Safety", |ui| {
                        ui.label(
                    egui::RichText::new(
                        "Named options only. Fresh Analysis, verification, and Execution Confirmation still apply.",
                    )
                    .color(palette.muted),
                );
                        ui.add_space(8.0);
                        option_toggle(
                            ui,
                            &mut self.form.destination_cleanup,
                            "Destination Cleanup",
                            OptionToggleTone::Recoverable,
                        );
                        ui.label(
                        egui::RichText::new(
                            "Destination Cleanup removes destination items that are absent from the current source inventory. It is Advanced Mode only and remains subject to Fresh Analysis, verification, and reconciliation.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                        ui.separator();
                        ui.label("Unattended authorization (explicit and profile-specific)");
                        let destructive_actions_enabled =
                            self.form.safe_delete || self.form.destination_cleanup;
                        if self.form.clone_source.is_none() && destructive_actions_enabled {
                            let mut allow_destructive = self
                                .form
                                .profile_authorizations
                                .allow_unattended_destructive();
                            option_toggle(
                                ui,
                                &mut allow_destructive,
                                "Authorize unattended Safe Delete or Destination Cleanup",
                                OptionToggleTone::Recoverable,
                            );
                            self.form.profile_authorizations = AuthorizationSnapshot::new(
                                allow_destructive,
                                self.form
                                    .profile_authorizations
                                    .allow_unattended_permanent_removal(),
                            );
                        } else if !destructive_actions_enabled {
                            self.form.profile_authorizations = AuthorizationSnapshot::new(
                                false,
                                self.form
                                    .profile_authorizations
                                    .allow_unattended_permanent_removal(),
                            );
                            ui.label("Enable Safe Delete or Destination Cleanup before authorizing unattended destructive actions.");
                        } else {
                            ui.label(if self
                            .form
                            .profile_authorizations
                            .allow_unattended_destructive()
                        {
                            "This clone explicitly authorizes unattended destructive actions."
                        } else {
                            "This clone does not authorize unattended destructive actions."
                        });
                        }
                        if self.form.deletion_method == Some(DeletionMethod::PermanentRemoval) {
                            let mut allow_permanent = self
                                .form
                                .profile_authorizations
                                .allow_unattended_permanent_removal();
                            option_toggle(
                                ui,
                                &mut allow_permanent,
                                "Authorize unattended Permanent Removal (irreversible; Advanced only)",
                                OptionToggleTone::Irreversible,
                            );
                            self.form.profile_authorizations = AuthorizationSnapshot::new(
                                self.form
                                    .profile_authorizations
                                    .allow_unattended_destructive(),
                                allow_permanent,
                            );
                            ui.label("Permanent Removal requires this separate authorization for unattended scheduled runs.");
                            ui.label(
                            egui::RichText::new(
                                "Permanent Removal is irreversible. It is never used as a fallback when Trash is unavailable.",
                            )
                            .small()
                            .color(palette.warning),
                        );
                        } else {
                            if self
                                .form
                                .profile_authorizations
                                .allow_unattended_permanent_removal()
                            {
                                self.form.profile_authorizations = AuthorizationSnapshot::new(
                                    self.form
                                        .profile_authorizations
                                        .allow_unattended_destructive(),
                                    false,
                                );
                            }
                            ui.label("Unattended Permanent Removal remains disabled unless Permanent Removal is selected.");
                        }
                    });
                    options_section(ui, "Comparison & Metadata", |ui| {
                        ui.label(egui::RichText::new("Mirror Equality").size(15.0).strong());
                        ui.label(
                        egui::RichText::new(
                            "For Mirror Sync, items are the same when their content and item type match. The metadata choices below add the selected permissions, timestamps, ownership, ACL, or extended-attribute checks to that comparison.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                        ui.label(
                            egui::RichText::new("Metadata preservation (validated named options)")
                                .strong(),
                        );
                        ui.label(
                        egui::RichText::new(
                            "These options are checked at both endpoints. If a selected capability cannot be preserved and verified, precheck blocks the run; it never counts unsupported metadata as success.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                        ui.label(
                        egui::RichText::new(
                            "Executable permissions and timestamps are included in Mirror Equality only when selected. Specialist metadata must be supported and verified before it can contribute to equality.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                        option_toggle(
                            ui,
                            &mut self.form.executable_permissions,
                            "Preserve and verify executable permissions",
                            OptionToggleTone::Standard,
                        );
                        ui.label(
                        egui::RichText::new(
                            "Executable permissions preserves the file's execute bits where the endpoint supports them.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                        option_toggle(
                            ui,
                            &mut self.form.timestamps,
                            "Preserve and verify timestamps",
                            OptionToggleTone::Standard,
                        );
                        ui.label(
                        egui::RichText::new(
                            "Timestamps preserves and compares modification times; filesystem timestamp precision may limit equality.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                        option_toggle(
                            ui,
                            &mut self.form.ownership,
                            "Preserve and verify ownership",
                            OptionToggleTone::Standard,
                        );
                        ui.label(
                        egui::RichText::new(
                            "Ownership preserves owner and group where the endpoint permits it; unsupported or unverified ownership blocks the run.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                        option_toggle(
                            ui,
                            &mut self.form.access_control_lists,
                            "Preserve and verify access-control lists",
                            OptionToggleTone::Standard,
                        );
                        ui.label(
                        egui::RichText::new(
                            "Access-control lists preserves ACL entries where supported; both endpoints must report verified ACL capability.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                        option_toggle(
                            ui,
                            &mut self.form.extended_attributes,
                            "Preserve and verify extended attributes",
                            OptionToggleTone::Standard,
                        );
                        ui.label(
                        egui::RichText::new(
                            "Extended attributes preserves xattrs where supported; inability to verify them keeps the run unresolved.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                    });
                    options_section(ui, "Transfer Resilience", |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Partial transfer");
                            ui.radio_value(
                                &mut self.form.partial_transfer_policy,
                                PartialTransferPolicy::Cleanup,
                                "Clean up failed partial files",
                            );
                            ui.radio_value(
                                &mut self.form.partial_transfer_policy,
                                PartialTransferPolicy::KeepPartialForResume,
                                "Keep for reviewed resume",
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.label("Retry attempts");
                            ui.add(
                                singleline_edit(&mut self.form.retry_attempts).desired_width(55.0),
                            );
                            ui.label("Initial delay (ms)");
                            ui.add(
                                singleline_edit(&mut self.form.retry_delay_millis)
                                    .desired_width(75.0),
                            );
                        });
                        ui.label(
                        egui::RichText::new(
                            "Choose 1–10 attempts and an initial delay from 0 to 3,600,000 ms. Only typed transient transfer or connection failures are retried; delays increase between attempts, completed actions are not replayed, and verification or recovery failures are never retried as transport failures.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                        ui.horizontal(|ui| {
                            ui.label("Bandwidth limit (KiB/s)");
                            ui.add(
                                singleline_edit(&mut self.form.bandwidth_limit_kib_per_second)
                                    .desired_width(100.0)
                                    .hint_text("unlimited"),
                            );
                        });
                        ui.label(
                        egui::RichText::new(
                            "Leave this empty for unlimited transfer speed. The value is validated and applied as a named rsync bandwidth option.",
                        )
                        .small()
                        .color(palette.muted),
                    );
                    });
                    options_section(ui, "Scheduling & Automation", |ui| {
                        ui.label(
                            egui::RichText::new("Background Scheduler (Advanced Mode only)")
                                .strong(),
                        );
                        option_toggle(
                            ui,
                            &mut self.form.schedule_enabled,
                            "Enable recurring Unattended Run for this Sync Profile",
                            OptionToggleTone::Standard,
                        );
                        ui.horizontal(|ui| {
                            ui.label("Every (minutes)");
                            ui.add(
                                singleline_edit(&mut self.form.schedule_interval_minutes)
                                    .desired_width(70.0),
                            );
                            ui.label("Timezone");
                            ui.add(
                                singleline_edit(&mut self.form.schedule_timezone)
                                    .desired_width(150.0),
                            );
                        });
                        ui.label("Scheduled launches run as this OS user through the same safety workflow; no root service or hidden credential prompt is used.");
                        ui.label("The next run is persisted by the Background Scheduler. Editing or disabling this schedule never changes an active Run's frozen Profile Snapshot.");
                    });
                    options_section(ui, "Transport & Diagnostics", |ui| {
                        ui.label("Transport is selected through the typed Local or SSH endpoint fields. Command editing is not available.");
                        ui.label("These options remain subject to Fresh Analysis, verification, and explicit Execution Confirmation.");
                    });
                } else {
                    options_section(ui, "Simple Mode", |ui| {
                        ui.label(
                            egui::RichText::new(
                                "Destination Cleanup, schedules, and unattended authorization stay in Advanced Mode. Safe Delete above uses recoverable Trash and remains off until you enable it.",
                            )
                            .color(palette.muted),
                        );
                        if self.form.schedule_enabled {
                            ui.label(
                                egui::RichText::new(
                                    "This profile has a scheduled run enabled. Switch to Advanced Mode to review or change it; leaving Simple Mode does not disable scheduled work.",
                                )
                                .color(palette.warning),
                            );
                        }
                    });
                }
            }
            WorkspaceTab::Review => {}
            WorkspaceTab::Report => {
                self.draw_run_reports(ui);
            }
        }
        if self.form != form_before_draw {
            self.clear_review();
            self.destination_creation_required = None;
            if self.form.peer_a.local_path != form_before_draw.peer_a.local_path
                || self.form.peer_b.local_path != form_before_draw.peer_b.local_path
                || self.form.peer_a.kind != form_before_draw.peer_a.kind
                || self.form.peer_b.kind != form_before_draw.peer_b.kind
            {
                self.folder_gate = FolderGate::Unknown;
            }
            self.status =
                "Profile changed. Fresh Analysis and confirmation are required again.".to_owned();
        }
        if let Some(id) = profile_to_select {
            self.select_profile(id);
        }
        if request_validate && let Err(error) = self.validate_profile() {
            self.status = format_form_validation_diagnostic(&self.form, &error);
        }
        if request_save && let Err(error) = self.save_profile() {
            self.status = format_form_validation_diagnostic(&self.form, &error);
        }
        if request_analyze && let Err(error) = self.request_workspace_analysis(ui.ctx()) {
            self.status = format_form_validation_diagnostic(&self.form, &error);
        }
        if request_retry && let Err(error) = self.start_folder_check(ui.ctx()) {
            self.status = format_form_validation_diagnostic(&self.form, &error);
        }
    }

    fn draw_activity_dialog(&self, ui: &mut egui::Ui) {
        let palette = ui_palette(ui);
        if let Some(active) = self.active_analysis.as_ref() {
            if active.kind == AnalysisKind::FolderCheck {
                return;
            }
            let seconds = active.started.elapsed().as_secs();
            let clock = workspace::format_clock(seconds);
            egui::Frame::new()
                .fill(palette.surface)
                .stroke(egui::Stroke::new(1.0, palette.primary))
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(12, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(active.kind.heading())
                                .strong()
                                .color(palette.primary),
                        );
                        ui.label(egui::RichText::new("·").color(palette.muted));
                        ui.label(egui::RichText::new(&active.profile_name).small());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            ui.label(
                                egui::RichText::new(format!("Elapsed: {clock}"))
                                    .small()
                                    .color(palette.muted),
                            );
                        });
                    });
                    ui.label(
                        egui::RichText::new(format!(
                            "{} · No files are being changed.",
                            active.phase.detail(),
                        ))
                        .small()
                        .color(palette.muted),
                    );
                    Self::draw_progress_bar(ui, 0.0, &palette);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("1").small().color(palette.muted));
                        ui.label(
                            egui::RichText::new("Preparing read-only analysis")
                                .small()
                                .color(palette.muted),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            ui.label(egui::RichText::new("100").small().color(palette.muted));
                        });
                    });
                    ui.label(
                        egui::RichText::new(format!("{} → {}", active.source, active.destination,))
                            .small()
                            .color(palette.muted),
                    );
                });
            ui.add_space(6.0);
            return;
        }
        let Some(active) = self.active_manual_run.as_ref() else {
            return;
        };
        let elapsed = workspace::format_elapsed(active.started.elapsed().as_secs());
        let report = self
            .run_reports
            .iter()
            .find(|report| report.run_id() == active.run_id);
        let current = report.and_then(|report| {
            report
                .items()
                .iter()
                .rev()
                .find(|item| matches!(item.outcome(), ActionOutcome::InProgress))
        });
        egui::Frame::new()
            .fill(palette.surface)
            .stroke(egui::Stroke::new(1.0, palette.primary))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Sync Run active")
                            .strong()
                            .color(palette.primary),
                    );
                    if let Some(item) = current {
                        ui.separator();
                        ui.label(
                            egui::RichText::new(format!(
                                "{} · {}",
                                item.relative_path().display(),
                                plan_action_label(item.operation())
                            ))
                            .strong()
                            .color(palette.text),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "Run {} · Elapsed: {elapsed}",
                                active.run_id.value()
                            ))
                            .small()
                            .color(palette.muted),
                        );
                    });
                });
                let total_bytes = report.and_then(|report| {
                    report
                        .items()
                        .iter()
                        .map(|item| item.journal().plan().planned_bytes())
                        .sum::<Option<u64>>()
                });
                let completed_bytes = report.map(|report| {
                    report
                        .items()
                        .iter()
                        .map(|item| {
                            if matches!(item.outcome(), ActionOutcome::Completed) {
                                item.journal().plan().planned_bytes().unwrap_or(0)
                            } else if current.is_some_and(|current| {
                                current.relative_path() == item.relative_path()
                            }) {
                                item.progress_bytes()
                            } else {
                                0
                            }
                        })
                        .sum::<u64>()
                });
                let (ratio, progress_text) = match (completed_bytes, total_bytes) {
                    (Some(done), Some(total)) if total > 0 => (
                        done as f32 / total as f32,
                        format!(
                            "{} of {} · {} remaining",
                            format_bytes(done),
                            format_bytes(total),
                            format_bytes(total.saturating_sub(done)),
                        ),
                    ),
                    _ => (0.0, "Waiting for byte totals".to_owned()),
                };
                Self::draw_progress_bar(ui, ratio, &palette);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("1").small().color(palette.muted));
                    ui.label(
                        egui::RichText::new(progress_text)
                            .small()
                            .color(palette.muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                        ui.label(egui::RichText::new("100").small().color(palette.muted));
                    });
                });
                if let Some(item) = current {
                    ui.label(
                        egui::RichText::new(format!(
                            "Phase: {} · Source remains protected until verification.",
                            item.journal().last_phase(),
                        ))
                        .small()
                        .color(palette.muted),
                    );
                }
            });
        ui.add_space(6.0);
    }

    fn draw_progress_bar(ui: &mut egui::Ui, ratio: f32, palette: &BrandTheme) {
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 10.0), egui::Sense::hover());
        let ratio = ratio.clamp(0.0, 1.0);
        let red_end = rect.left() + rect.width() / 3.0;
        let amber_end = rect.left() + rect.width() * 2.0 / 3.0;
        ui.painter().rect_filled(
            egui::Rect::from_min_max(rect.left_top(), egui::pos2(red_end, rect.bottom())),
            egui::CornerRadius::same(3),
            palette.danger,
        );
        ui.painter().rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(red_end, rect.top()),
                egui::pos2(amber_end, rect.bottom()),
            ),
            egui::CornerRadius::ZERO,
            palette.warning,
        );
        ui.painter().rect_filled(
            egui::Rect::from_min_max(egui::pos2(amber_end, rect.top()), rect.right_bottom()),
            egui::CornerRadius::same(3),
            palette.success,
        );
        let marker_x = rect.left() + rect.width() * ratio;
        ui.painter().line_segment(
            [
                egui::pos2(marker_x, rect.top() - 3.0),
                egui::pos2(marker_x, rect.bottom() + 3.0),
            ],
            egui::Stroke::new(2.0, palette.text),
        );
    }

    fn draw_fresh_analysis_banner(&self, ui: &mut egui::Ui) {
        if self.active_analysis.is_some() {
            return;
        }
        if self.view == AppView::Sync && self.workspace_tab == WorkspaceTab::Review {
            return;
        }
        if self.reconnect_prompt.is_some()
            && self.view == AppView::Sync
            && self.workspace_tab == WorkspaceTab::Folders
        {
            return;
        }
        let palette = ui_palette(ui);
        let Some(review) = self.review.as_ref() else {
            if !(self.status.contains("could not")
                || self.status.contains("blocked")
                || self.status.contains("unavailable"))
            {
                return;
            }
            let message = short_precheck_failure_status(&self.status);
            ui.horizontal(|ui| {
                status_dot(ui, palette.danger);
                ui.label(egui::RichText::new("Dry run blocked").strong());
                ui.label(egui::RichText::new(message).small());
            });
            ui.add_space(8.0);
            return;
        };
        if !review.is_blocked() {
            return;
        }
        let message = review
            .precheck
            .as_ref()
            .filter(|precheck| !precheck.can_execute())
            .map_or_else(
                || "Fresh Analysis needs attention.".to_owned(),
                |precheck| short_precheck_block_status(&review.profile, precheck),
            );
        ui.horizontal(|ui| {
            status_dot(ui, palette.danger);
            ui.label(egui::RichText::new("Dry run blocked").strong());
            ui.label(egui::RichText::new(message).small());
        });
        ui.add_space(8.0);
    }

    fn draw_review_action_header(&self, ui: &mut egui::Ui) -> (bool, bool) {
        if self.active_manual_run.is_some() {
            self.draw_activity_dialog(ui);
            return (false, false);
        }

        let palette = ui_palette(ui);
        let review_is_green = self.review.as_ref().is_some_and(review_is_green);
        let profile_name = self
            .review
            .as_ref()
            .map(|review| review.profile.name())
            .unwrap_or(self.form.name.as_str());
        let mode = self
            .review
            .as_ref()
            .map(|review| review.profile.mode())
            .unwrap_or(self.form.mode);
        let dry_run_label = if self.folder_gate.check_folders_enabled() {
            "Check folders"
        } else if self.review.is_some() {
            "Dry run"
        } else {
            "Dry run · Analyze"
        };
        let dry_run_enabled = if self.folder_gate.check_folders_enabled() {
            self.active_analysis.is_none()
        } else {
            self.can_dry_run()
        };
        let mut request_analyze = false;
        let mut request_start = false;

        card_frame(ui).show(ui, |ui| {
            self.draw_activity_dialog(ui);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("Review: {profile_name}"))
                        .size(16.0)
                        .strong(),
                );
                ui.label(
                    egui::RichText::new(format!("({})", sync_mode_label(mode)))
                        .small()
                        .color(palette.muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if review_is_green && primary_button_enabled(ui, "Synchronise", true).clicked()
                    {
                        request_start = true;
                    }
                    let dry_run_clicked = if review_is_green {
                        secondary_button(ui, dry_run_label).clicked()
                    } else {
                        primary_button_enabled(ui, dry_run_label, dry_run_enabled).clicked()
                    };
                    if dry_run_clicked {
                        request_analyze = true;
                    }
                });
            });
        });

        (request_analyze, request_start)
    }

    fn draw_review(&mut self, ui: &mut egui::Ui, request_analyze: bool, request_start: bool) {
        let mut request_resolution_start = false;
        let mut request_resolution_confirmation = false;
        let palette = ui_palette(ui);
        let displayed_run_id = self
            .active_manual_run
            .as_ref()
            .map(|active| active.run_id)
            .or(self.last_manual_run_id);
        let displayed_run_report = displayed_run_id.and_then(|run_id| {
            self.run_reports
                .iter()
                .find(|report| report.run_id() == run_id)
        });
        if let Some(review_snapshot) = self.review.as_ref() {
            draw_review_gate_notice(ui, review_snapshot, &mut self.review_details_open);
        }
        if let Some(review) = self.review.as_mut() {
            if let Some(analysis) = review.analysis.clone() {
                let display_mode = review.application_mode;
                let authorizations = review.authorizations;
                let schedule_enabled = review.schedule_enabled;
                if draw_execution_confirmation(
                    ui,
                    review,
                    display_mode,
                    authorizations,
                    schedule_enabled,
                    &mut self.manual_deletion_method,
                ) {
                    review.confirmed = false;
                    review.confirmed_plan = None;
                    review.error = None;
                }
                draw_analysis_review(
                    ui,
                    review,
                    &analysis,
                    &mut self.help_topic,
                    displayed_run_report,
                    display_mode,
                    authorizations,
                    schedule_enabled,
                );
                if review.profile.mode() == SyncMode::Mirror {
                    match draw_conflict_review(ui, review, &mut self.help_topic) {
                        ConflictReviewAction::StartResolutionRun => request_resolution_start = true,
                        ConflictReviewAction::ConfirmResolutionRun => {
                            request_resolution_confirmation = true;
                        }
                        ConflictReviewAction::None => {}
                    }
                }
            } else {
                ui.label(
                    egui::RichText::new(
                        "No explainable plan yet. Fix the blocker above, then run a Dry run.",
                    )
                    .color(palette.muted),
                );
            }
        } else {
            card_frame(ui).show(ui, |ui| {
                ui.label(egui::RichText::new("No plan yet").size(16.0).strong());
                ui.label(
                    egui::RichText::new(format!("Profile: {}", self.form.name))
                        .small()
                        .color(palette.muted),
                );
                ui.label(
                    egui::RichText::new(
                        "The profile is loaded. Dry run reads both folders and lists every item, planned transfer, and anything that needs review.",
                    )
                    .color(palette.muted),
                );
                ui.label(
                    egui::RichText::new("Use the Dry run button above to build the review.")
                        .small()
                        .color(palette.muted),
                );
            });
        }

        if self.review_details_open {
            draw_review_gate_details(
                ui.ctx(),
                self.review.as_mut(),
                &mut self.review_details_open,
            );
        }

        if request_analyze && let Err(error) = self.request_workspace_analysis(ui.ctx()) {
            self.status = format_form_validation_diagnostic(&self.form, &error);
        }
        if request_resolution_start && let Err(error) = self.start_resolution_run() {
            self.status = format!("Resolution Run was not started: {error}");
        }
        if request_resolution_confirmation && let Err(error) = self.confirm_resolution_run() {
            self.status = format!("Resolution Run confirmation was not recorded: {error}");
        }
        if request_start {
            if !self.review.as_ref().is_some_and(|review| review.confirmed)
                && let Err(error) = self.confirm_review()
            {
                self.status = format!("Synchronise was not started: {error}");
            } else if let Err(error) = self.start_manual_run() {
                self.status = format!("Manual Sync Run was not started: {error}");
            }
        }
    }

    fn draw_run_reports(&mut self, ui: &mut egui::Ui) {
        let mut action_to_run = None;
        let mut cancel_pending = false;
        let mut manual_cancel = None;
        let mut review_to_clear = None;
        let mut requested_help = None;
        let mut requested_expansion: Option<Option<RunId>> = None;
        section_intro(
            ui,
            "Evidence",
            "Run Reports",
            "Each row is one durable Sync Run. Expand a row to inspect its evidence and Recovery Review state.",
        );
        if self.run_reports.is_empty() {
            inset_frame(ui).show(ui, |ui| {
                ui.label(
                    egui::RichText::new("No durable Sync Run reports are available.").strong(),
                );
                ui.label("Reports will appear here after a reviewed Sync Run starts.");
            });
            return;
        }

        let reports = self.run_reports.clone();
        for report in &reports {
            let expanded = self.selected_run_report == Some(report.run_id());
            let id = ui.make_persistent_id(("run-report", report.run_id().value()));
            let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
                ui.ctx(),
                id,
                expanded,
            );
            state.set_open(expanded);

            let mut custom_header_clicked = false;
            let mut header = state.show_header(ui, |ui| {
                let response = draw_run_report_header(ui, report, expanded);
                custom_header_clicked = response.clicked();
                response
            });
            if custom_header_clicked {
                header.toggle();
            }
            let (toggle_response, header_response, _) = header.body(|ui| {
                inset_frame(ui).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    let pending = self
                        .pending_report_action
                        .filter(|action| match action {
                            PendingReportAction::RemoveCompletedReport(run_id)
                            | PendingReportAction::DiscardUnresolvedRun(run_id) => {
                                *run_id == report.run_id()
                            }
                        });
                    draw_run_report_detail(
                        ui,
                        report,
                        &mut requested_help,
                        &mut review_to_clear,
                        &mut self.pending_report_action,
                    );

                    if let Some(action) = pending {
                        card_frame(ui).show(ui, |ui| {
                            ui.label("Confirm metadata action");
                            match action {
                                PendingReportAction::RemoveCompletedReport(_) => {
                                    ui.label("This removes only the completed report metadata. It does not remove synchronized source or destination files.");
                                    if ui.button("Confirm Remove Completed Report").clicked() {
                                        action_to_run = Some(action);
                                    }
                                }
                                PendingReportAction::DiscardUnresolvedRun(_) => {
                                    ui.label("This discards unresolved report and Recovery Review metadata. It does not undo or remove synchronized source or destination files; review evidence will no longer be available here.");
                                    if ui.button("Confirm Discard Unresolved Run").clicked() {
                                        action_to_run = Some(action);
                                    }
                                }
                            }
                            if ui.button("Cancel").clicked() {
                                cancel_pending = true;
                            }
                        });
                    } else {
                        match report.status() {
                            RunReportStatus::Completed | RunReportStatus::ReviewCleared => {}
                            RunReportStatus::InProgress => {
                                if self.active_manual_run_id() == Some(report.run_id()) {
                                    if ui.button("Request cancellation").clicked() {
                                        manual_cancel = Some(report.run_id());
                                    }
                                    ui.label("Cancellation stops new actions and preserves the durable boundary for Recovery Review.");
                                } else {
                                    ui.label("This active Scheduled Run is owned by the per-user background scheduler and is not cancelled when the visible UI is hidden or closed.");
                                }
                            }
                            _ => {
                                if ui.button("Discard Unresolved Run").clicked() {
                                    self.pending_report_action = Some(
                                        PendingReportAction::DiscardUnresolvedRun(report.run_id()),
                                    );
                                }
                            }
                        }
                    }
                });
            });
            if custom_header_clicked || toggle_response.clicked() || header_response.inner.clicked()
            {
                requested_expansion = Some(if expanded {
                    None
                } else {
                    Some(report.run_id())
                });
            }
            ui.add_space(6.0);
        }

        if let Some(expansion) = requested_expansion {
            self.selected_run_report = expansion;
            self.pending_report_action = None;
        }

        if let Some(topic) = requested_help {
            self.help_topic = topic;
        }

        if cancel_pending {
            self.pending_report_action = None;
        }
        if let Some(run_id) = manual_cancel {
            self.request_manual_cancel(run_id);
        }
        if let Some(action) = action_to_run {
            self.pending_report_action = None;
            let result = match action {
                PendingReportAction::RemoveCompletedReport(run_id) => {
                    self.remove_completed_report(run_id)
                }
                PendingReportAction::DiscardUnresolvedRun(run_id) => {
                    self.discard_unresolved_run(run_id)
                }
            };
            if let Err(error) = result {
                self.status = format!("Run Report action was not completed: {error}");
            }
        } else if let Some(run_id) = review_to_clear
            && let Err(error) = self.mark_review_cleared(run_id)
        {
            self.status = format!("Review could not be cleared: {error}");
        }
    }

    fn draw_missed_schedule_notices(&mut self, ui: &mut egui::Ui) {
        if self.missed_schedule_notices.is_empty() {
            return;
        }
        let notices = self.missed_schedule_notices.clone();
        let mut run_now = None;
        let mut not_now = None;
        section_intro(
            ui,
            "Attention",
            "Missed Schedule Notices",
            "A missed occurrence is never replayed blindly. Run Now starts a fresh interactive review.",
        );
        for notice in notices {
            inset_frame(ui).show(ui, |ui| {
                ui.label(format!(
                    "Sync Profile {} — {} missed occurrence{}",
                    notice.profile_id().value(),
                    notice.missed_count(),
                    if notice.missed_count() == 1 { "" } else { "s" }
                ));
                ui.label(notice.reason());
                match notice.decision() {
                    MissedScheduleDecision::Pending => {
                        ui.horizontal(|ui| {
                            if ui.button(MISSED_SCHEDULE_RUN_NOW_LABEL).clicked() {
                                run_now = Some(notice.notice_id());
                            }
                            if ui.button(MISSED_SCHEDULE_NOT_NOW_LABEL).clicked() {
                                not_now = Some(notice.notice_id());
                            }
                        });
                    }
                    MissedScheduleDecision::RunNow => {
                        ui.label("Decision recorded: Run Now selected; the interactive review must still be completed.");
                    }
                    MissedScheduleDecision::NotNow => {
                        ui.label("Decision recorded: Not Now. Synchronization did not succeed.");
                    }
                }
            });
        }
        if let Some(notice_id) = run_now {
            if let Err(error) = self.request_missed_schedule_run_now(notice_id) {
                self.status = format!("Run Now was not started: {error}");
            }
        } else if let Some(notice_id) = not_now
            && let Err(error) = self.record_missed_schedule_not_now(notice_id)
        {
            self.status = format!("Not Now was not recorded: {error}");
        }
    }

    fn draw_scheduler_events(&self, ui: &mut egui::Ui) {
        if self.scheduler_events.is_empty() {
            return;
        }
        section_intro(
            ui,
            "Background activity",
            "Scheduler Events and Notifications",
            "These notices preserve the reason and safe next action for unattended work.",
        );
        for event in &self.scheduler_events {
            let notification = event.notification();
            inset_frame(ui).show(ui, |ui| {
                ui.label(format!(
                    "{} — Sync Profile {} — Sync Run {}",
                    notification.title(),
                    notification.profile_id().value(),
                    notification.run_id().value()
                ));
                ui.label(format!("Reason: {}", notification.reason()));
                ui.label(format!("Next action: {}", notification.next_action()));
                match notification.action() {
                    SchedulerNotificationAction::OpenReport(run_id) => {
                        ui.label(format!("Safe action: open Run Report {}.", run_id.value()));
                    }
                    SchedulerNotificationAction::StartInteractiveCatchUp(notice_id) => {
                        ui.label(format!(
                            "Safe action: start interactive catch-up from missed notice {}.",
                            notice_id
                        ));
                    }
                }
            });
        }
    }

    fn draw_notification_popup(&mut self, ctx: &egui::Context) {
        let Some(notification) = self.notifications.first().cloned() else {
            return;
        };
        let mut dismiss = false;
        let mut open_report = false;
        let run_id = notification.run_id;
        egui::Area::new(egui::Id::new("syncplus-notification-popup"))
            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-24.0, 24.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let palette = ui_palette(ui);
                let is_success = notification.title.contains("completed")
                    || notification.title.contains("cleared");
                ui.set_width(430.0);
                egui::Frame::new()
                    .fill(if is_success {
                        palette.success_soft
                    } else {
                        palette.elevated
                    })
                    .stroke(egui::Stroke::new(
                        1.0,
                        if is_success {
                            palette.success
                        } else {
                            palette.border
                        },
                    ))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(14, 12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(&notification.title).strong());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    dismiss = ui.small_button("Dismiss").clicked();
                                },
                            );
                        });
                        ui.add_space(4.0);
                        ui.label(&notification.reason);
                        ui.label(
                            egui::RichText::new(&notification.next_action)
                                .small()
                                .color(palette.muted),
                        );
                        ui.add_space(8.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if run_id.is_some() {
                                open_report = ui.button("Open Run Report").clicked();
                            }
                        });
                    });
            });

        if open_report {
            self.notifications.remove(0);
            self.selected_run_report = run_id;
            self.show_reports();
        } else if dismiss {
            self.notifications.remove(0);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConflictReviewAction {
    None,
    StartResolutionRun,
    ConfirmResolutionRun,
}

fn draw_conflict_review(
    ui: &mut egui::Ui,
    review: &mut PlanReviewState,
    help_topic: &mut HelpTopic,
) -> ConflictReviewAction {
    let Some(conflicts) = review.conflicts.as_mut() else {
        return ConflictReviewAction::None;
    };
    let entries = conflicts.review.entries().to_vec();
    let mut decisions_changed = false;
    let mut action = ConflictReviewAction::None;

    card_frame(ui).show(ui, |ui| {
        section_intro(
            ui,
            "Mirror Sync",
            "Conflict Review (read-only)",
            "Mirror Sync has no implicit winner. Choose one explicit whole-file decision for every entry.",
        );
        draw_contextual_help_link(
            ui,
            "Conflict Review guidance",
            help_topic_for_surface(HelpSurface::ConflictReview),
            help_topic,
        );
        ui.label("This review never edits file content. Preserve Both, Rename/Preserve for Review, and Defer keep the run open for later review.");
        if entries.is_empty() {
            ui.label("No Mirror conflicts require a whole-file decision in this Fresh Analysis.");
        }

        for entry in &entries {
            let path = entry.relative_path().to_path_buf();
            let key = entry.key();
            ui.push_id(format!("{:?}:{:?}", entry.kind(), key), |ui| {
                inset_frame(ui).show(ui, |ui| {
                ui.label(format!("Conflict path: {}", path.display()));
                ui.label(format!("Conflict kind: {}", conflict_kind_label(entry.kind())));
                if let Some(related_path) = entry.related_path() {
                    ui.label(format!("Related possible rename/duplicate path: {}", related_path.display()));
                }
                if let Some(destination_path) = entry.destination_path() {
                    ui.label(format!("Destination path under review: {}", destination_path.display()));
                }
                if let Some(rule) = entry.compatibility_rule() {
                    ui.label(format!("Destination compatibility rule: {:?}", rule));
                }

                if entry.evidence().is_empty() {
                    ui.label("No file content is shown for this destination-compatibility blocker.");
                } else {
                    ui.columns(entry.evidence().len().min(2), |columns| {
                        for (column, evidence) in columns.iter_mut().zip(entry.evidence()) {
                            draw_conflict_evidence(column, evidence);
                        }
                    });
                }

                ui.label(conflict_next_action(entry.kind()));
                let previous = conflicts.decisions.get(&key).copied();
                let mut selected = previous;
                for resolution in entry.available_resolutions().iter().copied() {
                    ui.radio_value(
                        &mut selected,
                        Some(resolution),
                        resolution_label(resolution),
                    );
                }
                if selected != previous {
                    if let Some(resolution) = selected {
                        conflicts.decisions.insert(key.clone(), resolution);
                    } else {
                        conflicts.decisions.remove(&key);
                    }
                    decisions_changed = true;
                }
                ui.label(format!(
                    "Decision status: {}",
                    selected
                        .map_or("unresolved".to_owned(), |resolution| {
                            format!("selected {}", resolution_label(resolution))
                        })
                ));
                });
            });
        }

        if decisions_changed {
            conflicts.resolution_run = None;
            conflicts.confirmed = false;
            conflicts.error = None;
        }

        let all_decisions = conflicts.has_all_decisions();
        let precheck_ready = review
            .precheck
            .as_ref()
            .is_some_and(PrecheckResult::can_execute);
        if let Some(error) = &conflicts.error {
            draw_contextual_help_link(
                ui,
                "Resolution failure guidance",
                HelpTopic::ConflictReview,
                help_topic,
            );
            ui.label(format!(
                "Resolution status: blocked — {}",
                format_profile_diagnostic(
                    &review.profile,
                    None,
                    error,
                    "Review the whole-file conflict decisions, run Fresh Analysis again, and start a fresh Resolution Run.",
                )
            ));
        }
        if let Some(resolution_run) = &conflicts.resolution_run {
            ui.separator();
            ui.label("Resolution Run confirmation");
            ui.label("The following whole-file actions were freshly rechecked. Confirming them records approval only; execution is a separate core workflow boundary.");
            for resolution in resolution_run.plan().actions() {
                ui.label(format!(
                    "{}: {} — {}",
                    resolution.relative_path().display(),
                    resolution_label(resolution.resolution()),
                    resolution_consequence(resolution)
                ));
            }
            if conflicts.confirmed {
                ui.label("Resolution Run confirmation recorded. No filesystem mutation has started.");
            } else if primary_button(ui, "Confirm this exact Resolution Run").clicked() {
                action = ConflictReviewAction::ConfirmResolutionRun;
            }
        } else if entries.is_empty() {
            ui.label("Resolution Run is not needed because Fresh Analysis found no conflicts.");
        } else if primary_button_enabled(
            ui,
            "Start Resolution Run review (fresh-check decisions)",
            all_decisions && precheck_ready,
        )
        .clicked()
        {
            action = ConflictReviewAction::StartResolutionRun;
        } else {
            if !precheck_ready {
                ui.label("Resolution Run is blocked until the fresh precheck has no blockers.");
            } else {
                ui.label("Resolution Run is blocked until every conflict has one explicit decision.");
            }
        }
    });

    action
}

fn draw_conflict_evidence(ui: &mut egui::Ui, evidence: &syncplus_core::ConflictEvidence) {
    let palette = ui_palette(ui);
    let (fill, stroke) = match evidence.side() {
        syncplus_core::PeerSide::PeerA => (palette.primary_soft, palette.primary),
        syncplus_core::PeerSide::PeerB => (palette.companion_soft, palette.companion),
    };
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, stroke))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
        ui.label(format!("{} evidence", peer_side_label(evidence.side())));
        ui.label(format!("Path: {}", evidence.relative_path().display()));
        ui.label(format!("Type: {:?} | Size: {} bytes", evidence.item_type(), evidence.size()));
        ui.label(format!(
            "Review classification: {}",
            file_review_classification_label(evidence.classification())
        ));
        ui.label(format!(
            "Metadata: modified {:?}, read-only {}, permissions {:?}",
            evidence.modified_at_unix_nanos(),
            evidence.is_readonly(),
            evidence.permissions()
        ));
        if let Some(target) = evidence.symlink_target() {
            ui.label(format!("Symlink target: {}", target.display()));
        }
        if let Some(hash) = evidence.sha256() {
            ui.label(format!("SHA-256 evidence: {}", format_hash(hash)));
        } else {
            ui.label("SHA-256 evidence: unavailable; do not assume the contents match.");
        }
        ui.label("File contents are not shown. Conflict Review uses safe classification, metadata, and hash evidence only.");
        });
}

fn draw_compatibility_review(ui: &mut egui::Ui, profile: &SyncProfile, precheck: &PrecheckResult) {
    if precheck.naming_conflicts().is_empty() {
        return;
    }
    ui.group(|ui| {
        ui.heading("Destination Compatibility Review (blocked)");
        ui.label("These names cannot be represented safely at the destination. No resolution choice can bypass this blocker.");
        for conflict in precheck.naming_conflicts() {
            ui.label(format!(
                "Source path: {} → destination path: {}",
                conflict.source_path().display(),
                conflict.destination_path().display()
            ));
            if let Some(related_path) = conflict.related_path() {
                ui.label(format!("Conflicting destination path: {}", related_path.display()));
            }
            ui.label(format_naming_conflict_diagnostic(profile, conflict));
        }
    });
}

fn draw_review_gate_notice(ui: &mut egui::Ui, review: &PlanReviewState, details_open: &mut bool) {
    let palette = ui_palette(ui);
    let Some(precheck) = review.precheck.as_ref() else {
        if review.error.is_none() {
            return;
        }
        ui.horizontal(|ui| {
            status_dot(ui, palette.danger);
            ui.label(egui::RichText::new("Review blocked").strong());
            ui.label(egui::RichText::new("Fresh Analysis needs attention.").small());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if secondary_button(ui, "Details").clicked() {
                    *details_open = true;
                }
            });
        });
        ui.add_space(8.0);
        return;
    };

    if precheck.can_execute() && precheck.warnings().is_empty() {
        return;
    }
    let blocked = !precheck.can_execute();
    let palette_stroke = if blocked {
        palette.danger
    } else {
        palette.warning
    };
    let message = if blocked {
        let destination_items = precheck.blockers().iter().filter(|blocker| {
            matches!(
                blocker.kind(),
                PrecheckBlockerKind::DestinationNotWritable
                    | PrecheckBlockerKind::RequiredPermission
                    | PrecheckBlockerKind::InsufficientSpace
                    | PrecheckBlockerKind::DestinationNamingConflict
            )
        });
        if destination_items.count() > 0 {
            "Destination access needs attention."
        } else {
            "The selected peers need attention."
        }
    } else {
        "A path-risk warning needs review."
    };
    ui.horizontal(|ui| {
        status_dot(ui, palette_stroke);
        ui.label(
            egui::RichText::new(if blocked {
                "Precheck blocked"
            } else {
                "Review warning"
            })
            .strong(),
        );
        ui.label(egui::RichText::new(message).small());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if secondary_button(ui, "Details").clicked() {
                *details_open = true;
            }
        });
    });
    ui.add_space(8.0);
}

fn grouped_precheck_blockers(
    precheck: &PrecheckResult,
) -> Vec<(PrecheckBlockerKind, String, String, Vec<String>)> {
    let mut groups: Vec<(PrecheckBlockerKind, String, String, Vec<String>)> = Vec::new();
    for blocker in precheck.blockers() {
        if let Some(group) = groups.iter_mut().find(|group| {
            group.0 == blocker.kind()
                && group.1 == blocker.reason()
                && group.2 == blocker.remediation()
        }) {
            group.3.push(blocker.path().display().to_string());
        } else {
            groups.push((
                blocker.kind(),
                blocker.reason().to_owned(),
                blocker.remediation().to_owned(),
                vec![blocker.path().display().to_string()],
            ));
        }
    }
    groups
}

fn blocker_group_label(kind: PrecheckBlockerKind) -> &'static str {
    match kind {
        PrecheckBlockerKind::DestinationNotWritable
        | PrecheckBlockerKind::RequiredPermission
        | PrecheckBlockerKind::InsufficientSpace
        | PrecheckBlockerKind::DestinationNamingConflict => "Destination access needs attention",
        PrecheckBlockerKind::SourceUnreadable => "Source access needs attention",
        PrecheckBlockerKind::PeerUnavailable => "Peer unavailable",
        PrecheckBlockerKind::PeerScopeOverlap => "Peer scopes overlap",
        PrecheckBlockerKind::VolumeIdentityMismatch => "Volume identity mismatch",
        PrecheckBlockerKind::VolumeIdentityUnavailable => "Volume identity unavailable",
        PrecheckBlockerKind::SpecialistMetadataUnsupported => "Metadata capability unavailable",
    }
}

fn draw_review_gate_details(
    context: &egui::Context,
    review: Option<&mut PlanReviewState>,
    details_open: &mut bool,
) {
    let Some(review) = review else {
        *details_open = false;
        return;
    };
    egui::Window::new("Review details")
        .open(details_open)
        .collapsible(false)
        .resizable(false)
        .default_width(440.0)
        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-24.0, 72.0))
        .show(context, |ui| {
            if let Some(error) = review.error.as_deref() {
                ui.label(egui::RichText::new("Fresh Analysis is blocked.").strong());
                ui.label(error);
            }
            if let Some(precheck) = review.precheck.as_ref() {
                if precheck.blockers().is_empty() {
                    ui.label("Fresh precheck passed with no blockers.");
                } else {
                    let groups = grouped_precheck_blockers(precheck);
                    ui.label(
                        egui::RichText::new("Synchronise is unavailable until these issues are resolved.")
                            .strong(),
                    );
                    egui::ScrollArea::vertical()
                        .max_height(280.0)
                        .show(ui, |ui| {
                            for (kind, reason, remediation, paths) in groups {
                                ui.separator();
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(blocker_group_label(kind)).strong());
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "· {} affected item{}",
                                            paths.len(),
                                            if paths.len() == 1 { "" } else { "s" }
                                        ))
                                        .small()
                                        .color(ui_palette(ui).muted),
                                    );
                                });
                                ui.label(reason);
                                ui.label(
                                    egui::RichText::new(remediation)
                                        .small()
                                        .color(ui_palette(ui).muted),
                                );
                                egui::CollapsingHeader::new(format!(
                                    "Affected paths ({})",
                                    paths.len()
                                ))
                                .default_open(paths.len() == 1)
                                .show(ui, |ui| {
                                    for path in paths {
                                        ui.label(path);
                                    }
                                });
                            }
                        });
                }
                for warning in precheck.warnings() {
                    ui.separator();
                    ui.label(format!("{PATH_RISK_WARNING_LABEL}: {}", warning.explanation()));
                }
                if precheck
                    .warnings()
                    .iter()
                    .any(|warning| warning.requires_stronger_confirmation())
                {
                    ui.separator();
                    ui.label(
                        egui::RichText::new(
                            "This warning requires the exact source path before Synchronise is enabled.",
                        )
                        .strong(),
                    );
                    ui.text_edit_singleline(&mut review.stronger_confirmation_path);
                    ui.label(
                        egui::RichText::new(if stronger_confirmation_satisfied(review, precheck) {
                            "Exact source path accepted. Close Details to continue."
                        } else {
                            "Enter the exact source path shown in the Review mapping."
                        })
                        .small()
                        .color(ui_palette(ui).muted),
                    );
                }
                draw_compatibility_review(ui, &review.profile, precheck);
            }
        });
}

fn conflict_kind_label(kind: syncplus_core::ConflictKind) -> &'static str {
    match kind {
        syncplus_core::ConflictKind::SamePath => "same path differs",
        syncplus_core::ConflictKind::PossibleDuplicateOrRename => "possible duplicate or rename",
        syncplus_core::ConflictKind::DestinationCompatibility => "destination compatibility",
    }
}

fn file_review_classification_label(
    classification: syncplus_core::FileReviewClassification,
) -> &'static str {
    match classification {
        syncplus_core::FileReviewClassification::Text => "text file",
        syncplus_core::FileReviewClassification::Binary => "binary file",
        syncplus_core::FileReviewClassification::Large => "large file; metadata only",
        syncplus_core::FileReviewClassification::Unreadable => "unreadable; content unavailable",
        syncplus_core::FileReviewClassification::NonRegular => "non-regular item",
    }
}

fn conflict_next_action(kind: syncplus_core::ConflictKind) -> &'static str {
    match kind {
        syncplus_core::ConflictKind::SamePath => {
            "Next action: choose which complete peer file to keep, preserve both, rename for review, or defer."
        }
        syncplus_core::ConflictKind::PossibleDuplicateOrRename => {
            "Next action: inspect both paths; equal hashes are evidence only and never authorize an automatic move or deletion."
        }
        syncplus_core::ConflictKind::DestinationCompatibility => {
            "Next action: correct the naming conflict, exclude the item, or preserve it for review; compatibility blockers cannot be bypassed silently."
        }
    }
}

fn resolution_label(resolution: ConflictResolution) -> &'static str {
    match resolution {
        ConflictResolution::KeepPeerA => "Keep Peer A whole file",
        ConflictResolution::KeepPeerB => "Keep Peer B whole file",
        ConflictResolution::PreserveBoth => "Preserve both files",
        ConflictResolution::RenamePreserveForReview => "Rename/preserve for review",
        ConflictResolution::Defer => "Defer for later review",
    }
}

fn resolution_consequence(action: &syncplus_core::ConflictResolutionAction) -> &'static str {
    match action.resolution() {
        ConflictResolution::KeepPeerA => {
            "copy Peer A's verified whole file to Peer B; Peer A is preserved"
        }
        ConflictResolution::KeepPeerB => {
            "copy Peer B's verified whole file to Peer A; Peer B is preserved"
        }
        ConflictResolution::PreserveBoth => {
            "keep both existing peer versions without an implicit winner"
        }
        ConflictResolution::RenamePreserveForReview => {
            "preserve both versions for a later explicit review"
        }
        ConflictResolution::Defer => "make no file change and keep this conflict unresolved",
    }
}

fn peer_side_label(side: syncplus_core::PeerSide) -> &'static str {
    match side {
        syncplus_core::PeerSide::PeerA => "Peer A",
        syncplus_core::PeerSide::PeerB => "Peer B",
    }
}

fn format_hash(hash: &[u8; 32]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn draw_effective_review_summary(
    ui: &mut egui::Ui,
    review: &PlanReviewState,
    analysis: &FreshAnalysis,
    display_mode: ApplicationMode,
    authorizations: AuthorizationSnapshot,
    schedule_enabled: bool,
) {
    let palette = ui_palette(ui);
    let options = analysis.specification().options();
    let (source, _) = mapped_peers(&review.profile);
    let deletion_method = options.deletion_method().map_or_else(
        || "Not selected".to_owned(),
        |method| deletion_method_label(method).to_owned(),
    );
    let metadata = options.metadata();
    let mut verified_metadata = vec!["file type", "symbolic-link targets"];
    if metadata.executable_permissions() {
        verified_metadata.push("executable permissions");
    }
    if metadata.timestamps() {
        verified_metadata.push("timestamps");
    }
    let specialist = metadata.specialist_metadata();
    if specialist.ownership() {
        verified_metadata.push("ownership");
    }
    if specialist.access_control_lists() {
        verified_metadata.push("access-control lists");
    }
    if specialist.extended_attributes() {
        verified_metadata.push("extended attributes");
    }
    let exclusions = analysis.specification().exclusions().count();
    let bandwidth = options
        .bandwidth_limit_kib_per_second()
        .map_or_else(|| "unlimited".to_owned(), |limit| format!("{limit} KiB/s"));

    card_frame(ui).show(ui, |ui| {
        ui.label(
            egui::RichText::new("Effective configuration")
                .size(16.0)
                .strong(),
        );
        ui.label(
            egui::RichText::new(
                "This is the validated configuration used by the current Fresh Analysis. Changing it requires a new analysis.",
            )
            .small()
            .color(palette.muted),
        );
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("Application mode: {}", mode_label(display_mode)));
            ui.separator();
            ui.label(format!("Sync mode: {}", sync_mode_label(review.profile.mode())));
        });
        ui.label(format!(
            "Source: {} · Destination: {}",
            source.root().display(),
            review.profile.effective_destination_root().display()
        ));
        ui.label(format!(
            "Safe Delete: {} · Deletion Method (saved profile policy): {}{}",
            enabled_disabled(options.safe_delete()),
            deletion_method,
            if options.safe_delete() {
                " (manual choice required at Synchronise)"
            } else {
                ""
            }
        ));
        ui.label(format!(
            "Destination Cleanup: {} · Permanent Removal (saved profile policy): {}",
            enabled_disabled(options.destination_cleanup()),
            if options.deletion_method() == Some(DeletionMethod::PermanentRemoval) {
                "Selected"
            } else {
                "Not selected"
            }
        ));
        ui.label(format!(
            "Excluded patterns: {exclusions} · Metadata verification: {}",
            verified_metadata.join(", ")
        ));

        if display_mode == ApplicationMode::Advanced {
            ui.label(format!(
                "Partial transfers: {} · Retries: {} attempts; initial delay {} ms",
                partial_transfer_policy_label(options.partial_transfer_policy()),
                options.retry_policy().max_attempts(),
                options.retry_policy().initial_delay().as_millis(),
            ));
            ui.label(format!("Bandwidth limit: {bandwidth}"));
            let unattended = unattended_consequence(
                schedule_enabled,
                options.safe_delete(),
                options.destination_cleanup(),
                options.deletion_method(),
                authorizations,
            );
            ui.label(format!("Unattended Run: {unattended}"));
        }
    });
}

fn enabled_disabled(enabled: bool) -> &'static str {
    if enabled { "Enabled" } else { "Disabled" }
}

fn unattended_consequence(
    schedule_enabled: bool,
    safe_delete: bool,
    destination_cleanup: bool,
    deletion_method: Option<DeletionMethod>,
    authorizations: AuthorizationSnapshot,
) -> String {
    if !schedule_enabled {
        return "Disabled".to_owned();
    }
    if deletion_method == Some(DeletionMethod::PermanentRemoval) {
        return format!(
            "Enabled; Permanent Removal requires separate authorization ({})",
            if authorizations.allow_unattended_permanent_removal() {
                "authorized"
            } else {
                "not authorized"
            }
        );
    }
    if safe_delete || destination_cleanup {
        return format!(
            "Enabled; destructive actions require authorization ({})",
            if authorizations.allow_unattended_destructive() {
                "authorized"
            } else {
                "not authorized"
            }
        );
    }
    "Enabled; no destructive action is authorized".to_owned()
}

fn deletion_method_label(method: DeletionMethod) -> &'static str {
    match method {
        DeletionMethod::Trash => "Trash",
        DeletionMethod::PermanentRemoval => "Permanent Removal",
    }
}

fn partial_transfer_policy_label(policy: PartialTransferPolicy) -> &'static str {
    match policy {
        PartialTransferPolicy::Cleanup => "Clean up failed partial files",
        PartialTransferPolicy::KeepPartialForResume => "Keep partial files for reviewed resume",
    }
}

fn draw_analysis_review(
    ui: &mut egui::Ui,
    review: &PlanReviewState,
    analysis: &FreshAnalysis,
    _help_topic: &mut HelpTopic,
    active_run_report: Option<&RunReport>,
    display_mode: ApplicationMode,
    authorizations: AuthorizationSnapshot,
    schedule_enabled: bool,
) {
    let summary = analysis.plan().summary();
    let unsupported_count = analysis
        .source_inventory()
        .items()
        .iter()
        .chain(analysis.destination_inventory().items())
        .filter(|item| item.outcome() == AnalysisOutcome::Unsupported)
        .count();
    let excluded_count = analysis.source_inventory().excluded_items().count()
        + analysis.destination_inventory().excluded_items().count();

    draw_effective_review_summary(
        ui,
        review,
        analysis,
        display_mode,
        authorizations,
        schedule_enabled,
    );

    card_frame(ui).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("What this Dry run found")
                    .size(16.0)
                    .strong(),
            );
            ui.label(
                egui::RichText::new("· Read-only until Synchronise.")
                    .small()
                    .color(ui_palette(ui).muted),
            );
        });
        ui.add_space(6.0);
        ui.columns(6, |columns| {
            draw_progress_chip(
                &mut columns[0],
                "Available",
                &summary.included_count().to_string(),
            );
            draw_progress_chip(
                &mut columns[1],
                "Copies",
                &format!(
                    "{} ({})",
                    summary.copy_count(),
                    format_bytes(summary.copy_bytes())
                ),
            );
            draw_progress_chip(
                &mut columns[2],
                "Overwrites",
                &format!(
                    "{} ({})",
                    summary.overwrite_count(),
                    format_bytes(summary.overwrite_bytes())
                ),
            );
            draw_progress_chip(&mut columns[3], "Excluded", &format!("{excluded_count}"));
            draw_progress_chip(
                &mut columns[4],
                "Unresolved",
                &format!("{unsupported_count}"),
            );
            draw_progress_chip(
                &mut columns[5],
                "Transfer",
                &format_bytes(summary.total_bytes()),
            );
        });
        if summary.destination_removal_count() > 0 || summary.source_removal_count() > 0 {
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(format!(
                    "Removals: {} destination · {} source",
                    summary.destination_removal_count(),
                    summary.source_removal_count()
                ))
                .small()
                .color(ui_palette(ui).muted),
            );
        }
    });

    draw_advanced_process_diagnostics(ui, review, analysis, display_mode);
    draw_transfer_browser(ui, review, analysis, active_run_report);
}

fn draw_advanced_process_diagnostics(
    ui: &mut egui::Ui,
    review: &PlanReviewState,
    analysis: &FreshAnalysis,
    display_mode: ApplicationMode,
) {
    if display_mode != ApplicationMode::Advanced {
        return;
    }
    if review.profile.mode() == SyncMode::Mirror {
        egui::CollapsingHeader::new("Validated process diagnostics (read-only)")
            .default_open(true)
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(
                        "Mirror Sync does not produce one whole-tree command. It applies the reviewed per-item resolutions through the same typed process specification, so there is no editable shell or rsync command to expose.",
                    )
                    .small()
                    .color(ui_palette(ui).muted),
                );
                ui.label(
                    egui::RichText::new(
                        "The Review and Execution Confirmation surfaces remain the authoritative record of what each peer will receive or preserve.",
                    )
                    .small()
                    .color(ui_palette(ui).muted),
                );
            });
        return;
    }
    let mut preview = analysis.specification().preview();
    egui::CollapsingHeader::new("Validated process specification (read-only)")
        .default_open(true)
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(
                    "This whole-tree preview is generated from the validated Process Specification. Per-item transfers use the same typed options with a reviewed staging path; this diagnostic evidence cannot be edited.",
                )
                .small()
                .color(ui_palette(ui).muted),
            );
            ui.add_enabled(
                false,
                egui::TextEdit::multiline(&mut preview)
                    .font(egui::TextStyle::Monospace)
                    .desired_rows(3)
                    .desired_width(ui.available_width()),
            );
        });
}

fn draw_execution_confirmation(
    ui: &mut egui::Ui,
    review: &PlanReviewState,
    display_mode: ApplicationMode,
    authorizations: AuthorizationSnapshot,
    schedule_enabled: bool,
    selected: &mut Option<DeletionMethod>,
) -> bool {
    let before = *selected;
    card_frame(ui).show(ui, |ui| {
        ui.label(
            egui::RichText::new("Execution Confirmation")
                .size(16.0)
                .strong(),
        );
        ui.label(
            egui::RichText::new(
                "Synchronise uses this reviewed scope only after the fresh precheck and this explicit confirmation pass. The active Sync Run and Run Report show progress and any recovery review.",
            )
            .color(ui_palette(ui).muted),
        );
        ui.add_space(6.0);
        let options = review.profile.options();
        let selected_deletion_method = if options.safe_delete {
            (*selected).map_or_else(
                || "Not selected (required before Synchronise)".to_owned(),
                |method| deletion_method_label(method).to_owned(),
            )
        } else {
            "Not applicable (Safe Delete disabled)".to_owned()
        };
        let permanent_removal_status = if !options.safe_delete {
            "Not applicable (Safe Delete disabled)"
        } else {
            match *selected {
                Some(DeletionMethod::PermanentRemoval) => {
                    "Selected for this manual Sync Run (irreversible)"
                }
                Some(DeletionMethod::Trash) => "Not selected for this manual Sync Run",
                None => "Not selected (choose a Deletion Method first)",
            }
        };
        ui.label(format!(
            "Safe Delete: {}",
            enabled_disabled(options.safe_delete)
        ));
        ui.label(format!("Deletion Method: {selected_deletion_method}"));
        ui.label(format!(
            "Destination Cleanup: {}",
            enabled_disabled(options.destination_cleanup)
        ));
        ui.label(format!(
            "Permanent Removal: {}",
            permanent_removal_status
        ));
        if display_mode == ApplicationMode::Advanced {
            let unattended = unattended_consequence(
                schedule_enabled,
                options.safe_delete,
                options.destination_cleanup,
                options.deletion_method,
                authorizations,
            );
            ui.label(format!("Unattended Run: {unattended}"));
            if schedule_enabled {
                ui.label(
                    "Unattended credentials must be noninteractive; blockers preserve data.",
                );
            }
        }

        if options.safe_delete {
            ui.separator();
            ui.label(
                egui::RichText::new(
                    "Safe Delete is enabled. Choose how verified source removals are recovered for this manual Sync Run. This choice is required every time and is not a saved unattended authorization.",
                )
                .color(ui_palette(ui).muted),
            );
            ui.radio_value(
                selected,
                Some(DeletionMethod::Trash),
                "Move verified source removals to Trash",
            );
            if display_mode == ApplicationMode::Advanced {
                ui.radio_value(
                    selected,
                    Some(DeletionMethod::PermanentRemoval),
                    "Permanent Removal (irreversible; explicit confirmation)",
                );
            }
            ui.label(
                egui::RichText::new(
                    "If Trash is unavailable, the run stops; SyncPlus never falls back to Permanent Removal.",
                )
                .small()
                .color(ui_palette(ui).muted),
            );
            if selected.is_none() {
                ui.label(
                    egui::RichText::new("Choose a Deletion Method before pressing Synchronise.")
                        .small()
                        .color(ui_palette(ui).warning),
                );
            }
        }
    });
    before != *selected
}

fn draw_transfer_browser(
    ui: &mut egui::Ui,
    review: &PlanReviewState,
    analysis: &FreshAnalysis,
    active_run_report: Option<&RunReport>,
) {
    let palette = ui_palette(ui);
    let mirror = review.profile.mode() == SyncMode::Mirror;
    let (left_title, left_root, right_title, right_root) = if mirror {
        (
            "Peer A",
            review.profile.peer_a().root().display().to_string(),
            "Peer B",
            review.profile.peer_b().root().display().to_string(),
        )
    } else {
        let (source, _) = mapped_peers(&review.profile);
        (
            "Source",
            source.root().display().to_string(),
            "Destination",
            review
                .profile
                .effective_destination_root()
                .display()
                .to_string(),
        )
    };
    let rail_width = 112.0;
    let row_height = 48.0;
    let mut relative_paths = BTreeSet::new();
    relative_paths.extend(
        analysis
            .source_inventory()
            .items()
            .iter()
            .map(|item| item.relative_path().to_path_buf()),
    );
    relative_paths.extend(
        analysis
            .destination_inventory()
            .items()
            .iter()
            .map(|item| item.relative_path().to_path_buf()),
    );
    relative_paths.extend(
        analysis
            .plan()
            .actions()
            .iter()
            .map(|action| action.relative_path().to_path_buf()),
    );
    let relative_paths: Vec<PathBuf> = relative_paths.into_iter().collect();

    card_frame(ui).show(ui, |ui| {
        let gap = ui.spacing().item_spacing.x;
        // Reserve the vertical scroll bar before calculating the columns. Without this,
        // the content width can be a few pixels wider than the viewport once the list
        // becomes scrollable, which makes the right pane look clipped.
        let available_width =
            (ui.available_width() - ui.style().spacing.scroll.allocated_width()).max(1.0);
        let pane_width = ((available_width - rail_width - (gap * 2.0)) / 2.0).max(1.0);
        let row_width = transfer_browser_row_width(pane_width, rail_width, gap);
        ui.label(
            egui::RichText::new("Dry-run transfer map")
                .size(16.0)
                .strong(),
        );
        ui.label(
            egui::RichText::new(
                "Explorer-style view of both inventories. Green marks a ready or verified side; neutral, amber, and red show planned, warning, or blocked state.",
            )
            .small()
            .color(palette.muted),
        );
        ui.add_space(8.0);

        let (header_rect, _) = ui.allocate_exact_size(
            egui::vec2(row_width, transfer_browser_header_height()),
            egui::Sense::hover(),
        );
        let (left_rect, rail_rect, right_rect) =
            transfer_browser_column_rects(header_rect, pane_width, rail_width, gap);
        draw_transfer_pane_header(ui, left_rect, left_title, &left_root, &palette);
        draw_transfer_rail_header(ui, rail_rect, mirror, &palette);
        draw_transfer_pane_header(ui, right_rect, right_title, &right_root, &palette);
        ui.add_space(6.0);

        let row_count = relative_paths.len().max(1);
        ui.spacing_mut().scroll.bar_width = 12.0;
        ui.spacing_mut().scroll.handle_min_length = 19.0;
        ui.spacing_mut().scroll.floating = false;
        ui.spacing_mut().scroll.foreground_color = false;
        ui.visuals_mut().extreme_bg_color = palette.border_subtle;
        ui.visuals_mut().widgets.inactive.bg_fill = palette.companion;
        ui.visuals_mut().widgets.inactive.corner_radius = egui::CornerRadius::same(3);
        ui.visuals_mut().widgets.hovered.bg_fill = palette.primary;
        ui.visuals_mut().widgets.hovered.corner_radius = egui::CornerRadius::same(3);
        ui.visuals_mut().widgets.active.bg_fill = palette.primary;
        ui.visuals_mut().widgets.active.corner_radius = egui::CornerRadius::same(3);
        egui::ScrollArea::vertical()
            .id_salt("review-transfer-browser")
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
            .max_height(520.0)
            .auto_shrink([false, true])
            .show_rows(ui, row_height, row_count, |ui, rows| {
                for index in rows {
                    if let Some(relative) = relative_paths.get(index) {
                        let source_item = analysis.source_inventory().item(relative);
                        let destination_item = analysis.destination_inventory().item(relative);
                        let action = analysis
                            .plan()
                            .actions()
                            .iter()
                            .find(|action| action.relative_path() == relative.as_path());
                        draw_transfer_browser_row(
                            ui,
                            pane_width,
                            rail_width,
                            row_height,
                            mirror,
                            review,
                            analysis,
                            relative,
                            source_item,
                            destination_item,
                            action,
                            active_run_report,
                            &palette,
                        );
                    } else {
                        draw_transfer_empty_browser_row(
                            ui,
                            pane_width,
                            rail_width,
                            row_height,
                            &palette,
                        );
                    }
                }
            });
    });
}

fn transfer_browser_header_height() -> f32 {
    38.0
}

fn transfer_browser_row_width(pane_width: f32, rail_width: f32, gap: f32) -> f32 {
    (pane_width * 2.0) + rail_width + (gap * 2.0)
}

fn transfer_browser_column_rects(
    row_rect: egui::Rect,
    pane_width: f32,
    rail_width: f32,
    gap: f32,
) -> (egui::Rect, egui::Rect, egui::Rect) {
    let left_rect = egui::Rect::from_min_size(
        row_rect.left_top(),
        egui::vec2(pane_width, row_rect.height()),
    );
    let rail_rect = egui::Rect::from_min_size(
        egui::pos2(left_rect.right() + gap, row_rect.top()),
        egui::vec2(rail_width, row_rect.height()),
    );
    let right_rect = egui::Rect::from_min_size(
        egui::pos2(rail_rect.right() + gap, row_rect.top()),
        egui::vec2(pane_width, row_rect.height()),
    );
    (left_rect, rail_rect, right_rect)
}

fn add_transfer_widget(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    layout: egui::Layout,
    widget: impl egui::Widget,
) -> egui::Response {
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect).layout(layout), |ui| {
        ui.add_sized(rect.size(), widget)
    })
    .inner
}

fn draw_transfer_pane_header(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    title: &str,
    root: &str,
    palette: &BrandTheme,
) {
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(8), palette.field);
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same(8),
        egui::Stroke::new(1.0, palette.border),
        egui::StrokeKind::Inside,
    );

    let content_rect = rect.shrink2(egui::vec2(10.0, 7.0));
    let response = ui.interact(
        content_rect,
        ui.id().with(("transfer-pane-header", title)),
        egui::Sense::hover(),
    );
    let font = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Small)
        .cloned()
        .unwrap_or_else(|| egui::FontId::proportional(12.0));
    ui.painter().text(
        content_rect.left_center(),
        egui::Align2::LEFT_CENTER,
        format!("{title}: {root}"),
        font,
        palette.text,
    );
    response.on_hover_text(root);
}

fn draw_transfer_rail_header(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    mirror: bool,
    palette: &BrandTheme,
) {
    let label = if mirror { "PEERS" } else { "DIRECTION" };
    add_transfer_widget(
        ui,
        rect,
        egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
        egui::Label::new(
            egui::RichText::new(label)
                .small()
                .strong()
                .color(palette.muted),
        )
        .halign(egui::Align::Center)
        .truncate(),
    );
}

fn draw_transfer_browser_row(
    ui: &mut egui::Ui,
    pane_width: f32,
    rail_width: f32,
    row_height: f32,
    mirror: bool,
    review: &PlanReviewState,
    analysis: &FreshAnalysis,
    relative_path: &std::path::Path,
    source_item: Option<&syncplus_core::InventoryItem>,
    destination_item: Option<&syncplus_core::InventoryItem>,
    action: Option<&syncplus_core::PlanAction>,
    active_run_report: Option<&RunReport>,
    palette: &BrandTheme,
) {
    let relative = relative_path.display().to_string();
    let source_path = action
        .and_then(|action| analysis.specification().source_path(action).ok())
        .unwrap_or_else(|| analysis.source_inventory().root().join(relative_path));
    let destination_path = action
        .and_then(|action| analysis.specification().destination_path(action).ok())
        .unwrap_or_else(|| analysis.destination_inventory().root().join(relative_path));
    let current_item = action.and_then(|action| {
        active_run_report.and_then(|report| {
            report
                .items()
                .iter()
                .find(|item| item.action_id() == action.action_id())
        })
    });
    let outcome = current_item.map(|item| item.outcome());
    let (left_path, right_path) =
        if mirror && action.is_some_and(|action| action.source_side() == PeerSide::PeerB) {
            (relative.clone(), relative.clone())
        } else {
            (
                if action.is_some_and(|action| action.kind() == PlanActionKind::RemoveDestination) {
                    "No matching source item".to_owned()
                } else {
                    relative.clone()
                },
                relative.clone(),
            )
        };
    let size = action
        .and_then(|action| action.size())
        .or_else(|| {
            source_item
                .or(destination_item)
                .map(|item| item.metadata().size())
        })
        .map(format_bytes)
        .unwrap_or_else(|| "metadata".to_owned());
    let detail = current_item.map_or_else(
        || size.clone(),
        |item| {
            let planned = item.journal().plan().planned_bytes();
            let progress = item.progress_bytes();
            let progress_text = planned.map_or_else(
                || format_bytes(progress),
                |planned| format!("{} of {}", format_bytes(progress), format_bytes(planned)),
            );
            format!("Active · {progress_text}")
        },
    );
    let (
        mut source_fill,
        mut source_status,
        mut source_status_color,
        mut destination_fill,
        mut destination_status,
        mut destination_status_color,
    ) = if let Some(action) = action {
        let source_blocked =
            precheck_blocks_transfer_side(review, action, true, Some(source_path.as_path()));
        let destination_blocked =
            precheck_blocks_transfer_side(review, action, false, Some(destination_path.as_path()));
        let mut styles = transfer_side_styles(action.kind(), outcome, palette);
        if outcome.is_none() && source_blocked {
            styles.0 = palette.danger_soft;
            styles.1 = "Blocked";
            styles.2 = palette.danger;
        }
        if outcome.is_none() && destination_blocked {
            styles.3 = palette.danger_soft;
            styles.4 = "Blocked";
            styles.5 = palette.danger;
        }
        styles
    } else {
        let (source_fill, source_status, source_status_color) =
            transfer_inventory_side_style(source_item, palette);
        let (destination_fill, destination_status, destination_status_color) =
            transfer_inventory_side_style(destination_item, palette);
        (
            source_fill,
            source_status,
            source_status_color,
            destination_fill,
            destination_status,
            destination_status_color,
        )
    };
    if action.is_none()
        && source_item.is_some_and(|item| item.outcome() == AnalysisOutcome::Included)
        && destination_item.is_some_and(|item| item.outcome() == AnalysisOutcome::Included)
    {
        source_fill = palette.success_soft;
        source_status = "In sync";
        source_status_color = palette.success;
        destination_fill = palette.success_soft;
        destination_status = "In sync";
        destination_status_color = palette.success;
    }
    let left_is_source =
        !mirror || action.map(|action| action.source_side()) != Some(PeerSide::PeerB);
    let (left_fill, left_status, left_status_color, right_fill, right_status, right_status_color) =
        if left_is_source {
            (
                source_fill,
                source_status,
                source_status_color,
                destination_fill,
                destination_status,
                destination_status_color,
            )
        } else {
            (
                destination_fill,
                destination_status,
                destination_status_color,
                source_fill,
                source_status,
                source_status_color,
            )
        };
    let (glyph, direction, direction_color, action_label) = if let Some(action) = action {
        let action_label = match action.kind() {
            PlanActionKind::CopyToDestination => "Copy",
            PlanActionKind::OverwriteDestination => "Overwrite",
            PlanActionKind::RemoveDestination => "Remove",
            PlanActionKind::RemoveSourceAfterVerification => "Safe Delete",
        };
        if action.kind() == PlanActionKind::RemoveDestination {
            ("×", "Remove destination", palette.danger, action_label)
        } else if action.kind() == PlanActionKind::RemoveSourceAfterVerification {
            (
                "✓",
                "Verify, then remove source",
                palette.warning,
                action_label,
            )
        } else if mirror && action.source_side() == PeerSide::PeerB {
            ("←", "Peer B → Peer A", palette.success, action_label)
        } else if mirror {
            ("→", "Peer A → Peer B", palette.success, action_label)
        } else {
            ("→", "Source → Dest.", palette.success, action_label)
        }
    } else if source_item.is_some() && destination_item.is_some() {
        ("=", "In sync", palette.success, "No change")
    } else {
        ("—", "No transfer", palette.muted, "Not planned")
    };
    let source_tooltip = source_path.display().to_string();
    let destination_tooltip = destination_path.display().to_string();
    let gap = ui.spacing().item_spacing.x;
    let row_width = transfer_browser_row_width(pane_width, rail_width, gap);
    let (row_rect, _) =
        ui.allocate_exact_size(egui::vec2(row_width, row_height), egui::Sense::hover());
    let (left_rect, rail_rect, right_rect) =
        transfer_browser_column_rects(row_rect, pane_width, rail_width, gap);
    draw_transfer_file_cell(
        ui,
        left_rect,
        &left_path,
        Some(if left_is_source {
            source_tooltip.as_str()
        } else {
            destination_tooltip.as_str()
        }),
        left_fill,
        left_status,
        left_status_color,
    );
    draw_transfer_direction_cell(
        ui,
        rail_rect,
        glyph,
        direction,
        action_label,
        &detail,
        direction_color,
        palette,
    );
    draw_transfer_file_cell(
        ui,
        right_rect,
        &right_path,
        Some(if left_is_source {
            destination_tooltip.as_str()
        } else {
            source_tooltip.as_str()
        }),
        right_fill,
        right_status,
        right_status_color,
    );
}

fn transfer_inventory_side_style(
    item: Option<&syncplus_core::InventoryItem>,
    palette: &BrandTheme,
) -> (egui::Color32, &'static str, egui::Color32) {
    match item.map(|item| item.outcome()) {
        Some(AnalysisOutcome::Included) => (palette.success_soft, "Present", palette.success),
        Some(AnalysisOutcome::Excluded) => (palette.elevated, "Excluded", palette.muted),
        Some(AnalysisOutcome::Unsupported) => {
            (palette.warning_soft, "Unsupported", palette.warning)
        }
        None => (palette.elevated, "Not present", palette.muted),
    }
}

fn draw_transfer_empty_browser_row(
    ui: &mut egui::Ui,
    pane_width: f32,
    rail_width: f32,
    row_height: f32,
    palette: &BrandTheme,
) {
    let gap = ui.spacing().item_spacing.x;
    let row_width = transfer_browser_row_width(pane_width, rail_width, gap);
    let (row_rect, _) =
        ui.allocate_exact_size(egui::vec2(row_width, row_height), egui::Sense::hover());
    let (left_rect, rail_rect, right_rect) =
        transfer_browser_column_rects(row_rect, pane_width, rail_width, gap);
    draw_transfer_file_cell(
        ui,
        left_rect,
        "EMPTY",
        None,
        palette.field,
        "Folder empty",
        palette.muted,
    );
    draw_transfer_direction_cell(
        ui,
        rail_rect,
        "—",
        "No files",
        "Empty",
        "Nothing to review",
        palette.muted,
        palette,
    );
    draw_transfer_file_cell(
        ui,
        right_rect,
        "EMPTY",
        None,
        palette.field,
        "Folder empty",
        palette.muted,
    );
}

fn precheck_blocks_transfer_side(
    review: &PlanReviewState,
    action: &syncplus_core::PlanAction,
    source_side: bool,
    item_path: Option<&std::path::Path>,
) -> bool {
    let Some(precheck) = review.precheck.as_ref() else {
        return false;
    };
    let side = if source_side {
        action.source_side()
    } else {
        action.source_side().opposite()
    };
    let root = if review.profile.mode() == SyncMode::OneWay && !source_side {
        review.profile.effective_destination_root()
    } else {
        match side {
            PeerSide::PeerA => review.profile.peer_a().root().to_path_buf(),
            PeerSide::PeerB => review.profile.peer_b().root().to_path_buf(),
        }
    };
    precheck.blockers().iter().any(|blocker| {
        let applies_to_side = match blocker.kind() {
            PrecheckBlockerKind::PeerUnavailable | PrecheckBlockerKind::RequiredPermission => true,
            PrecheckBlockerKind::SourceUnreadable => source_side,
            PrecheckBlockerKind::DestinationNotWritable
            | PrecheckBlockerKind::InsufficientSpace
            | PrecheckBlockerKind::DestinationNamingConflict => !source_side,
            PrecheckBlockerKind::PeerScopeOverlap
            | PrecheckBlockerKind::VolumeIdentityMismatch
            | PrecheckBlockerKind::VolumeIdentityUnavailable
            | PrecheckBlockerKind::SpecialistMetadataUnsupported => true,
        };
        applies_to_side
            && (blocker.path() == root.as_path()
                || blocker.path().starts_with(root.as_path())
                || item_path
                    .is_some_and(|path| path == blocker.path() || path.starts_with(blocker.path())))
    })
}

fn transfer_side_styles(
    kind: PlanActionKind,
    outcome: Option<&ActionOutcome>,
    palette: &BrandTheme,
) -> (
    egui::Color32,
    &'static str,
    egui::Color32,
    egui::Color32,
    &'static str,
    egui::Color32,
) {
    let outcome_state = outcome.map(|outcome| match outcome {
        ActionOutcome::Completed => 0,
        ActionOutcome::InProgress => 1,
        ActionOutcome::Cancelled | ActionOutcome::Deferred => 2,
        ActionOutcome::Failed(_) | ActionOutcome::Interrupted => 3,
        ActionOutcome::Unresolved(_) | ActionOutcome::RecoveryReview(_) => 4,
    });
    match kind {
        PlanActionKind::RemoveDestination => {
            let destination = match outcome_state {
                Some(0) => (palette.success_soft, "Removed", palette.success),
                Some(1) => (palette.warning_soft, "Removing", palette.warning),
                Some(2) => (palette.warning_soft, "Review", palette.warning),
                Some(3) => (palette.warning_soft, "Error", palette.warning),
                Some(4) => (palette.danger_soft, "Blocked", palette.danger),
                None => (palette.danger_soft, "Planned removal", palette.danger),
                _ => unreachable!(),
            };
            (
                palette.elevated,
                "No source item",
                palette.muted,
                destination.0,
                destination.1,
                destination.2,
            )
        }
        PlanActionKind::RemoveSourceAfterVerification => {
            let source = match outcome_state {
                Some(0) => (palette.success_soft, "Verified removal", palette.success),
                Some(1) => (palette.warning_soft, "Verifying", palette.warning),
                Some(2) => (palette.warning_soft, "Review", palette.warning),
                Some(3) => (palette.warning_soft, "Error", palette.warning),
                Some(4) => (palette.danger_soft, "Blocked", palette.danger),
                None => (
                    palette.warning_soft,
                    "Awaiting verification",
                    palette.warning,
                ),
                _ => unreachable!(),
            };
            (
                source.0,
                source.1,
                source.2,
                palette.success_soft,
                "Destination verified",
                palette.success,
            )
        }
        PlanActionKind::CopyToDestination | PlanActionKind::OverwriteDestination => {
            match outcome_state {
                Some(0) => (
                    palette.success_soft,
                    "Verified",
                    palette.success,
                    palette.success_soft,
                    "Transferred",
                    palette.success,
                ),
                Some(1) => (
                    palette.success_soft,
                    "Source ready",
                    palette.success,
                    palette.warning_soft,
                    "Transferring",
                    palette.warning,
                ),
                Some(2) => (
                    palette.success_soft,
                    "Preserved",
                    palette.success,
                    palette.warning_soft,
                    "Review",
                    palette.warning,
                ),
                Some(3) => (
                    palette.success_soft,
                    "Preserved",
                    palette.success,
                    palette.warning_soft,
                    "Error",
                    palette.warning,
                ),
                Some(4) => (
                    palette.success_soft,
                    "Preserved",
                    palette.success,
                    palette.danger_soft,
                    "Blocked",
                    palette.danger,
                ),
                None => (
                    palette.success_soft,
                    "Source ready",
                    palette.success,
                    palette.elevated,
                    "Planned",
                    palette.muted,
                ),
                _ => unreachable!(),
            }
        }
    }
}

fn draw_transfer_file_cell(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    path: &str,
    tooltip: Option<&str>,
    fill: egui::Color32,
    status: &str,
    status_color: egui::Color32,
) {
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(7), fill);
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same(7),
        egui::Stroke::new(1.0, status_color),
        egui::StrokeKind::Inside,
    );

    let content_rect = rect.shrink2(egui::vec2(10.0, 5.0));
    let status_width = (content_rect.width() * 0.34).clamp(44.0, 116.0);
    let path_width = (content_rect.width() - status_width - ui.spacing().item_spacing.x).max(1.0);
    let path_rect = egui::Rect::from_min_size(
        content_rect.left_top(),
        egui::vec2(path_width, content_rect.height()),
    );
    let status_rect = egui::Rect::from_min_size(
        egui::pos2(
            path_rect.right() + ui.spacing().item_spacing.x,
            content_rect.top(),
        ),
        egui::vec2(status_width, content_rect.height()),
    );
    let response = add_transfer_widget(
        ui,
        path_rect,
        egui::Layout::left_to_right(egui::Align::Center),
        egui::Label::new(egui::RichText::new(path).small().monospace())
            .halign(egui::Align::Min)
            .truncate(),
    );
    add_transfer_widget(
        ui,
        status_rect,
        egui::Layout::right_to_left(egui::Align::Center),
        egui::Label::new(egui::RichText::new(status).small().color(status_color))
            .halign(egui::Align::Max)
            .truncate(),
    );
    if let Some(tooltip) = tooltip {
        response.on_hover_text(tooltip);
    }
}

fn draw_transfer_direction_cell(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    glyph: &str,
    direction: &str,
    action: &str,
    detail: &str,
    color: egui::Color32,
    palette: &BrandTheme,
) {
    let first_line_height = 20.0_f32.min(rect.height());
    let glyph_width = 20.0_f32.min(rect.width());
    let glyph_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left(), rect.top()),
        egui::vec2(glyph_width, first_line_height),
    );
    let direction_rect = egui::Rect::from_min_size(
        egui::pos2(glyph_rect.right() + ui.spacing().item_spacing.x, rect.top()),
        egui::vec2(
            (rect.right() - glyph_rect.right() - ui.spacing().item_spacing.x).max(1.0),
            first_line_height,
        ),
    );
    let detail_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left(), rect.top() + first_line_height + 2.0),
        egui::vec2(
            rect.width(),
            (rect.height() - first_line_height - 2.0).max(1.0),
        ),
    );
    add_transfer_widget(
        ui,
        glyph_rect,
        egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
        egui::Label::new(egui::RichText::new(glyph).size(18.0).strong().color(color))
            .halign(egui::Align::Center),
    );
    add_transfer_widget(
        ui,
        direction_rect,
        egui::Layout::left_to_right(egui::Align::Center),
        egui::Label::new(egui::RichText::new(direction).small().strong().color(color))
            .halign(egui::Align::Min)
            .truncate(),
    );
    add_transfer_widget(
        ui,
        detail_rect,
        egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
        egui::Label::new(
            egui::RichText::new(format!("{action} · {detail}"))
                .small()
                .color(palette.muted),
        )
        .halign(egui::Align::Center)
        .truncate(),
    );
}

fn mapped_peers(profile: &SyncProfile) -> (&Peer, &Peer) {
    match profile.mode() {
        SyncMode::OneWay => match profile.source() {
            OneWaySource::PeerA => (profile.peer_a(), profile.peer_b()),
            OneWaySource::PeerB => (profile.peer_b(), profile.peer_a()),
        },
        SyncMode::Mirror => (profile.peer_a(), profile.peer_b()),
    }
}

fn analysis_has_unresolved_items(analysis: &FreshAnalysis) -> bool {
    analysis
        .source_inventory()
        .items()
        .iter()
        .chain(analysis.destination_inventory().items())
        .any(|item| item.outcome() == AnalysisOutcome::Unsupported)
}

fn review_is_green(review: &PlanReviewState) -> bool {
    if review.error.is_some() {
        return false;
    }
    let Some(analysis) = review.analysis.as_ref() else {
        return false;
    };
    let precheck_ready = review
        .precheck
        .as_ref()
        .is_some_and(PrecheckResult::can_execute);
    let conflicts_pending = review
        .conflicts
        .as_ref()
        .is_some_and(|conflicts| !conflicts.review.entries().is_empty());
    let stronger_required = review
        .precheck
        .as_ref()
        .is_some_and(PrecheckResult::requires_stronger_confirmation);
    let stronger_confirmation = review
        .precheck
        .as_ref()
        .is_some_and(|precheck| stronger_confirmation_satisfied(review, precheck));
    precheck_ready
        && !analysis_has_unresolved_items(analysis)
        && !conflicts_pending
        && (!stronger_required || stronger_confirmation)
}

fn stronger_confirmation_satisfied(review: &PlanReviewState, precheck: &PrecheckResult) -> bool {
    let typed_path = review.stronger_confirmation_path.trim();
    precheck
        .warnings()
        .iter()
        .filter(|warning| warning.requires_stronger_confirmation())
        .all(|warning| warning.source().display().to_string() == typed_path)
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn map_storage_error(error: syncplus_core::StorageError) -> UiValidationError {
    match error {
        syncplus_core::StorageError::DuplicateEndpointPair => {
            UiValidationError::DuplicateEndpointPair
        }
        syncplus_core::StorageError::ConcurrentProfileUpdate => {
            UiValidationError::ProfileChangedDuringEdit
        }
        syncplus_core::StorageError::ScheduleRequiresAdvanced => {
            UiValidationError::ScheduleRequiresAdvanced
        }
        other => UiValidationError::Core(other.to_string()),
    }
}

fn map_profile_mode_error(error: syncplus_core::ProcessSpecError) -> UiValidationError {
    match error {
        syncplus_core::ProcessSpecError::AdvancedModeRequired {
            option: "Permanent Removal",
        } => UiValidationError::PermanentRemovalRequiresAdvanced,
        syncplus_core::ProcessSpecError::AdvancedModeRequired {
            option: "Destination Cleanup",
        } => UiValidationError::DestinationCleanupRequiresAdvanced,
        syncplus_core::ProcessSpecError::AdvancedModeRequired { option } => {
            UiValidationError::Core(format!("Advanced Mode is required for {option}."))
        }
        other => UiValidationError::Core(other.to_string()),
    }
}

fn execute_manual_run(
    run_id: RunId,
    profile: SyncProfile,
    expected: ConfirmedPlan,
    cancel: Arc<AtomicBool>,
) -> Result<RunReport, String> {
    let database_path = RunEvidenceStore::canonical_path().map_err(|error| error.to_string())?;
    let data_home = database_path
        .parent()
        .and_then(|path| path.parent())
        .ok_or_else(|| "canonical database has no XDG data parent".to_owned())?
        .to_path_buf();
    let recovery_method =
        if profile.options().deletion_method == Some(DeletionMethod::PermanentRemoval) {
            RecoveryMethod::permanent_removal()
        } else {
            RecoveryMethod::native_trash(data_home)
        };
    let workflow = syncplus_core::RunWorkflow::new(recovery_method);
    let mut store = RunEvidenceStore::open_canonical().map_err(|error| error.to_string())?;
    workflow
        .execute(
            run_id,
            &profile,
            &LocalPrecheckProbe::default(),
            move |fresh| fresh == &expected,
            &mut store,
            move || cancel.load(Ordering::Acquire),
        )
        .map_err(|error| error.to_string())
}

impl eframe::App for SyncPlusApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.tick_while_running(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let context = ui.ctx().clone();
        if self.exit_requested {
            return;
        }
        if self.pending_folder_check && self.active_analysis.is_none() {
            self.pending_folder_check = false;
            if let Err(error) = self.start_folder_check(&context) {
                self.folder_gate = FolderGate::Blocked;
                self.status = format_form_validation_diagnostic(&self.form, &error);
            }
        }
        self.apply_theme(ui.ctx());
        if let Err(error) = self.refresh_run_reports() {
            self.status = format!("Run Reports are unavailable: {error}");
        }
        let palette = ui_palette(ui);
        egui::Panel::left("workspace-sidebar")
            .resizable(true)
            .default_size(250.0)
            .min_size(220.0)
            .max_size(300.0)
            .frame(
                egui::Frame::new()
                    .fill(palette.canvas)
                    .inner_margin(egui::Margin::symmetric(14, 8)),
            )
            .show(ui, |ui| {
                let sidebar_actions_height = 78.0;
                let sidebar_content_height =
                    (ui.available_height() - sidebar_actions_height).max(1.0);
                egui::ScrollArea::vertical()
                    .id_salt("workspace-sidebar-content")
                    .auto_shrink([false, false])
                    .max_height(sidebar_content_height)
                    .show(ui, |ui| {
                        ui.set_min_height(sidebar_content_height);
                        self.draw_sidebar(ui);
                    });
                ui.add_space(6.0);
                self.draw_sidebar_actions(ui, &context);
            });
        egui::CentralPanel::default().show(ui, |ui| self.draw_central_content(ui));
        self.draw_quit_dialog(&context);
        self.resolve_pending_folder_pick(frame);
    }
}

impl SyncPlusApp {
    fn draw_central_content(&mut self, ui: &mut egui::Ui) {
        if self.view != AppView::Sync {
            self.draw_activity_dialog(ui);
        }
        match self.view {
            AppView::Welcome => self.draw_welcome(ui),
            AppView::Profiles => self.draw_profiles_page(ui),
            AppView::Settings => self.draw_settings_page(ui),
            AppView::Wizard => self.draw_wizard(ui),
            AppView::Help => self.draw_help_page(ui),
            AppView::Sync => {
                egui::ScrollArea::vertical()
                    .id_salt("central-content")
                    .show(ui, |ui| {
                        self.draw_missed_schedule_notices(ui);
                        self.draw_scheduler_events(ui);
                        self.draw_fresh_analysis_banner(ui);
                        if self.workspace_tab == WorkspaceTab::Review {
                            let should_auto_analyze = self.review.is_none()
                                && self.active_analysis.is_none()
                                && self.folder_gate.dry_run_enabled();
                            if should_auto_analyze && let Err(error) = self.start_analysis(ui.ctx())
                            {
                                self.status = format_form_validation_diagnostic(&self.form, &error);
                            }
                            let (request_analyze, request_start) =
                                self.draw_review_action_header(ui);
                            let palette = ui_palette(ui);
                            workspace::draw_tab_bar(ui, &mut self.workspace_tab, palette);
                            ui.add_space(8.0);
                            self.draw_review(ui, request_analyze, request_start);
                        } else if self.active_manual_run.is_none() && self.active_analysis.is_none()
                        {
                            self.draw_profile_form(ui);
                        } else {
                            let palette = ui_palette(ui);
                            self.draw_activity_dialog(ui);
                            let tab_changed =
                                workspace::draw_tab_bar(ui, &mut self.workspace_tab, palette);
                            if tab_changed && self.workspace_tab == WorkspaceTab::Review {
                                self.refresh_review_on_entry(ui.ctx());
                            }
                            ui.add_space(8.0);
                        }
                    });
            }
        }
        self.draw_notification_popup(ui.ctx());
    }

    fn draw_help_page(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("help-support")
            .show(ui, |ui| {
                let available_width = ui.available_width();
                let content_width = available_width.min(1120.0);
                ui.horizontal(|ui| {
                    ui.add_space(((available_width - content_width) / 2.0).max(0.0));
                    ui.vertical(|ui| {
                        ui.set_width(content_width);
                        ui.add_space(28.0);
                        card_frame(ui).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    section_intro(
                                        ui,
                                        "Support centre",
                                        "Help & Support",
                                        "A clear route through setup, synchronization, and recovery.",
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Min),
                                    |ui| {
                                        info_badge(ui, &format!("{} guides", help_topics().len()));
                                    },
                                );
                            });
                            ui.add_space(14.0);
                            inset_frame(ui).show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    status_dot(ui, ui_palette(ui).primary);
                                    ui.label(egui::RichText::new("Safety promise").strong());
                                    ui.label(egui::RichText::new(
                                        "Every guide explains the next safe action. Help informs decisions; it never bypasses a safety gate.",
                                    ).color(ui_palette(ui).muted));
                                });
                            });
                        });
                        ui.add_space(8.0);
                        draw_help(ui, &mut self.help_topic);
                        ui.add_space(16.0);
                    });
                });
            });
    }
}

fn report_action_trash_button(ui: &mut egui::Ui) -> egui::Response {
    let palette = ui_palette(ui);
    let response = ui.add(
        egui::Button::new(egui::RichText::new(""))
            .min_size(egui::vec2(theme::FIELD_HEIGHT, theme::FIELD_HEIGHT))
            .fill(palette.danger_soft)
            .stroke(egui::Stroke::new(1.0, palette.danger)),
    );
    let rect = response.rect.shrink(10.0);
    let stroke = egui::Stroke::new(1.6, palette.on_danger_soft);
    let painter = ui.painter();
    painter.rect_stroke(
        egui::Rect::from_min_max(
            egui::pos2(rect.left() + 2.0, rect.top() + 4.0),
            egui::pos2(rect.right() - 2.0, rect.bottom()),
        ),
        egui::CornerRadius::same(1),
        stroke,
        egui::StrokeKind::Inside,
    );
    painter.line_segment(
        [
            egui::pos2(rect.left(), rect.top() + 2.0),
            egui::pos2(rect.right(), rect.top() + 2.0),
        ],
        stroke,
    );
    painter.line_segment(
        [
            egui::pos2(rect.center().x - 3.0, rect.top()),
            egui::pos2(rect.center().x + 3.0, rect.top()),
        ],
        stroke,
    );
    response.on_hover_text("Remove this completed Run Report from SyncPlus")
}

fn draw_run_report_header(ui: &mut egui::Ui, report: &RunReport, expanded: bool) -> egui::Response {
    let palette = ui_palette(ui);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), theme::FIELD_HEIGHT),
        egui::Sense::click(),
    );
    ui.painter().rect_filled(
        rect,
        egui::CornerRadius::same(8),
        if expanded {
            palette.primary_soft
        } else {
            palette.field
        },
    );
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same(8),
        egui::Stroke::new(
            1.0,
            if expanded {
                palette.primary
            } else {
                palette.border_subtle
            },
        ),
        egui::StrokeKind::Inside,
    );

    let content_rect = rect.shrink2(egui::vec2(12.0, 0.0));
    let gap = 8.0;
    let run_width = 60.0;
    let status_width = 112.0;
    let time_width = 190.0;
    let profile_width =
        (content_rect.width() - run_width - status_width - time_width - gap * 3.0).max(1.0);
    let row_height = content_rect.height();

    let run_rect = egui::Rect::from_min_size(content_rect.min, egui::vec2(run_width, row_height));
    let profile_rect = egui::Rect::from_min_size(
        egui::pos2(run_rect.right() + gap, content_rect.top()),
        egui::vec2(profile_width, row_height),
    );
    let status_rect = egui::Rect::from_min_size(
        egui::pos2(profile_rect.right() + gap, content_rect.top()),
        egui::vec2(status_width, row_height),
    );
    let time_rect = egui::Rect::from_min_size(
        egui::pos2(status_rect.right() + gap, content_rect.top()),
        egui::vec2(time_width, row_height),
    );

    ui.painter().vline(
        run_rect.right() + gap * 0.5,
        egui::Rangef::new(content_rect.top() + 7.0, content_rect.bottom() - 7.0),
        egui::Stroke::new(1.0, palette.border_subtle),
    );
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(run_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            ui.add_sized(
                egui::vec2(run_rect.width(), run_rect.height()),
                egui::Label::new(
                    egui::RichText::new(format!("Run {}", report.run_id().value())).strong(),
                )
                .halign(egui::Align::Min)
                .truncate(),
            );
        },
    );
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(profile_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            ui.add_sized(
                egui::vec2(profile_rect.width(), profile_rect.height()),
                egui::Label::new(egui::RichText::new(report.snapshot().profile().name()).strong())
                    .halign(egui::Align::Min)
                    .truncate(),
            );
        },
    );
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(status_rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
        |ui| {
            status_badge(
                ui,
                run_report_status_label(report.status()),
                matches!(
                    report.status(),
                    RunReportStatus::Completed | RunReportStatus::ReviewCleared
                ),
            );
        },
    );
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(time_rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
        |ui| {
            ui.label(
                egui::RichText::new(format_run_report_time(
                    report.snapshot().created_at_unix_seconds(),
                ))
                .small()
                .color(palette.muted),
            );
        },
    );
    response.on_hover_text("Expand this Sync Run report")
}

fn format_run_report_time(timestamp: i64) -> String {
    if timestamp <= 0 {
        return "Date unavailable".to_owned();
    }

    let seconds_per_day = 86_400;
    let days = timestamp / seconds_per_day;
    let day_seconds = timestamp % seconds_per_day;
    let hour = day_seconds / 3_600;
    let minute = (day_seconds % 3_600) / 60;
    let second = day_seconds % 60;
    let (year, month, day) = civil_date_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

fn civil_date_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let shifted_days = days_since_epoch + 719_468;
    let era = if shifted_days >= 0 {
        shifted_days / 146_097
    } else {
        (shifted_days - 146_096) / 146_097
    };
    let day_of_era = shifted_days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_part = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_part + 2) / 5 + 1;
    let month = month_part + if month_part < 10 { 3 } else { -9 };
    let year = year + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

fn draw_run_report_detail(
    ui: &mut egui::Ui,
    report: &RunReport,
    requested_help: &mut Option<HelpTopic>,
    review_to_clear: &mut Option<RunId>,
    pending_report_action: &mut Option<PendingReportAction>,
) {
    let palette = ui_palette(ui);
    ui.label(
        egui::RichText::new("SELECTED REPORT")
            .size(TypeRole::Eyebrow.size())
            .strong()
            .color(palette.primary),
    );
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(format!("Sync Run {}", report.run_id().value()))
                .size(TypeRole::Title.size())
                .strong(),
        );
        status_badge(
            ui,
            run_report_status_label(report.status()),
            matches!(
                report.status(),
                RunReportStatus::Completed | RunReportStatus::ReviewCleared
            ),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if matches!(
                report.status(),
                RunReportStatus::Completed | RunReportStatus::ReviewCleared
            ) && report_action_trash_button(ui).clicked()
            {
                *pending_report_action =
                    Some(PendingReportAction::RemoveCompletedReport(report.run_id()));
            }
            if report.can_mark_review_cleared()
                && ui
                    .button("I’ve reviewed this report")
                    .on_hover_text(
                        "Confirms that you have checked the report. It does not change any files.",
                    )
                    .clicked()
            {
                *review_to_clear = Some(report.run_id());
            }
        });
    });
    ui.label(
        egui::RichText::new(
            "A durable record of the frozen Profile Snapshot, actions, outcomes, and review state.",
        )
        .size(TypeRole::Body.size())
        .color(palette.muted),
    );
    ui.label(format!(
        "Profile: {} | Mode: {} | Snapshot: {}",
        report.snapshot().profile().name(),
        sync_mode_label(report.snapshot().profile().mode()),
        report.snapshot().snapshot_id().value()
    ));
    ui.label(format!(
        "Status: {} | Execution: {} | Lifecycle: {}",
        run_report_status_label(report.status()),
        run_execution_result_label_for_report(report),
        run_lifecycle_label(report.lifecycle())
    ));
    let transferred_count = report
        .items()
        .iter()
        .filter(|item| matches!(item.outcome(), ActionOutcome::Completed))
        .count();
    let failed_count = report
        .items()
        .iter()
        .filter(|item| matches!(item.outcome(), ActionOutcome::Failed(_)))
        .count();
    let review_count = report
        .items()
        .iter()
        .filter(|item| {
            !matches!(
                item.outcome(),
                ActionOutcome::Completed | ActionOutcome::Failed(_)
            )
        })
        .count();
    ui.horizontal_wrapped(|ui| {
        ui.label(format!("Transferred: {transferred_count} files"));
        ui.label(format!("Failed: {failed_count} files"));
        ui.label(format!("Needs review: {review_count} files"));
    });
    ui.label(format!(
        "Recorded actions: {} | Reports are retained until an explicit metadata action.",
        report.items().len()
    ));

    egui::CollapsingHeader::new(format!("Failed files ({failed_count})"))
        .default_open(failed_count > 0)
        .show(ui, |ui| {
            if failed_count == 0 {
                ui.label("No file actions failed in this Sync Run.");
            } else {
                for item in report
                    .items()
                    .iter()
                    .filter(|item| matches!(item.outcome(), ActionOutcome::Failed(_)))
                {
                    ui.group(|ui| draw_explainable_action(ui, item));
                }
            }
        });

    if report.status() == RunReportStatus::InProgress {
        inset_frame(ui).show(ui, |ui| {
            section_intro(
                ui,
                "Live progress",
                "Active Sync Run",
                "The latest durable action boundary remains visible while the run is active.",
            );
            draw_contextual_help_request(
                ui,
                "Progress and cancellation",
                help_topic_for_surface(HelpSurface::Progress),
                requested_help,
            );
            if let Some(item) = report
                .items()
                .iter()
                .rev()
                .find(|item| matches!(item.outcome(), ActionOutcome::InProgress))
            {
                draw_explainable_action(ui, item);
            } else {
                ui.label("The run is active, but no current action boundary has been recorded yet.");
                ui.label("The source remains protected until the next durable action boundary is written.");
            }
            ui.label("Cancellation is stateful: the latest durable phase and progress remain available while the run is cancelled, interrupted, or awaiting review.");
        });
    }

    if matches!(
        report.status(),
        RunReportStatus::Cancelled
            | RunReportStatus::Interrupted
            | RunReportStatus::RecoveryReview
            | RunReportStatus::CompletedWithReviewRequired
            | RunReportStatus::Failed
            | RunReportStatus::Blocked
    ) {
        card_frame(ui).show(ui, |ui| {
            let report_help_topic = help_topic_for_report_status(report.status());
            let review_heading = match report.status() {
                RunReportStatus::Failed => "Execution Failure Review",
                RunReportStatus::Blocked => "Precheck Blocked Review",
                _ => "Recovery Review",
            };
            let review_help_label = match report_help_topic {
                HelpTopic::ExecutionFailures => "Execution failure guidance",
                HelpTopic::PrecheckBlockers => "Precheck blocker guidance",
                _ => "Recovery guidance",
            };
            section_intro(ui, "Review required", review_heading, run_recovery_message(report.status()));
            draw_contextual_help_request(
                ui,
                review_help_label,
                report_help_topic,
                requested_help,
            );
            if let Some(reason) = report.blocked_reason() {
                let topic = help_topic_for_report_status(report.status());
                ui.label(format!(
                    "Blocker: {}",
                    format_profile_diagnostic(
                        report.snapshot().profile(),
                        None,
                        reason,
                        next_action_for_help_topic(topic),
                    )
                ));
            }
            if let Some(reconciliation) = report.reconciliation() {
                if reconciliation.findings().is_empty() {
                    ui.label("Completion Reconciliation recorded no findings.");
                } else {
                    for finding in reconciliation.findings() {
                        ui.label(format!(
                            "Reconciliation finding: {}",
                            format_profile_diagnostic(
                                report.snapshot().profile(),
                                None,
                                format!(
                                    "{}: {}",
                                    finding.relative_path().display(),
                                    finding.reason()
                                ),
                                "Keep the report open, inspect the current peer state, and run Fresh Analysis before any explicit review action.",
                            )
                        ));
                    }
                }
            }
            for item in report.items().iter().filter(|item| {
                !matches!(item.outcome(), ActionOutcome::Completed)
                    || item.journal().recovery_evidence().is_some()
            }) {
                ui.label(format!(
                    "Review item: {}",
                    format_profile_diagnostic(
                        report.snapshot().profile(),
                        Some(item.source_path()),
                        format!(
                            "{}: {}",
                            item.relative_path().display(),
                            action_outcome_label(item.outcome())
                        ),
                        "Inspect the durable action and preserved-state evidence before taking an explicit review action.",
                    )
                ));
                if let Some(evidence) = item.journal().recovery_evidence() {
                    ui.label(format!(
                        "Preserved-state evidence: source present {}, destination present {}, recovery present {}; observed sizes: source {}, destination {}.",
                        evidence.source_present(),
                        evidence.destination_present(),
                        evidence.recovery_present(),
                        evidence.source_size().map_or_else(|| "unknown".to_owned(), format_bytes),
                        evidence.destination_size().map_or_else(|| "unknown".to_owned(), format_bytes),
                    ));
                }
            }
        });
    }

    ui.collapsing(
        format!("Explainable Actions ({})", report.items().len()),
        |ui| {
            if report.items().is_empty() {
                ui.label("No action boundaries have been recorded yet.");
            }
            for item in report.items() {
                ui.group(|ui| draw_explainable_action(ui, item));
            }
        },
    );
    if !report.mirror_resolutions().is_empty() {
        ui.collapsing("Mirror resolution evidence", |ui| {
            for resolution in report.mirror_resolutions() {
                ui.label(format!(
                    "{} — {:?} — {:?} — review state {:?}",
                    resolution.relative_path().display(),
                    resolution.operation(),
                    resolution.outcome(),
                    resolution.review_state()
                ));
            }
        });
    }
}

fn draw_explainable_action(ui: &mut egui::Ui, item: &syncplus_core::RunReportItem) {
    ui.label(format!(
        "{} — {} — {}",
        item.relative_path().display(),
        plan_action_label(item.operation()),
        action_outcome_label(item.outcome())
    ));
    let planned = item.journal().plan().planned_bytes();
    let progress = item.progress_bytes();
    let progress_text = planned.map_or_else(
        || format_bytes(progress),
        |planned| format!("{} of {}", format_bytes(progress), format_bytes(planned)),
    );
    ui.label(format!(
        "Phase: {} | Progress: {} | Consequence: {}",
        item.journal().last_phase(),
        progress_text,
        item.consequence()
    ));
    ui.label(format!(
        "Source path: {} | Destination path: {}",
        item.source_path().display(),
        item.destination_path().display()
    ));
}

fn run_report_status_label(status: RunReportStatus) -> &'static str {
    chrome::run_report_status_phrase(status)
}

fn run_execution_result_label(result: RunExecutionResult) -> &'static str {
    match result {
        RunExecutionResult::NotStarted => "Not started",
        RunExecutionResult::InProgress => "In progress",
        RunExecutionResult::Succeeded => "Succeeded",
        RunExecutionResult::Failed => "Failed",
        RunExecutionResult::Cancelled => "Cancelled",
        RunExecutionResult::Interrupted => "Interrupted",
        RunExecutionResult::Blocked => "Blocked",
        RunExecutionResult::RecoveryReview => "Recovery Review",
    }
}

fn run_execution_result_label_for_report(report: &RunReport) -> &'static str {
    if report.status() == RunReportStatus::CompletedWithReviewRequired {
        "Pending review"
    } else {
        run_execution_result_label(report.execution_result())
    }
}

fn run_lifecycle_label(lifecycle: RunLifecycle) -> &'static str {
    match lifecycle {
        RunLifecycle::Open => "Open",
        RunLifecycle::ReviewRequired => "Review required",
        RunLifecycle::ReviewCleared => "Review acknowledged",
    }
}

fn sync_mode_label(mode: SyncMode) -> &'static str {
    match mode {
        SyncMode::OneWay => "One-Way Sync",
        SyncMode::Mirror => "Mirror Sync",
    }
}

fn plan_action_label(action: syncplus_core::PlanActionKind) -> &'static str {
    match action {
        syncplus_core::PlanActionKind::CopyToDestination => "Copy to destination",
        syncplus_core::PlanActionKind::OverwriteDestination => "Verified destination overwrite",
        syncplus_core::PlanActionKind::RemoveDestination => "Remove destination item",
        syncplus_core::PlanActionKind::RemoveSourceAfterVerification => "Verified source removal",
    }
}

fn action_outcome_label(outcome: &ActionOutcome) -> String {
    match outcome {
        ActionOutcome::InProgress => "In progress".to_owned(),
        ActionOutcome::Completed => "Completed".to_owned(),
        ActionOutcome::Failed(reason) => format!("Failed: {reason}"),
        ActionOutcome::Cancelled => "Cancelled; preserved for review".to_owned(),
        ActionOutcome::Interrupted => "Interrupted; preserved for review".to_owned(),
        ActionOutcome::Deferred => "Deferred for review".to_owned(),
        ActionOutcome::Unresolved(reason) => format!("Unresolved: {reason}"),
        ActionOutcome::RecoveryReview(reason) => format!("Recovery Review: {reason}"),
    }
}

fn run_recovery_message(status: RunReportStatus) -> &'static str {
    match status {
        RunReportStatus::Cancelled => {
            "Cancellation was recorded. Unfinished work remains open; affected source items remain preserved when safety cannot prove removal. Inspect the durable action evidence before taking an explicit review action."
        }
        RunReportStatus::Interrupted => {
            "The run was interrupted by a crash, disconnect, or process stop. The last durable boundary is shown below and unresolved work requires Recovery Review."
        }
        RunReportStatus::RecoveryReview => {
            "Filesystem state crossed an uncertain boundary. The recorded source, destination, and recovery observations must be reviewed before this run can be cleared."
        }
        RunReportStatus::CompletedWithReviewRequired => {
            "Actions settled, but completion is withheld because unexplained, failed, unavailable, or otherwise unverified items remain."
        }
        RunReportStatus::Failed => {
            "At least one action failed. The report remains open so the failure, verification state, and preserved data can be reviewed."
        }
        RunReportStatus::Blocked => {
            "The run did not start because a safety precheck or scope blocker prevented mutation."
        }
        _ => "This run requires review before it can be treated as cleared.",
    }
}

fn primary_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    primary_button_enabled(ui, label, true)
}

fn primary_button_enabled(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let palette = ui_palette(ui);
    let fill = if enabled {
        palette.primary
    } else {
        palette.elevated
    };
    let text_color = if enabled {
        palette.on_primary
    } else {
        palette.muted
    };
    let response = ui.add_enabled(
        enabled,
        egui::Button::new(egui::RichText::new(label).strong().color(text_color))
            .fill(fill)
            .stroke(egui::Stroke::new(
                1.0,
                if enabled {
                    palette.primary
                } else {
                    palette.border_subtle
                },
            ))
            .corner_radius(egui::CornerRadius::same(8))
            .min_size(egui::vec2(0.0, 40.0)),
    );
    paint_focus_ring(ui, &response, palette.on_primary);
    response
}

fn secondary_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let palette = ui_palette(ui);
    let response = ui.add(
        egui::Button::new(egui::RichText::new(label).color(palette.text))
            .fill(palette.elevated)
            .stroke(egui::Stroke::new(1.0, palette.border))
            .corner_radius(egui::CornerRadius::same(8))
            .min_size(egui::vec2(0.0, 38.0)),
    );
    paint_focus_ring(ui, &response, palette.text);
    response
}

fn compact_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let palette = ui_palette(ui);
    ui.add(
        egui::Button::new(egui::RichText::new(label).color(palette.text))
            .fill(palette.surface)
            .stroke(egui::Stroke::new(1.0, palette.border))
            .corner_radius(egui::CornerRadius::same(6))
            .min_size(egui::vec2(0.0, 32.0)),
    )
}

fn sidebar_nav_button(
    ui: &mut egui::Ui,
    label: &str,
    selected: bool,
    icon: SidebarIcon,
    icon_color: egui::Color32,
) -> egui::Response {
    let palette = ui_palette(ui);
    let width = ui.available_width();
    let response = ui.add(
        egui::Button::new(
            egui::RichText::new(format!("        {label}")).color(if selected {
                palette.on_primary
            } else {
                palette.on_canvas_muted
            }),
        )
        .fill(if selected {
            palette.primary
        } else {
            egui::Color32::TRANSPARENT
        })
        .stroke(egui::Stroke::new(
            1.0,
            if selected {
                palette.primary
            } else {
                egui::Color32::TRANSPARENT
            },
        ))
        .corner_radius(egui::CornerRadius::same(8))
        .min_size(egui::vec2(width, 40.0)),
    );
    paint_sidebar_icon(ui, response.rect, icon, icon_color);
    paint_focus_ring(ui, &response, palette.text);
    response
}

fn paint_sidebar_icon(
    ui: &egui::Ui,
    button_rect: egui::Rect,
    icon: SidebarIcon,
    color: egui::Color32,
) {
    let painter = ui.painter();
    let rect = egui::Rect::from_center_size(
        egui::pos2(button_rect.left() + 22.0, button_rect.center().y),
        egui::vec2(18.0, 18.0),
    );
    let stroke = egui::Stroke::new(1.7, color);

    match icon {
        SidebarIcon::Overview => {
            let roof = [
                egui::pos2(rect.left() + 2.0, rect.top() + 8.0),
                egui::pos2(rect.center().x, rect.top() + 2.0),
                egui::pos2(rect.right() - 2.0, rect.top() + 8.0),
            ];
            painter.line(roof.to_vec(), stroke);
            painter.rect_stroke(
                egui::Rect::from_min_max(
                    egui::pos2(rect.left() + 4.0, rect.top() + 7.0),
                    egui::pos2(rect.right() - 4.0, rect.bottom() - 2.0),
                ),
                egui::CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Inside,
            );
            painter.line_segment(
                [
                    egui::pos2(rect.center().x, rect.bottom() - 2.0),
                    egui::pos2(rect.center().x, rect.bottom() - 7.0),
                ],
                stroke,
            );
        }
        SidebarIcon::Profiles => {
            painter.circle_stroke(egui::pos2(rect.center().x, rect.top() + 5.0), 2.8, stroke);
            painter.line(
                vec![
                    egui::pos2(rect.center().x - 5.0, rect.bottom() - 2.0),
                    egui::pos2(rect.center().x - 3.5, rect.bottom() - 5.0),
                    egui::pos2(rect.center().x, rect.bottom() - 6.0),
                    egui::pos2(rect.center().x + 3.5, rect.bottom() - 5.0),
                    egui::pos2(rect.center().x + 5.0, rect.bottom() - 2.0),
                ],
                stroke,
            );
            painter.circle_stroke(egui::pos2(rect.left() + 4.0, rect.top() + 8.0), 2.0, stroke);
            painter.line_segment(
                [
                    egui::pos2(rect.left() + 1.5, rect.bottom() - 2.0),
                    egui::pos2(rect.left() + 6.5, rect.bottom() - 2.0),
                ],
                stroke,
            );
        }
        SidebarIcon::SyncWorkspace => {
            painter.line_segment(
                [
                    egui::pos2(rect.left() + 1.0, rect.top() + 6.0),
                    egui::pos2(rect.right() - 2.0, rect.top() + 6.0),
                ],
                stroke,
            );
            painter.line(
                vec![
                    egui::pos2(rect.right() - 5.0, rect.top() + 3.0),
                    egui::pos2(rect.right() - 1.0, rect.top() + 6.0),
                    egui::pos2(rect.right() - 5.0, rect.top() + 9.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(rect.right() - 1.0, rect.bottom() - 6.0),
                    egui::pos2(rect.left() + 2.0, rect.bottom() - 6.0),
                ],
                stroke,
            );
            painter.line(
                vec![
                    egui::pos2(rect.left() + 5.0, rect.bottom() - 9.0),
                    egui::pos2(rect.left() + 1.0, rect.bottom() - 6.0),
                    egui::pos2(rect.left() + 5.0, rect.bottom() - 3.0),
                ],
                stroke,
            );
        }
        SidebarIcon::Settings => {
            painter.circle_stroke(rect.center(), 4.2, stroke);
            for degrees in [0.0, 60.0, 120.0, 180.0, 240.0, 300.0] {
                let radians = degrees * std::f32::consts::PI / 180.0;
                let inner = rect.center() + egui::vec2(radians.cos() * 5.2, radians.sin() * 5.2);
                let outer = rect.center() + egui::vec2(radians.cos() * 8.0, radians.sin() * 8.0);
                painter.line_segment([inner, outer], stroke);
            }
        }
        SidebarIcon::Help => {
            painter.circle_stroke(rect.center(), 7.0, stroke);
            painter.text(
                egui::pos2(rect.center().x, rect.top() + 1.0),
                egui::Align2::CENTER_TOP,
                "?",
                egui::FontId::proportional(12.0),
                color,
            );
        }
    }
}

fn sidebar_exit_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let palette = ui_palette(ui);
    let width = ui.available_width();
    let response = ui.add(
        egui::Button::new(egui::RichText::new(label).color(palette.on_canvas_muted))
            .fill(egui::Color32::TRANSPARENT)
            .stroke(egui::Stroke::new(1.0, palette.on_canvas_muted))
            .corner_radius(egui::CornerRadius::same(8))
            .min_size(egui::vec2(width, 32.0)),
    );
    paint_focus_ring(ui, &response, palette.text);
    response
}

fn recovery_review_notice_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let palette = ui_palette(ui);
    let width = ui.available_width();
    ui.add_space(12.0);
    let response = ui.add(
        egui::Button::new(
            egui::RichText::new(label)
                .small()
                .color(palette.on_danger_soft),
        )
        .fill(palette.danger_soft)
        .stroke(egui::Stroke::new(1.0, palette.danger))
        .corner_radius(egui::CornerRadius::same(8))
        .min_size(egui::vec2(width, 28.0)),
    );
    paint_focus_ring(ui, &response, palette.text);
    response
}

fn status_dot(ui: &mut egui::Ui, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.5, color);
}

fn draw_overview_activity(ui: &mut egui::Ui, activity: chrome::OverviewActivity) {
    let palette = ui_palette(ui);
    ui.columns(4, |columns| {
        for (column, (label, value)) in columns.iter_mut().zip([
            ("Files transferred", activity.files_transferred.to_string()),
            (
                "Data transferred",
                chrome::format_transferred_data(activity.bytes_transferred),
            ),
            ("Active profiles", activity.active_profiles.to_string()),
            ("Completed Sync Runs", activity.completed_runs.to_string()),
        ]) {
            egui::Frame::new()
                .fill(palette.field)
                .stroke(egui::Stroke::new(1.0, palette.border))
                .corner_radius(egui::CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(14, 12))
                .show(column, |ui| {
                    ui.label(
                        egui::RichText::new(value)
                            .size(22.0)
                            .strong()
                            .color(palette.text),
                    );
                    ui.label(egui::RichText::new(label).small().color(palette.muted));
                });
        }
    });
}

fn draw_endpoint_pair(ui: &mut egui::Ui, source: &str, destination: &str) {
    let palette = ui_palette(ui);
    ui.columns(2, |columns| {
        egui::Frame::new()
            .fill(palette.field)
            .stroke(egui::Stroke::new(1.0, palette.border))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(&mut columns[0], |ui| {
                ui.horizontal(|ui| {
                    status_dot(ui, palette.primary);
                    ui.label(egui::RichText::new("Source folder").strong());
                });
                ui.label(egui::RichText::new(source).monospace());
            });
        egui::Frame::new()
            .fill(palette.field)
            .stroke(egui::Stroke::new(1.0, palette.border))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(&mut columns[1], |ui| {
                ui.horizontal(|ui| {
                    status_dot(ui, palette.companion);
                    ui.label(egui::RichText::new("Destination folder").strong());
                });
                ui.label(egui::RichText::new(destination).monospace());
            });
    });
}

fn paint_focus_ring(ui: &egui::Ui, response: &egui::Response, _inner_color: egui::Color32) {
    if response.has_focus() {
        let palette = ui_palette(ui);
        ui.painter().rect_stroke(
            response.rect.expand(2.0),
            egui::CornerRadius::same(10),
            egui::Stroke::new(2.0, palette.primary),
            egui::StrokeKind::Outside,
        );
    }
}

fn card_frame(ui: &egui::Ui) -> egui::Frame {
    let palette = ui_palette(ui);
    egui::Frame::new()
        .fill(palette.surface)
        .stroke(egui::Stroke::new(1.0, palette.border_subtle))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(16, 14))
        .outer_margin(egui::Margin::symmetric(0, 6))
}

fn options_section(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    options_section_frame(ui).show(ui, |ui| {
        options_section_heading(ui, title);
        ui.add_space(2.0);
        option_control_style(ui);
        add_contents(ui);
    });
}

#[derive(Debug, Clone, Copy)]
enum OptionToggleTone {
    Standard,
    Recoverable,
    Irreversible,
}

fn option_toggle(
    ui: &mut egui::Ui,
    value: &mut bool,
    label: &str,
    tone: OptionToggleTone,
) -> egui::Response {
    let palette = ui_palette(ui);
    let enabled = ui.is_enabled();
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), FIELD_HEIGHT),
        egui::Sense::hover(),
    );
    let id = ui.make_persistent_id(("option-toggle", label));
    let mut response = ui.interact(rect, id, egui::Sense::click());

    if enabled && response.clicked() {
        *value = !*value;
        response.mark_changed();
        response.request_focus();
    }

    if enabled
        && response.has_focus()
        && ui.input(|input| {
            input.key_pressed(egui::Key::Space) || input.key_pressed(egui::Key::Enter)
        })
    {
        *value = !*value;
        response.mark_changed();
    }

    let on_color = match tone {
        OptionToggleTone::Standard => palette.success,
        OptionToggleTone::Recoverable => palette.warning,
        OptionToggleTone::Irreversible => palette.danger,
    };
    let track = egui::Rect::from_center_size(
        egui::pos2(rect.right() - 24.0, rect.center().y),
        egui::vec2(44.0, 24.0),
    );
    let (track_fill, track_stroke, thumb_fill) = if !enabled {
        (palette.border_subtle, palette.border, palette.muted)
    } else if *value {
        (on_color, on_color, palette.on_success)
    } else {
        (palette.elevated, palette.companion, palette.companion)
    };
    ui.painter()
        .rect_filled(track, egui::CornerRadius::same(12), track_fill);
    ui.painter().rect_stroke(
        track,
        egui::CornerRadius::same(12),
        egui::Stroke::new(1.0, track_stroke),
        egui::StrokeKind::Inside,
    );
    let thumb_x = if *value {
        track.right() - 12.0
    } else {
        track.left() + 12.0
    };
    ui.painter()
        .circle_filled(egui::pos2(thumb_x, track.center().y), 8.0, thumb_fill);
    ui.painter().text(
        rect.left_center(),
        egui::Align2::LEFT_CENTER,
        label,
        egui::TextStyle::Body.resolve(ui.style()),
        if enabled { palette.text } else { palette.muted },
    );
    ui.painter().text(
        egui::pos2(track.left() - 10.0, track.center().y),
        egui::Align2::RIGHT_CENTER,
        if *value { "On" } else { "Off" },
        egui::TextStyle::Body.resolve(ui.style()),
        if *value && enabled {
            on_color
        } else {
            palette.muted
        },
    );
    if response.has_focus() {
        ui.painter().rect_stroke(
            track.expand(3.0),
            egui::CornerRadius::same(15),
            egui::Stroke::new(2.0, palette.primary),
            egui::StrokeKind::Outside,
        );
    }

    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, enabled, *value, label)
    });
    response.on_hover_text(format!(
        "{label}: {}. Click or press Space to change.",
        if *value { "On" } else { "Off" }
    ))
}

fn option_control_style(ui: &mut egui::Ui) {
    let palette = ui_palette(ui);
    let widgets = &mut ui.style_mut().visuals.widgets;
    widgets.noninteractive.bg_stroke = egui::Stroke::new(1.25, palette.border);
    widgets.noninteractive.fg_stroke = egui::Stroke::new(1.25, palette.muted);
    widgets.inactive.bg_stroke = egui::Stroke::new(1.5, palette.companion);
    widgets.inactive.fg_stroke = egui::Stroke::new(1.5, palette.primary);
    widgets.hovered.bg_stroke = egui::Stroke::new(1.5, palette.primary);
    widgets.hovered.fg_stroke = egui::Stroke::new(1.75, palette.primary);
    widgets.active.bg_stroke = egui::Stroke::new(1.5, palette.primary);
    widgets.active.fg_stroke = egui::Stroke::new(2.0, palette.primary);
    widgets.open.bg_stroke = egui::Stroke::new(1.5, palette.primary);
    widgets.open.fg_stroke = egui::Stroke::new(1.75, palette.primary);
}

fn options_section_frame(ui: &egui::Ui) -> egui::Frame {
    let palette = ui_palette(ui);
    egui::Frame::new()
        .fill(palette.elevated)
        .stroke(egui::Stroke::new(1.0, palette.border))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(14, 10))
        .outer_margin(egui::Margin::symmetric(0, 6))
}

fn options_section_heading(ui: &mut egui::Ui, title: &str) {
    let palette = ui_palette(ui);
    let height = 26.0;
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    let galley = ui.painter().layout_no_wrap(
        title.to_owned(),
        egui::FontId::proportional(15.0),
        palette.companion,
    );
    let title_half_width = galley.size().x / 2.0;
    let line_gap = 10.0;
    let center = rect.center();
    let line_y = center.y;
    let line_stroke = egui::Stroke::new(1.0, palette.border);
    let left_line_end = center.x - title_half_width - line_gap;
    let right_line_start = center.x + title_half_width + line_gap;
    if left_line_end > rect.left() {
        ui.painter()
            .hline(rect.left()..=left_line_end, line_y, line_stroke);
    }
    if right_line_start < rect.right() {
        ui.painter()
            .hline(right_line_start..=rect.right(), line_y, line_stroke);
    }
    ui.painter().galley(
        egui::pos2(
            center.x - title_half_width,
            center.y - galley.size().y / 2.0,
        ),
        galley,
        palette.companion,
    );
}

fn inset_frame(ui: &egui::Ui) -> egui::Frame {
    let palette = ui_palette(ui);
    egui::Frame::new()
        .fill(palette.elevated)
        .stroke(egui::Stroke::new(1.0, palette.border_subtle))
        .corner_radius(egui::CornerRadius::same(9))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .outer_margin(egui::Margin::symmetric(0, 4))
}

fn full_width_inset_frame(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    let content_width = (ui.available_width() - 24.0).max(0.0);
    inset_frame(ui).show(ui, |ui| {
        ui.set_min_width(content_width);
        add_contents(ui);
    });
}

fn section_intro(ui: &mut egui::Ui, eyebrow: &str, title: &str, description: &str) {
    let palette = ui_palette(ui);
    ui.label(
        egui::RichText::new(eyebrow.to_uppercase())
            .size(TypeRole::Eyebrow.size())
            .strong()
            .color(palette.primary),
    );
    ui.label(
        egui::RichText::new(title)
            .size(TypeRole::Title.size())
            .strong(),
    );
    ui.label(
        egui::RichText::new(description)
            .size(TypeRole::Body.size())
            .color(palette.muted),
    );
}

fn status_badge(ui: &mut egui::Ui, label: &str, positive: bool) {
    let palette = ui_palette(ui);
    let fill = if positive {
        palette.success_soft
    } else {
        palette.danger_soft
    };
    let text = if positive {
        palette.success
    } else {
        palette.danger
    };
    egui::Frame::new()
        .fill(fill)
        .corner_radius(egui::CornerRadius::same(7))
        .inner_margin(egui::Margin::symmetric(9, 5))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(label).small().strong().color(text));
        });
}

fn active_mode_badge(ui: &mut egui::Ui, mode: ApplicationMode) {
    let label = format!("Active mode: {}", mode_label(mode));
    status_badge(ui, &label, true);
}

fn info_badge(ui: &mut egui::Ui, label: &str) {
    let palette = ui_palette(ui);
    egui::Frame::new()
        .fill(palette.elevated)
        .stroke(egui::Stroke::new(1.0, palette.companion))
        .corner_radius(egui::CornerRadius::same(7))
        .inner_margin(egui::Margin::symmetric(9, 5))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(label)
                    .small()
                    .strong()
                    .color(palette.companion),
            );
        });
}

fn endpoint_summary(endpoint: &EndpointForm) -> String {
    match endpoint.kind {
        EndpointKind::Local => {
            if endpoint.local_path.trim().is_empty() {
                "Not selected".to_owned()
            } else {
                endpoint.local_path.trim().to_owned()
            }
        }
        EndpointKind::Ssh => {
            if endpoint.server.trim().is_empty()
                || endpoint.username.trim().is_empty()
                || endpoint.remote_path.trim().is_empty()
            {
                "SSH peer not fully configured".to_owned()
            } else {
                format!(
                    "{}@{}:{}{}",
                    endpoint.username.trim(),
                    endpoint.server.trim(),
                    endpoint.port.trim(),
                    endpoint.remote_path.trim()
                )
            }
        }
    }
}

fn endpoint_form_label(ui: &mut egui::Ui, label: &str) {
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(112.0, ui.spacing().interact_size.y),
        egui::Sense::hover(),
    );
    ui.painter().text(
        rect.left_center(),
        egui::Align2::LEFT_CENTER,
        label,
        egui::TextStyle::Body.resolve(ui.style()),
        ui.visuals().text_color(),
    );
}

fn draw_method_card(ui: &mut egui::Ui, selected: bool, title: &str, caption: &str) -> bool {
    let palette = ui_palette(ui);
    let fill = if selected {
        palette.primary_soft
    } else {
        palette.surface
    };
    let stroke = if selected {
        palette.primary
    } else {
        palette.border
    };
    let inner =
        egui::Frame::new()
            .fill(fill)
            .stroke(egui::Stroke::new(if selected { 1.5 } else { 1.0 }, stroke))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_min_height(64.0);
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                    ui.painter().circle_stroke(
                        rect.center(),
                        8.0,
                        egui::Stroke::new(
                            1.5,
                            if selected {
                                palette.primary
                            } else {
                                palette.border
                            },
                        ),
                    );
                    if selected {
                        ui.painter()
                            .circle_filled(rect.center(), 4.5, palette.primary);
                    }
                    ui.add_space(8.0);
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(title).size(15.0).strong().color(
                            if selected {
                                palette.primary
                            } else {
                                palette.text
                            },
                        ));
                        ui.label(egui::RichText::new(caption).small().color(palette.muted));
                    });
                });
            });
    inner.response.interact(egui::Sense::click()).clicked()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FolderPickerAction {
    None,
    Browse,
    Retry,
    CreateDestination,
}

fn draw_simple_folder_picker(
    ui: &mut egui::Ui,
    title: &str,
    endpoint: &mut EndpointForm,
    error: Option<&str>,
    retry_enabled: bool,
    offer_create: bool,
    display_mode: ApplicationMode,
) -> FolderPickerAction {
    let palette = ui_palette(ui);
    let mut action = FolderPickerAction::None;
    let errored = error.is_some();
    egui::Frame::new()
        .fill(if errored {
            palette.danger_soft
        } else {
            palette.elevated
        })
        .stroke(egui::Stroke::new(
            if errored { 2.0 } else { 1.0 },
            if errored {
                palette.danger
            } else {
                palette.border_subtle
            },
        ))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(title)
                    .size(14.0)
                    .strong()
                    .color(if errored {
                        palette.on_danger_soft
                    } else {
                        palette.text
                    }),
            );
            ui.horizontal(|ui| {
                ui.radio_value(&mut endpoint.kind, EndpointKind::Local, "This computer");
                ui.radio_value(&mut endpoint.kind, EndpointKind::Ssh, "SSH peer");
            });
            match endpoint.kind {
                EndpointKind::Local => {
                    ui.horizontal(|ui| {
                        let browse_width = 84.0;
                        let field_width =
                            (ui.available_width() - browse_width - ui.spacing().item_spacing.x)
                                .max(80.0);
                        ui.add_sized(
                            egui::vec2(field_width, theme::FIELD_HEIGHT),
                            singleline_edit(&mut endpoint.local_path).hint_text("Select a folder"),
                        );
                        if compact_button(ui, "Browse").clicked() {
                            action = FolderPickerAction::Browse;
                        }
                    });
                }
                EndpointKind::Ssh => {
                    draw_compact_ssh_fields(ui, endpoint, display_mode);
                }
            }
            if let Some(message) = error {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(message)
                        .small()
                        .color(palette.on_danger_soft),
                );
                let retry = ui
                    .add_enabled(
                        retry_enabled,
                        egui::Button::new(egui::RichText::new("Retry").color(if retry_enabled {
                            palette.on_danger_soft
                        } else {
                            palette.muted
                        }))
                        .fill(palette.surface)
                        .stroke(egui::Stroke::new(1.0, palette.danger))
                        .corner_radius(egui::CornerRadius::same(6))
                        .min_size(egui::vec2(0.0, 32.0)),
                    )
                    .on_hover_text(workspace::RETRY_HINT);
                if retry.clicked() {
                    action = FolderPickerAction::Retry;
                }
                if offer_create {
                    let create = ui
                        .add_enabled(
                            retry_enabled,
                            egui::Button::new("Create destination folder")
                                .fill(palette.surface)
                                .stroke(egui::Stroke::new(1.0, palette.border_subtle))
                                .corner_radius(egui::CornerRadius::same(6))
                                .min_size(egui::vec2(0.0, 32.0)),
                        )
                        .on_hover_text(
                            "Create only the exact destination path shown above, then recheck it.",
                        );
                    if create.clicked() {
                        action = FolderPickerAction::CreateDestination;
                    }
                }
            }
        });
    action
}

fn draw_compact_ssh_fields(
    ui: &mut egui::Ui,
    endpoint: &mut EndpointForm,
    display_mode: ApplicationMode,
) {
    ui.horizontal(|ui| {
        ui.label("Server");
        add_singleline(
            ui,
            &mut endpoint.server,
            (ui.available_width() * 0.55).max(80.0),
        );
        ui.label("User");
        add_singleline(ui, &mut endpoint.username, ui.available_width());
    });
    if display_mode == ApplicationMode::Advanced {
        ui.horizontal(|ui| {
            ui.label("Port");
            add_singleline(ui, &mut endpoint.port, 56.0);
            ui.label("Folder");
            add_singleline(ui, &mut endpoint.remote_path, ui.available_width());
        });
    } else {
        ui.horizontal(|ui| {
            ui.label("Folder");
            add_singleline(ui, &mut endpoint.remote_path, ui.available_width());
        });
    }
    ui.horizontal_wrapped(|ui| {
        ui.radio_value(&mut endpoint.authentication, AuthenticationForm::Key, "Key");
        ui.radio_value(
            &mut endpoint.authentication,
            AuthenticationForm::Agent,
            "Agent",
        );
        ui.radio_value(
            &mut endpoint.authentication,
            AuthenticationForm::InteractivePassword,
            "Password",
        );
        ui.radio_value(
            &mut endpoint.authentication,
            AuthenticationForm::SavedPassword,
            "Keyring",
        );
    });
    match endpoint.authentication {
        AuthenticationForm::Key => {
            ui.add_sized(
                egui::vec2(ui.available_width(), theme::FIELD_HEIGHT),
                singleline_edit(&mut endpoint.identity).hint_text(
                    if display_mode == ApplicationMode::Simple {
                        "SSH key file"
                    } else {
                        "Identity file"
                    },
                ),
            );
        }
        AuthenticationForm::SavedPassword => {
            ui.add_sized(
                egui::vec2(ui.available_width(), theme::FIELD_HEIGHT),
                singleline_edit(&mut endpoint.secret_reference).hint_text("Keyring reference"),
            );
        }
        AuthenticationForm::NeedsConfiguration => {
            ui.label("Choose an approved authentication method before saving.");
        }
        AuthenticationForm::Agent | AuthenticationForm::InteractivePassword => {}
    }
}

fn draw_progress_chip(ui: &mut egui::Ui, label: &str, value: &str) {
    let palette = ui_palette(ui);
    egui::Frame::new()
        .fill(palette.field)
        .stroke(egui::Stroke::new(1.0, palette.border_subtle))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(label).small().color(palette.muted));
            ui.label(egui::RichText::new(value).strong());
        });
}

fn draw_endpoint(
    ui: &mut egui::Ui,
    title: &str,
    endpoint: &mut EndpointForm,
    display_mode: ApplicationMode,
    approved_fingerprint: Option<&str>,
) -> bool {
    let mut browsed = false;
    inset_frame(ui).show(ui, |ui| {
        ui.label(egui::RichText::new(title).heading().strong());
        ui.label(egui::RichText::new("A named endpoint keeps the sync scope explicit and reviewable.").color(ui_palette(ui).muted));
        ui.horizontal(|ui| {
            endpoint_form_label(ui, "Display name");
            let width = ui.available_width();
            add_singleline(ui, &mut endpoint.name, width);
        });
        ui.horizontal(|ui| {
            endpoint_form_label(ui, "Endpoint type");
            ui.radio_value(&mut endpoint.kind, EndpointKind::Local, "Local folder");
            ui.radio_value(&mut endpoint.kind, EndpointKind::Ssh, "SSH peer");
        });
        match endpoint.kind {
            EndpointKind::Local => {
                ui.horizontal(|ui| {
                    endpoint_form_label(ui, "Folder");
                    let browse_width = 106.0;
                    let field_width = (ui.available_width()
                        - browse_width
                        - ui.spacing().item_spacing.x)
                        .max(180.0);
                    add_singleline(ui, &mut endpoint.local_path, field_width);
                    if secondary_button(ui, "Browse…").clicked() {
                        browsed = true;
                    }
                });
                ui.label("The folder is passed as a validated path argument; no shell command is accepted.");
            }
            EndpointKind::Ssh => {
                ui.horizontal(|ui| {
                    endpoint_form_label(ui, "Server");
                    add_singleline(ui, &mut endpoint.server, ui.available_width());
                });
                ui.horizontal(|ui| {
                    endpoint_form_label(ui, "Username");
                    add_singleline(ui, &mut endpoint.username, ui.available_width());
                });
                if display_mode == ApplicationMode::Advanced {
                    ui.horizontal(|ui| {
                        endpoint_form_label(ui, "Port");
                        add_singleline(ui, &mut endpoint.port, 100.0);
                    });
                }
                ui.horizontal(|ui| {
                    endpoint_form_label(ui, "Remote folder");
                    let width = ui.available_width();
                    add_singleline(ui, &mut endpoint.remote_path, width);
                });
                if display_mode == ApplicationMode::Advanced {
                    ui.label(
                        "SSH host identity is checked by the core preflight before any mutation.",
                    );
                    ui.label(format!(
                        "Host identity: {}:{} · checked before each run.",
                        endpoint.server.trim(),
                        endpoint.port.trim()
                    ));
                    ui.label(format!(
                        "Approved fingerprint: {}",
                        approved_fingerprint.unwrap_or("none stored; interactive approval required")
                    ));
                    ui.label(
                        "A new or changed fingerprint blocks the run and remains visible for interactive review; it is never trusted automatically.",
                    );
                }
                ui.horizontal(|ui| {
                    endpoint_form_label(ui, "Authentication");
                    ui.radio_value(
                        &mut endpoint.authentication,
                        AuthenticationForm::Key,
                        if display_mode == ApplicationMode::Simple {
                            "SSH key"
                        } else {
                            "Identity file"
                        },
                    );
                    ui.radio_value(&mut endpoint.authentication, AuthenticationForm::Agent, "SSH agent");
                    ui.radio_value(
                        &mut endpoint.authentication,
                        AuthenticationForm::InteractivePassword,
                        "Interactive password",
                    );
                    ui.radio_value(
                        &mut endpoint.authentication,
                        AuthenticationForm::SavedPassword,
                        "Saved keyring reference",
                    );
                });
                match endpoint.authentication {
                    AuthenticationForm::Key => {
                        ui.horizontal(|ui| {
                            endpoint_form_label(
                                ui,
                                if display_mode == ApplicationMode::Simple {
                                    "SSH key file"
                                } else {
                                    "Identity file"
                                },
                            );
                            add_singleline(ui, &mut endpoint.identity, ui.available_width());
                        });
                    }
                    AuthenticationForm::SavedPassword => {
                        ui.horizontal(|ui| {
                            endpoint_form_label(ui, "Keyring reference");
                            add_singleline(
                                ui,
                                &mut endpoint.secret_reference,
                                ui.available_width(),
                            );
                        });
                        ui.label("Only the nonsecret reference is saved. Passwords and passphrases stay in the desktop keyring.");
                    }
                    AuthenticationForm::Agent | AuthenticationForm::InteractivePassword => {}
                    AuthenticationForm::NeedsConfiguration => {
                        ui.label("Authentication was cleared from this clone. Choose an approved method before saving.");
                    }
                }
            }
        }
    });
    browsed
}

fn approved_ssh_fingerprint(store: &RunEvidenceStore, endpoint: &EndpointForm) -> Option<String> {
    let peer = endpoint.build("SSH endpoint").ok()?;
    let ssh_peer = peer.ssh_peer()?;
    store
        .load_ssh_host_fingerprint(&syncplus_core::SshHost::from_peer(ssh_peer))
        .ok()
        .flatten()
        .map(|fingerprint| fingerprint.to_string())
}

fn mode_label(mode: ApplicationMode) -> &'static str {
    match mode {
        ApplicationMode::Simple => "Simple Mode",
        ApplicationMode::Advanced => "Advanced Mode",
    }
}

fn draw_contextual_help_link(
    ui: &mut egui::Ui,
    label: &str,
    topic: HelpTopic,
    selected_topic: &mut HelpTopic,
) {
    if help_link_clicked(ui, label, topic) {
        *selected_topic = topic;
    }
}

fn draw_contextual_help_request(
    ui: &mut egui::Ui,
    label: &str,
    topic: HelpTopic,
    requested_topic: &mut Option<HelpTopic>,
) {
    if help_link_clicked(ui, label, topic) {
        *requested_topic = Some(topic);
    }
}

fn help_link_clicked(ui: &mut egui::Ui, label: &str, topic: HelpTopic) -> bool {
    secondary_button(ui, &format!("Help: {label}"))
        .on_hover_text(format!("Open {} guidance", topic.label()))
        .clicked()
}

fn draw_help(ui: &mut egui::Ui, selected_topic: &mut HelpTopic) {
    let content_width = ui.available_width();
    let navigation_width = 270.0_f32.min((content_width * 0.32).max(230.0));
    let article_width = (content_width - navigation_width - 16.0).max(0.0);
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_width(navigation_width);
            draw_help_navigation(ui, selected_topic);
        });
        ui.add_space(16.0);
        ui.vertical(|ui| {
            ui.set_width(article_width);
            draw_help_article(ui, *selected_topic);
        });
    });
}

fn draw_help_navigation(ui: &mut egui::Ui, selected_topic: &mut HelpTopic) {
    let palette = ui_palette(ui);
    card_frame(ui).show(ui, |ui| {
        section_intro(
            ui,
            "Browse guides",
            "Support library",
            "Choose a guide by task. Start at the top if SyncPlus is new to you.",
        );
        ui.add_space(10.0);
        for (group, topics) in HELP_GROUPS {
            ui.label(
                egui::RichText::new(group.to_uppercase())
                    .small()
                    .strong()
                    .color(palette.muted),
            );
            ui.add_space(4.0);
            for topic in *topics {
                if help_topic_button(ui, *topic, *selected_topic == *topic).clicked() {
                    *selected_topic = *topic;
                }
            }
            ui.add_space(6.0);
        }
    });
}

fn help_topic_button(ui: &mut egui::Ui, topic: HelpTopic, selected: bool) -> egui::Response {
    let palette = ui_palette(ui);
    let width = ui.available_width();
    let response = ui.add(
        egui::Button::new(egui::RichText::new(format!("   {}", topic.label())).color(
            if selected {
                palette.text
            } else {
                palette.muted
            },
        ))
        .fill(if selected {
            palette.primary_soft
        } else {
            egui::Color32::TRANSPARENT
        })
        .stroke(egui::Stroke::new(
            1.0,
            if selected {
                palette.primary
            } else {
                egui::Color32::TRANSPARENT
            },
        ))
        .corner_radius(egui::CornerRadius::same(7))
        .min_size(egui::vec2(width, 34.0)),
    );
    ui.painter().circle_filled(
        egui::pos2(response.rect.left() + 12.0, response.rect.center().y),
        3.0,
        help_topic_color(topic, palette),
    );
    paint_focus_ring(ui, &response, palette.primary);
    response
}

fn help_topic_color(_topic: HelpTopic, palette: BrandTheme) -> egui::Color32 {
    palette.muted
}

fn draw_help_article(ui: &mut egui::Ui, topic: HelpTopic) {
    let palette = ui_palette(ui);
    let entry = help_entry(topic);
    let topic_color = help_topic_color(topic, palette);
    card_frame(ui).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new("GUIDE")
                        .small()
                        .strong()
                        .color(topic_color),
                );
                ui.heading(entry.title);
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                info_badge(ui, "SAFE GUIDANCE");
            });
        });
        ui.add_space(12.0);
        ui.separator();
        ui.add_space(8.0);
        help_article_section(ui, "At a glance", entry.what, topic_color);
        help_article_section(ui, "Why it matters", entry.why, palette.companion);
        help_article_section(ui, "How to use it", entry.how, palette.primary);
        help_article_section(ui, "When to use it", entry.when, palette.muted);
        help_callout(
            ui,
            "Consequences",
            entry.consequences,
            palette.danger_soft,
            palette.danger,
            palette.on_danger_soft,
        );
        help_callout(
            ui,
            "Limitations",
            entry.limitations,
            palette.warning_soft,
            palette.warning,
            palette.text,
        );
        help_callout(
            ui,
            "Next safe action",
            entry.next_action,
            palette.primary_soft,
            palette.primary,
            palette.text,
        );
    });
}

fn help_article_section(
    ui: &mut egui::Ui,
    heading: &str,
    body: &str,
    heading_color: egui::Color32,
) {
    let palette = ui_palette(ui);
    ui.label(
        egui::RichText::new(heading.to_uppercase())
            .small()
            .strong()
            .color(heading_color),
    );
    ui.add_space(3.0);
    ui.label(egui::RichText::new(body).color(palette.text));
    ui.add_space(11.0);
}

fn help_callout(
    ui: &mut egui::Ui,
    heading: &str,
    body: &str,
    fill: egui::Color32,
    border: egui::Color32,
    text: egui::Color32,
) {
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, border))
        .corner_radius(egui::CornerRadius::same(9))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .outer_margin(egui::Margin::symmetric(0, 5))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(heading.to_uppercase())
                    .small()
                    .strong()
                    .color(border),
            );
            ui.add_space(3.0);
            ui.label(egui::RichText::new(body).color(text));
        });
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    const FORBIDDEN_MAGENTA: egui::Color32 = egui::Color32::from_rgb(0xFF, 0x00, 0x99);
    const FORBIDDEN_NEON_MINT: egui::Color32 = egui::Color32::from_rgb(0x00, 0xFF, 0x85);
    const FORBIDDEN_TEAL: egui::Color32 = egui::Color32::from_rgb(0x79, 0xD2, 0xC3);

    fn app() -> SyncPlusApp {
        SyncPlusApp::new_with_store(RunEvidenceStore::open_in_memory().expect("database"))
            .expect("app")
    }

    #[test]
    fn empty_store_opens_branded_welcome_and_new_profile_starts_wizard() {
        let mut syncplus = app();
        assert_eq!(syncplus.view, AppView::Welcome);
        assert_eq!(syncplus.wizard_step, None);

        syncplus.start_new_profile();

        assert_eq!(syncplus.view, AppView::Wizard);
        assert_eq!(syncplus.wizard_step, Some(ProfileWizardStep::SyncMethod));
    }

    #[test]
    fn wizard_requires_current_step_fields_before_advancing() {
        let mut syncplus = app();
        syncplus.start_new_profile();

        assert_eq!(
            syncplus.advance_wizard_step(ProfileWizardStep::SyncMethod),
            Err(UiValidationError::EmptyProfileName)
        );
        assert_eq!(syncplus.wizard_step, Some(ProfileWizardStep::SyncMethod));

        syncplus.form.name = "Documents backup".to_owned();
        assert!(
            syncplus
                .advance_wizard_step(ProfileWizardStep::SyncMethod)
                .is_ok()
        );
        assert_eq!(
            syncplus.wizard_step,
            Some(ProfileWizardStep::SourceEndpoint)
        );
        assert_eq!(
            syncplus.wizard_step_validation(ProfileWizardStep::SourceEndpoint),
            Err(UiValidationError::EmptyLocalPath { peer: "Source" })
        );
    }

    #[test]
    fn wizard_back_moves_to_the_previous_step_and_clears_review() {
        let mut syncplus = app();
        syncplus.start_new_profile();
        syncplus.wizard_step = Some(ProfileWizardStep::DestinationEndpoint);
        syncplus.review = Some(PlanReviewState {
            profile: SyncProfile::new(
                "Documents backup",
                Peer::new("source", PathBuf::from("/source")),
                Peer::new("destination", PathBuf::from("/destination")),
            ),
            precheck: None,
            analysis: None,
            application_mode: ApplicationMode::Simple,
            authorizations: AuthorizationSnapshot::default(),
            schedule_enabled: false,
            conflicts: None,
            error: None,
            stronger_confirmation_path: String::new(),
            confirmed: false,
            confirmed_plan: None,
        });

        syncplus.retreat_wizard_step(ProfileWizardStep::DestinationEndpoint);

        assert_eq!(
            syncplus.wizard_step,
            Some(ProfileWizardStep::SourceEndpoint)
        );
        assert!(syncplus.review.is_none());
    }

    #[test]
    fn selecting_a_saved_profile_loads_it_into_the_sync_workspace() {
        let mut syncplus = app();
        let profile = SyncProfile::new(
            "Documents backup",
            Peer::new("source", PathBuf::from("/source")),
            Peer::new("destination", PathBuf::from("/destination")),
        );
        let persisted = syncplus.store.create_profile(&profile).expect("profile");
        syncplus.profiles = syncplus.store.list_profiles().expect("profiles");

        syncplus.select_profile(persisted.id());

        assert_eq!(syncplus.view, AppView::Sync);
        assert_eq!(syncplus.form.id, Some(persisted.id()));
        assert_eq!(syncplus.form.name, "Documents backup");
        assert!(
            syncplus
                .status()
                .contains("Checking folders for Documents backup")
        );
    }

    #[test]
    fn help_navigation_is_separate_from_the_sync_workspace() {
        let mut syncplus = app();
        syncplus.show_help(HelpTopic::Recovery);
        assert_eq!(syncplus.view, AppView::Help);
        assert_eq!(syncplus.help_topic, HelpTopic::Recovery);

        syncplus.show_sync_workspace();
        assert_eq!(syncplus.view, AppView::Sync);
        assert_eq!(syncplus.wizard_step, None);
    }

    #[test]
    fn settings_navigation_is_available_as_a_primary_workspace_destination() {
        let mut syncplus = app();
        syncplus.show_settings();

        assert_eq!(syncplus.view, AppView::Settings);
        assert_eq!(syncplus.wizard_step, None);
    }

    #[test]
    fn synchronise_starts_with_fresh_analysis_and_never_bypasses_confirmation() {
        let (form, _source, base) = filesystem_form();
        let mut syncplus = app();
        syncplus.form = form;

        syncplus.request_synchronise();

        assert!(syncplus.review.is_some());
        assert!(syncplus.active_manual_run.is_none());
        assert!(syncplus.status().contains("Fresh Analysis completed"));

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn populated_review_uses_two_pane_transfer_browser() {
        let (form, _source, base) = filesystem_form();
        let mut syncplus = app();
        syncplus.form = form;

        syncplus.request_synchronise();
        syncplus.show_sync_workspace();
        syncplus.workspace_tab = WorkspaceTab::Review;
        let (texts, _) = painted_output_for(&mut syncplus, ThemePreference::Dark);
        let joined = texts.join("\n");

        assert!(joined.contains("Dry-run transfer map"));
        assert!(joined.contains("Source:"));
        assert!(joined.contains("Destination:"));
        assert!(joined.contains("Source → Dest."));
        assert!(joined.contains("keep.txt"));
        assert!(joined.contains("Synchronise"));
        assert!(joined.contains("Available"));
        assert!(joined.contains("Transfer"));
        assert!(!joined.contains("Ready to synchronise"));
        assert!(joined.contains("Execution Confirmation"));
        let review_header = joined
            .find("Review:")
            .expect("Review header should be painted");
        let tab_strip = joined
            .find("Synchronise")
            .expect("Synchronise tab should be painted");
        assert!(
            review_header < tab_strip,
            "Review action bar should precede the tab strip, got {joined}"
        );

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn unchanged_review_keeps_both_inventory_panes_visible() {
        let (form, _source, base) = filesystem_form();
        fs::write(base.join("destination").join("keep.txt"), b"new contents")
            .expect("matching destination file");
        let mut syncplus = app();
        syncplus.form = form;

        syncplus.request_synchronise();
        syncplus.show_sync_workspace();
        syncplus.workspace_tab = WorkspaceTab::Review;
        let (texts, _) = painted_output_for(&mut syncplus, ThemePreference::Dark);
        let joined = texts.join("\n");

        assert!(joined.contains("Dry-run transfer map"));
        assert!(joined.contains("Source"));
        assert!(joined.contains("Destination"));
        assert!(joined.contains("keep.txt"));
        assert!(joined.contains("In sync"));
        assert!(joined.contains("No change"));
        assert!(!joined.contains("No file changes are planned"));
        assert!(joined.contains("Execution Confirmation"));

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn transfer_browser_column_geometry_keeps_panes_aligned() {
        let gap = 8.0;
        let pane_width = 312.0;
        let rail_width = 112.0;
        let row_width = transfer_browser_row_width(pane_width, rail_width, gap);
        let row_rect =
            egui::Rect::from_min_size(egui::pos2(20.0, 40.0), egui::vec2(row_width, 48.0));

        let (left, rail, right) =
            transfer_browser_column_rects(row_rect, pane_width, rail_width, gap);

        assert_eq!(left.width(), pane_width);
        assert_eq!(rail.width(), rail_width);
        assert_eq!(right.width(), pane_width);
        assert_eq!(left.top(), rail.top());
        assert_eq!(rail.top(), right.top());
        assert_eq!(left.bottom(), right.bottom());
        assert_eq!(left.right() + gap, rail.left());
        assert_eq!(rail.right() + gap, right.left());
        assert_eq!(right.right(), row_rect.right());
    }

    #[test]
    fn fresh_analysis_is_dispatched_without_blocking_the_ui_thread() {
        let (form, _source, base) = filesystem_form();
        let mut syncplus = app();
        syncplus.form = form;
        let context = egui::Context::default();

        syncplus
            .start_analysis(&context)
            .expect("analysis should be dispatched");

        assert!(syncplus.active_analysis.is_some());
        assert!(syncplus.status().contains("running"));

        for _ in 0..100 {
            syncplus.poll_analysis();
            if syncplus.active_analysis.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(syncplus.active_analysis.is_none());
        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn dry_run_in_progress_dialog_is_visible_outside_the_sync_workspace() {
        let mut app = app();
        let (sender, receiver) = mpsc::channel();
        app.active_analysis = Some(ActiveAnalysis {
            receiver,
            started: Instant::now(),
            profile_name: "Test profile".to_owned(),
            source: "/mnt/elements/Charts".to_owned(),
            destination: "/home/curryman/Charts".to_owned(),
            phase: AnalysisPhase::CheckingFolders,
            kind: AnalysisKind::DryRun,
        });
        app.show_profiles();
        let (texts, _) = painted_output_for(&mut app, ThemePreference::Dark);
        let joined = texts.join("\n");
        assert!(
            joined.contains("Dry run in progress"),
            "progress dialog missing on Profiles, got {joined}"
        );
        assert!(
            joined.contains("folders are available"),
            "progress dialog missing the current phase, got {joined}"
        );
        assert!(
            joined.contains("/mnt/elements/Charts"),
            "progress dialog missing the source path, got {joined}"
        );
        assert!(
            joined.contains("No files are being changed."),
            "progress dialog must say nothing is being changed, got {joined}"
        );
        drop(sender);
    }

    #[test]
    fn opening_a_profile_folder_check_does_not_look_like_a_running_sync() {
        let mut app = app();
        let (sender, receiver) = mpsc::channel();
        app.active_analysis = Some(ActiveAnalysis {
            receiver,
            started: Instant::now(),
            profile_name: "Test profile".to_owned(),
            source: "/mnt/elements/Charts".to_owned(),
            destination: "/home/curryman/Charts".to_owned(),
            phase: AnalysisPhase::CheckingFolders,
            kind: AnalysisKind::FolderCheck,
        });
        app.show_sync_workspace();
        let (texts, _) = painted_shapes_for_size(
            &mut app,
            ThemePreference::Dark,
            false,
            Some(egui::vec2(1280.0, 800.0)),
        );
        let joined = texts.join("\n");
        assert!(
            !joined.contains("Elapsed time") && !joined.contains("Files reviewed"),
            "folder check must not look like a running job, got {joined}"
        );
        assert!(
            !joined.contains("01:"),
            "folder check must not show a leftover elapsed clock, got {joined}"
        );
        drop(sender);
    }

    #[test]
    fn missing_folders_disable_dry_run_and_synchronise() {
        let (mut form, _source, base) = filesystem_form();
        form.peer_a.local_path = base.join("unplugged-source").display().to_string();
        form.peer_b.local_path = base.join("unplugged-destination").display().to_string();
        let mut app = app();
        app.form = form;
        let context = egui::Context::default();
        app.start_folder_check(&context)
            .expect("folder check should dispatch");
        for _ in 0..200 {
            app.poll_analysis();
            if app.active_analysis.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.folder_gate, FolderGate::Blocked);
        assert!(!app.can_dry_run());
        assert!(!app.can_synchronise());
        assert!(app.reconnect_prompt.is_some());
        app.show_sync_workspace();
        let typical = Some(egui::vec2(1280.0, 720.0));
        let (texts, colors) =
            painted_shapes_for_size(&mut app, ThemePreference::Dark, false, typical);
        let joined = texts.join("\n");
        assert!(
            joined.contains("This folder is not connected"),
            "blocked folders must show an inline error on the section, got {joined}"
        );
        assert!(
            colors.contains(&BrandTheme::desktop().danger)
                && colors.contains(&BrandTheme::desktop().danger_soft),
            "blocked folder sections must glow red"
        );
        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn available_destination_parent_requires_source_folder_creation() {
        let (form, _source, base) = filesystem_form();
        let mut app = app();
        app.form = form;
        let context = egui::Context::default();
        app.start_folder_check(&context)
            .expect("folder check should dispatch");
        for _ in 0..200 {
            app.poll_analysis();
            if app.active_analysis.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.folder_gate, FolderGate::Blocked);
        assert!(app.destination_creation_required.is_some());
        assert!(!app.can_dry_run());
        assert!(!app.can_synchronise());
        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn missing_destination_offers_explicit_creation_of_exact_path() {
        let (mut form, _source, base) = filesystem_form();
        let destination = base.join("new-destination");
        fs::create_dir_all(&destination).expect("destination parent");
        form.peer_b.local_path = destination.display().to_string();
        let mut app = app();
        app.form = form;
        let context = egui::Context::default();

        app.start_folder_check(&context)
            .expect("folder check should dispatch");
        for _ in 0..200 {
            app.poll_analysis();
            if app.active_analysis.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(app.folder_gate, FolderGate::Blocked);
        let target = destination.join("source");
        assert_eq!(app.destination_creation_required, Some(target.clone()));
        assert!(!target.exists());
        app.create_destination_folder()
            .expect("explicit destination creation should succeed");
        assert!(target.is_dir());
        assert_eq!(app.folder_gate, FolderGate::Ready);
        assert!(app.destination_creation_required.is_none());
        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn one_way_mapping_preserves_the_complete_source_folder_name() {
        let (mut form, source, base) = filesystem_form();
        form.peer_b.local_path = base.join("downloads").display().to_string();
        fs::create_dir_all(base.join("downloads")).expect("destination parent");
        let profile = form.build().expect("profile");

        assert_eq!(
            profile.effective_destination_root(),
            base.join("downloads")
                .join(source.file_name().expect("source name"))
        );
        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn dry_run_of_unavailable_source_surfaces_precheck_blockers_in_the_workspace() {
        let (mut form, _source, base) = filesystem_form();
        form.peer_a.local_path = base.join("unplugged-source").display().to_string();
        form.peer_b.local_path = base.join("unplugged-destination").display().to_string();
        let mut app = app();
        app.form = form;
        let context = egui::Context::default();

        app.start_analysis(&context)
            .expect("dry run should dispatch");
        for _ in 0..200 {
            app.poll_analysis();
            if app.active_analysis.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(app.active_analysis.is_none(), "analysis should finish");
        let review = app
            .review
            .as_ref()
            .expect("blocked dry run must keep a review");
        assert!(review.is_blocked());
        assert!(review.analysis.is_none());
        let precheck = review.precheck.as_ref().expect("precheck result");
        assert!(!precheck.can_execute());
        assert!(
            precheck
                .blockers()
                .iter()
                .any(|blocker| blocker.kind() == PrecheckBlockerKind::PeerUnavailable)
        );
        assert!(
            app.status().contains("not available"),
            "status should explain the unavailable folder in plain language, got {}",
            app.status()
        );
        assert!(
            !app.status().contains("os error") && !app.status().contains("Account:"),
            "status should not dump the technical diagnostic, got {}",
            app.status()
        );

        assert!(
            app.reconnect_prompt.is_some(),
            "unavailable peers must keep a reconnect prompt"
        );
        assert_eq!(app.workspace_tab, WorkspaceTab::Folders);

        let typical = Some(egui::vec2(1280.0, 720.0));
        app.show_sync_workspace();
        let (texts, colors) =
            painted_shapes_for_size(&mut app, ThemePreference::Dark, false, typical);
        let joined = texts.join("\n");
        assert!(
            texts
                .iter()
                .any(|text| text.contains("This folder is not connected")),
            "unavailable folder must glow on its source or destination section, got {joined}"
        );
        assert!(
            joined.contains("Retry"),
            "folder section must offer Retry, got {joined}"
        );
        assert!(
            joined.contains("unplugged-source") || joined.contains("unplugged-destination"),
            "blocked dry run must name the missing peer path, got {joined}"
        );
        assert!(
            joined.contains("Connect or mount") || joined.contains("Plug the drive in"),
            "blocked dry run must say to connect or mount the folder, got {joined}"
        );
        assert!(
            colors.contains(&BrandTheme::desktop().danger)
                && colors.contains(&BrandTheme::desktop().danger_soft),
            "unavailable folder section must glow red, got colors {colors:?}"
        );
        assert!(
            !joined.contains("os error") && !joined.contains("Account: not applicable"),
            "blocked dry run must not lead with a duplicated technical dump, got {joined}"
        );

        app.workspace_tab = WorkspaceTab::Review;
        let (texts, _) = painted_shapes_for_size(&mut app, ThemePreference::Dark, false, typical);
        let joined = texts.join("\n");
        assert!(
            texts.iter().any(|text| text.contains("Precheck blocked")),
            "Review must still explain the blocked Dry run, got {joined}"
        );
        assert!(
            !joined.contains("grant the current user write access")
                && !joined.contains("Technical diagnostic"),
            "Review must keep blocker diagnostics behind Details, got {joined}"
        );

        app.show_welcome();
        let (texts, _) = painted_shapes_for_size(&mut app, ThemePreference::Dark, false, typical);
        let joined = texts.join("\n");
        assert!(
            texts.iter().any(|text| text.contains("Dry run blocked")),
            "Overview must show a Dry run blocked banner at typical height, got {joined}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("The source folder is not available.")
                    || text.contains("The destination folder is not available.")),
            "Overview must explain the missing folder in plain language, got {joined}"
        );

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[cfg(debug_assertions)]
    #[test]
    fn central_content_does_not_paint_scroll_area_id_clash_diagnostics() {
        fn collect_text(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_text(shape, texts);
                    }
                }
                _ => {}
            }
        }

        let mut syncplus = app();
        let context = egui::Context::default();
        let output = context.run_ui(Default::default(), |context| {
            egui::CentralPanel::default().show(context, |ui| syncplus.draw_central_content(ui));
        });
        let mut texts = Vec::new();
        for clipped_shape in &output.shapes {
            collect_text(&clipped_shape.shape, &mut texts);
        }
        output.drop_without_applying_deltas();

        assert!(
            !texts.iter().any(|text| text.contains("ScrollArea ID")),
            "egui painted an internal widget diagnostic: {texts:?}"
        );
    }

    #[test]
    fn missed_schedule_notice_exposes_exactly_the_two_catch_up_choices() {
        assert_eq!(MISSED_SCHEDULE_RUN_NOW_LABEL, "Yes, Run Now");
        assert_eq!(MISSED_SCHEDULE_NOT_NOW_LABEL, "No, Not Now");
        assert_ne!(MISSED_SCHEDULE_RUN_NOW_LABEL, MISSED_SCHEDULE_NOT_NOW_LABEL);
    }

    #[test]
    fn window_close_hides_to_tray_without_stopping_work() {
        assert_eq!(window_close_decision(true), WindowCloseDecision::HideToTray);
        assert_eq!(
            window_close_decision(false),
            WindowCloseDecision::KeepVisible
        );
        assert_eq!(
            crate::tray::TRAY_UNAVAILABLE_COPY,
            "The system tray is not available, so the window stays open. Use Exit when you want to quit."
        );
    }

    #[test]
    fn quit_requires_a_choice_only_for_an_active_manual_run() {
        assert_eq!(quit_decision(false), QuitDecision::Exit);
        assert_eq!(quit_decision(true), QuitDecision::AskBeforeStopping);
    }

    #[test]
    fn lifecycle_notification_copy_has_reason_and_safe_next_action() {
        for status in [
            RunReportStatus::Completed,
            RunReportStatus::Failed,
            RunReportStatus::Cancelled,
            RunReportStatus::Interrupted,
            RunReportStatus::CompletedWithReviewRequired,
            RunReportStatus::ReviewCleared,
        ] {
            let message = notification_template_for_status(status);
            assert!(!message.title.is_empty());
            assert!(!message.reason.is_empty());
            assert!(!message.next_action.is_empty());
            assert!(!message.reason.contains('/'));
            assert!(!message.next_action.contains('/'));
            assert!(!message.reason.contains("password"));
            assert!(!message.next_action.contains("password"));
        }
    }

    #[test]
    fn foreground_run_notification_is_a_dismissible_popup_not_a_page_section() {
        let mut app = app();
        app.view = AppView::Sync;
        app.notifications.push(UiNotification {
            title: "Sync Run completed".to_owned(),
            reason: "All approved actions passed verification and reconciliation.".to_owned(),
            next_action: "Open the Run Report to review the safety evidence.".to_owned(),
            run_id: None,
            suppress_desktop: false,
        });

        app.set_theme(ThemePreference::Dark);
        let context = egui::Context::default();
        let screen = egui::vec2(1280.0, 800.0);
        for _ in 0..2 {
            let mut input = egui::RawInput::default();
            input.screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen));
            let output = context.run_ui(input, |context| {
                app.apply_theme(context);
                egui::CentralPanel::default().show(context, |ui| app.draw_central_content(ui));
            });
            if output.shapes.is_empty() {
                output.drop_without_applying_deltas();
            } else {
                let mut texts = Vec::new();
                for clipped_shape in &output.shapes {
                    collect_painted_text(&clipped_shape.shape, &mut texts);
                }
                output.drop_without_applying_deltas();
                let joined = texts.join("\n");
                if joined.contains("Sync Run completed") {
                    assert!(joined.contains("Dismiss"));
                    assert!(!joined.contains("Notifications"));
                    return;
                }
            }
        }
        panic!("notification popup was not painted");
    }

    #[test]
    fn review_cleared_does_not_post_a_tray_balloon_from_the_open_window() {
        assert!(suppress_desktop_for_report(RunReportStatus::ReviewCleared));
        assert!(suppress_desktop_for_report(RunReportStatus::InProgress));
        assert!(!suppress_desktop_for_report(RunReportStatus::Failed));
        assert!(
            !should_post_desktop_notification(false, false),
            "visible windows must not post operating-system balloons"
        );
        assert!(
            !should_post_desktop_notification(true, true),
            "Review Cleared must not post a balloon even if the window is hidden"
        );
        assert!(should_post_desktop_notification(true, false));
        let body = desktop_notification_body(
            "The required review was explicitly completed after reconciliation.",
            "Open the Run Report to review the final safety evidence.",
        );
        assert!(
            !body.contains("Reason:") && !body.contains("Next action:"),
            "desktop balloons must not look like a labeled diagnostic dump, got {body}"
        );
    }

    fn report_store() -> (RunEvidenceStore, syncplus_core::RunId, syncplus_core::RunId) {
        let mut store = RunEvidenceStore::open_in_memory().expect("database");
        let profile = SyncProfile::new(
            "report profile",
            Peer::new("source", PathBuf::from("/source")),
            Peer::new("destination", PathBuf::from("/destination")),
        );
        let action = || {
            syncplus_core::PlanRecord::new(
                1,
                PathBuf::from("file.txt"),
                syncplus_core::PlanActionKind::CopyToDestination,
                syncplus_core::PeerSide::PeerA,
                Some(42),
                syncplus_core::PreActionState::new(
                    syncplus_core::ItemType::RegularFile,
                    42,
                    None,
                    None,
                    None,
                ),
            )
        };
        let completed_run = syncplus_core::RunId::new(90);
        let completed_snapshot = syncplus_core::RunSnapshot::from_profile(
            completed_run,
            &profile,
            syncplus_core::AuthorizationSnapshot::default(),
        )
        .expect("completed snapshot");
        store.begin_run(&completed_snapshot).expect("snapshot");
        store
            .append_event(
                completed_run,
                syncplus_core::JournalEvent::Planned { action: action() },
            )
            .expect("plan");
        store
            .append_event(
                completed_run,
                syncplus_core::JournalEvent::Started { action_id: 1 },
            )
            .expect("start");
        store
            .append_event(
                completed_run,
                syncplus_core::JournalEvent::Completed { action_id: 1 },
            )
            .expect("complete");

        let unresolved_run = syncplus_core::RunId::new(91);
        let unresolved_snapshot = syncplus_core::RunSnapshot::from_profile(
            unresolved_run,
            &profile,
            syncplus_core::AuthorizationSnapshot::default(),
        )
        .expect("unresolved snapshot");
        store.begin_run(&unresolved_snapshot).expect("snapshot");
        store
            .append_event(
                unresolved_run,
                syncplus_core::JournalEvent::Planned { action: action() },
            )
            .expect("plan");
        store
            .append_event(
                unresolved_run,
                syncplus_core::JournalEvent::Started { action_id: 1 },
            )
            .expect("start");
        store
            .append_event(
                unresolved_run,
                syncplus_core::JournalEvent::Unresolved {
                    action_id: 1,
                    reason: syncplus_core::ActionReason::PermissionDenied,
                },
            )
            .expect("unresolved");
        (store, completed_run, unresolved_run)
    }

    #[test]
    fn run_report_surface_loads_status_and_guards_metadata_actions() {
        let (store, completed_run, unresolved_run) = report_store();
        let mut app = SyncPlusApp::new_with_store(store).expect("app");

        assert_eq!(app.run_reports().len(), 2);
        assert_eq!(app.run_reports()[0].run_id(), unresolved_run);
        app.select_run_report(completed_run).expect("select report");
        assert_eq!(
            app.selected_run_report().expect("selected report").run_id(),
            completed_run
        );
        assert!(
            app.remove_completed_report(unresolved_run)
                .expect_err("unresolved work has a separate discard action")
                .to_string()
                .contains("Remove Completed Report")
        );
        app.mark_review_cleared(completed_run)
            .expect("record explicit review acknowledgement");
        assert_eq!(
            app.selected_run_report()
                .expect("selected cleared report")
                .status(),
            RunReportStatus::ReviewCleared
        );
        app.remove_completed_report(completed_run)
            .expect("remove completed metadata");
        assert_eq!(app.run_reports().len(), 1);
        app.discard_unresolved_run(unresolved_run)
            .expect("discard unresolved metadata");
        assert!(app.run_reports().is_empty());
    }

    #[test]
    fn run_reports_render_as_collapsed_accordion_list() {
        let (store, _completed_run, _unresolved_run) = report_store();
        let mut app = SyncPlusApp::new_with_store(store).expect("app");
        app.show_reports();
        assert!(app.selected_run_report().is_none());

        let (texts, _) = painted_output_for(&mut app, ThemePreference::Dark);
        let joined = texts.join("\n");

        assert!(joined.contains("Run Reports"));
        assert!(joined.contains("Run 90"));
        assert!(joined.contains("Run 91"));
        assert_eq!(joined.matches("SELECTED REPORT").count(), 0);
        assert!(joined.contains("UTC"));
    }

    #[test]
    fn expanded_report_keeps_status_with_title_without_redundant_help_button() {
        let (store, completed_run, _unresolved_run) = report_store();
        let mut app = SyncPlusApp::new_with_store(store).expect("app");
        app.show_reports();
        app.select_run_report(completed_run).expect("select report");

        let (texts, _) = painted_output_for(&mut app, ThemePreference::Dark);
        let joined = texts.join("\n");

        assert!(joined.contains("Sync Run 90"));
        assert!(joined.contains("Completed"));
        assert!(!joined.contains("Run Report guidance"));
    }

    #[test]
    fn run_report_time_is_readable_and_safe_for_legacy_rows() {
        assert_eq!(format_run_report_time(0), "Date unavailable");
        assert_eq!(format_run_report_time(86_400), "1970-01-02 00:00:00 UTC");
    }

    #[test]
    fn pending_review_is_not_presented_as_completed() {
        assert_eq!(
            run_report_status_label(RunReportStatus::CompletedWithReviewRequired),
            "Pending review"
        );
        assert!(run_recovery_message(RunReportStatus::Interrupted).contains("Recovery Review"));
    }

    struct AvailableSecretStore;

    impl SecretStore for AvailableSecretStore {
        fn save(
            &self,
            _reference: &SavedSecretReference,
            _secret: &syncplus_core::SecretValue,
        ) -> Result<(), SecretStoreError> {
            Ok(())
        }

        fn load(
            &self,
            _reference: &SavedSecretReference,
        ) -> Result<syncplus_core::SecretValue, SecretStoreError> {
            Ok(syncplus_core::SecretValue::new("test-only-secret"))
        }

        fn delete(&self, _reference: &SavedSecretReference) -> Result<(), SecretStoreError> {
            Ok(())
        }
    }

    fn valid_form() -> ProfileForm {
        ProfileForm {
            name: "Documents backup".to_owned(),
            peer_a: EndpointForm {
                name: "Laptop".to_owned(),
                local_path: "/home/user/Documents".to_owned(),
                ..EndpointForm::default()
            },
            peer_b: EndpointForm {
                name: "Backup disk".to_owned(),
                local_path: "/mnt/backup/Documents".to_owned(),
                ..EndpointForm::default()
            },
            ..ProfileForm::default()
        }
    }

    fn filesystem_form() -> (ProfileForm, PathBuf, PathBuf) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("syncplus-ui-{unique}-{}", std::process::id()));
        let source = base.join("source");
        let destination = base.join("destination");
        fs::create_dir_all(&source).expect("source directory");
        fs::create_dir_all(&destination).expect("destination directory");
        fs::write(source.join("keep.txt"), b"new contents").expect("included file");
        fs::write(source.join("ignored.tmp"), b"excluded file").expect("excluded file");
        fs::write(destination.join("keep.txt"), b"old contents").expect("existing file");

        let mut form = ProfileForm {
            name: "Filesystem review".to_owned(),
            ..Default::default()
        };
        form.peer_a.local_path = source.display().to_string();
        form.peer_b.local_path = destination.display().to_string();
        form.exclusions = "*.tmp".to_owned();
        (form, source, base)
    }

    #[test]
    fn first_launch_is_simple_and_new_profiles_are_safe() {
        let mut app = app();
        assert_eq!(app.mode(), ApplicationMode::Simple);
        app.form = valid_form();
        let profile = app.form.build().expect("safe profile");
        assert_eq!(profile.mode(), SyncMode::OneWay);
        assert_eq!(profile.source(), OneWaySource::PeerA);
        assert!(!profile.options().safe_delete);
        assert!(!profile.options().destination_cleanup);
        assert_eq!(profile.options().deletion_method, None);
    }

    #[test]
    fn scheduling_is_advanced_only_persisted_and_keeps_snapshot_boundaries() {
        let mut app = app();
        app.set_mode(ApplicationMode::Advanced);
        app.form = valid_form();
        app.form.schedule_enabled = true;
        app.form.schedule_interval_minutes = "15".to_owned();
        app.form.schedule_timezone = "Pacific/Auckland".to_owned();
        let id = app.save_profile().expect("save scheduled profile");
        let schedule = app.profiles()[0].schedule().expect("schedule");
        assert_eq!(schedule.interval_minutes(), 15);
        assert_eq!(schedule.timezone(), "Pacific/Auckland");
        assert!(schedule.next_run_at_unix_seconds().is_some());
        assert!(app.profiles()[0].schedule_enabled());

        app.set_mode(ApplicationMode::Simple);
        app.form.name = "edited later".to_owned();
        app.save_profile().expect("edit profile in Simple Mode");
        let persisted = app
            .profiles()
            .iter()
            .find(|profile| profile.id() == id)
            .expect("profile");
        assert!(persisted.schedule_enabled());
        assert_eq!(
            persisted.schedule().expect("schedule").interval_minutes(),
            15
        );
    }

    #[test]
    fn invalid_schedule_fields_are_rejected_before_profile_save() {
        let mut advanced_app = app();
        advanced_app.set_mode(ApplicationMode::Advanced);
        advanced_app.form = valid_form();
        advanced_app.form.schedule_interval_minutes = "0".to_owned();
        assert_eq!(
            advanced_app.save_profile(),
            Err(UiValidationError::InvalidScheduleInterval)
        );
        assert!(advanced_app.profiles().is_empty());

        let mut simple_app = app();
        simple_app.form = valid_form();
        simple_app.form.schedule_enabled = true;
        simple_app.form.schedule_interval_minutes = "0".to_owned();
        assert_eq!(
            simple_app.save_profile(),
            Err(UiValidationError::InvalidScheduleInterval)
        );

        simple_app.form.schedule_interval_minutes = "15".to_owned();
        assert_eq!(
            simple_app.save_profile(),
            Err(UiValidationError::ScheduleRequiresAdvanced)
        );
        assert!(simple_app.profiles().is_empty());
    }

    #[test]
    fn manual_permanent_removal_does_not_require_unattended_authorization() {
        let mut app = app();
        app.set_mode(ApplicationMode::Advanced);
        app.form = valid_form();
        app.form.safe_delete = true;
        app.form.deletion_method = Some(DeletionMethod::PermanentRemoval);

        let id = app
            .save_profile()
            .expect("manual Permanent Removal should be saveable without scheduling");
        let persisted = app
            .profiles()
            .iter()
            .find(|profile| profile.id() == id)
            .expect("saved profile");
        assert!(
            !persisted
                .authorizations()
                .allow_unattended_permanent_removal()
        );
    }

    #[test]
    fn stale_profile_form_cannot_overwrite_a_scheduler_update() {
        let mut app = app();
        app.form = valid_form();
        let id = app.save_profile().expect("create profile");

        let externally_edited = app
            .profiles()
            .iter()
            .find(|profile| profile.id() == id)
            .expect("created profile")
            .profile()
            .clone()
            .with_mode(SyncMode::Mirror);
        app.store
            .update_profile(id, &externally_edited)
            .expect("scheduler update");

        app.form.mode = SyncMode::Mirror;
        assert_eq!(
            app.save_profile(),
            Err(UiValidationError::ProfileChangedDuringEdit)
        );
    }

    #[test]
    fn mode_preference_is_persisted_in_application_database() {
        let store = RunEvidenceStore::open_in_memory().expect("database");
        let mut app = SyncPlusApp::new_with_store(store).expect("app");
        app.set_mode(ApplicationMode::Advanced);
        assert_eq!(app.mode(), ApplicationMode::Advanced);
    }

    #[test]
    fn display_mode_labels_use_the_full_product_names() {
        let mut app = app();
        app.show_settings();
        let (texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        assert!(
            texts.iter().any(|text| text.trim() == "Simple Mode"),
            "Settings must render the full Simple Mode label in {:?}",
            texts
        );
        assert!(
            texts.iter().any(|text| text.trim() == "Advanced Mode"),
            "Settings must render the full Advanced Mode label in {:?}",
            texts
        );
    }

    #[test]
    fn switching_display_mode_does_not_change_profile_options() {
        let mut app = app();
        app.form = valid_form();
        app.form.safe_delete = true;
        app.form.deletion_method = Some(DeletionMethod::Trash);
        app.form.timestamps = true;
        let before = app.form.build().expect("profile before mode switch");

        app.set_mode(ApplicationMode::Advanced);
        app.set_mode(ApplicationMode::Simple);

        let after = app.form.build().expect("profile after mode switch");
        assert_eq!(after.options(), before.options());
        assert_eq!(after.exclusions(), before.exclusions());
        assert_eq!(after.mode(), before.mode());
    }

    #[test]
    fn switching_display_mode_discards_the_existing_review() {
        let (mut form, _source, base) = filesystem_form();
        form.safe_delete = true;
        form.deletion_method = None;
        let mut app = app();
        app.form = form;
        app.analyze_profile().expect("analysis");
        assert!(app.review.is_some());

        app.set_mode(ApplicationMode::Advanced);
        assert!(app.review.is_none());
        assert!(!app.can_synchronise());

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn simple_mode_keeps_advanced_deletion_validation_enforced() {
        let mut app = app();
        app.form = valid_form();
        app.form.safe_delete = true;
        app.form.deletion_method = Some(DeletionMethod::PermanentRemoval);

        assert_eq!(
            app.save_profile(),
            Err(UiValidationError::PermanentRemovalRequiresAdvanced)
        );

        app.form.deletion_method = Some(DeletionMethod::Trash);
        app.form.destination_cleanup = true;
        assert_eq!(
            app.save_profile(),
            Err(UiValidationError::DestinationCleanupRequiresAdvanced)
        );
        assert!(app.profiles().is_empty());
    }

    #[test]
    fn simple_mode_cannot_analyse_a_profile_with_hidden_advanced_options() {
        let mut app = app();
        app.form = valid_form();
        app.form.safe_delete = true;
        app.form.deletion_method = Some(DeletionMethod::PermanentRemoval);
        app.show_sync_workspace();
        app.workspace_tab = WorkspaceTab::Options;

        let (texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let options = texts.join("\n");
        assert!(
            options.contains("This profile contains an Advanced Mode setting"),
            "Simple Mode must explain the mode boundary without exposing the hidden setting: {options}"
        );
        assert!(
            !options.contains("This profile is configured for Permanent Removal"),
            "Simple Mode must not reveal hidden Permanent Removal configuration: {options}"
        );
        assert_eq!(
            app.analyze_profile(),
            Err(UiValidationError::PermanentRemovalRequiresAdvanced)
        );
    }

    #[test]
    fn manual_safe_delete_requires_a_fresh_deletion_method_choice() {
        let (mut form, _source, base) = filesystem_form();
        form.safe_delete = true;
        form.deletion_method = None;
        let mut app = app();
        app.form = form;

        app.analyze_profile().expect("safe-delete analysis");
        app.show_sync_workspace();
        app.workspace_tab = WorkspaceTab::Review;
        let (review_texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let review = review_texts.join("\n");
        assert!(
            review.contains("Execution Confirmation")
                && review.contains("Deletion Method: Not selected (required before Synchronise)"),
            "Safe Delete review must ask for a per-run Deletion Method in {review}"
        );
        assert!(
            !review.contains("Permanent Removal (irreversible; explicit confirmation)"),
            "Simple Mode must not offer Permanent Removal in {review}"
        );
        assert_eq!(
            app.confirm_review(),
            Err(UiValidationError::DeletionMethodRequired)
        );

        app.manual_deletion_method = Some(DeletionMethod::Trash);
        app.confirm_review()
            .expect("explicit Trash choice should confirm");
        assert!(
            app.review
                .as_ref()
                .and_then(|review| review.confirmed_plan.as_ref())
                .is_some()
        );

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn simple_mode_shows_safe_delete_and_symlink_guidance_but_hides_advanced_options() {
        let mut app = app();
        app.form = valid_form();
        app.show_sync_workspace();
        app.workspace_tab = WorkspaceTab::Options;

        let (simple_texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let simple = simple_texts.join("\n");
        assert!(
            simple.contains("Safe Delete"),
            "Simple Mode must show Safe Delete in {simple}"
        );
        assert!(
            simple.contains("Trash"),
            "Simple Mode must explain recoverable Trash in {simple}"
        );
        assert!(
            simple.contains("Symbolic links are preserved as links"),
            "Simple Mode must explain symlink handling in {simple}"
        );
        assert!(
            simple_texts.iter().any(|text| text.trim() == "Off"),
            "Simple Mode must show the Safe Delete switch state as Off in {simple}"
        );
        assert!(
            !simple_texts
                .iter()
                .any(|text| text.trim() == "Destination Cleanup"),
            "Simple Mode must hide Destination Cleanup in {simple}"
        );
        for advanced_only in [
            "Preserve and verify timestamps",
            "Preserve and verify executable permissions",
            "Retry attempts",
            "Bandwidth limit (KiB/s)",
            "Background Scheduler (Advanced Mode only)",
            "Authorize unattended Permanent Removal (irreversible; Advanced only)",
        ] {
            assert!(
                !simple.contains(advanced_only),
                "Simple Mode must hide {advanced_only} in {simple}"
            );
        }

        app.form.schedule_enabled = true;
        let (scheduled_simple_texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let scheduled_simple = scheduled_simple_texts.join("\n");
        assert!(
            scheduled_simple.contains("scheduled run enabled"),
            "Simple Mode must warn when a hidden schedule remains enabled in {scheduled_simple}"
        );

        app.set_mode(ApplicationMode::Advanced);
        app.form.safe_delete = true;
        app.form.deletion_method = Some(DeletionMethod::PermanentRemoval);
        let (advanced_texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let advanced = advanced_texts.join("\n");
        for section in [
            "Advanced Safety",
            "Comparison & Metadata",
            "Transfer Resilience",
            "Scheduling & Automation",
            "Transport & Diagnostics",
        ] {
            assert!(
                advanced_texts.iter().any(|text| text.trim() == section),
                "Advanced Mode must render the {section} section heading in {advanced}"
            );
        }
        assert!(
            advanced.contains("Destination Cleanup"),
            "Advanced Mode must show Destination Cleanup in {advanced}"
        );
        assert!(
            advanced_texts.iter().any(|text| text.trim() == "On"),
            "Advanced Mode must show enabled switch states as On in {advanced}"
        );
        assert!(
            advanced.contains("Permanent Removal (irreversible; separate authorization)"),
            "Advanced Mode must label Permanent Removal as irreversible in {advanced}"
        );
        assert!(
            advanced.contains("Choose 1–10 attempts and an initial delay"),
            "Advanced Mode must explain the bounded retry boundary in {advanced}"
        );
        for advanced_only in [
            "Preserve and verify timestamps",
            "Preserve and verify executable permissions",
            "Retry attempts",
            "Bandwidth limit (KiB/s)",
            "Background Scheduler (Advanced Mode only)",
        ] {
            assert!(
                advanced.contains(advanced_only),
                "Advanced Mode must show {advanced_only} in {advanced}"
            );
        }

        app.form.mode = SyncMode::Mirror;
        let (mirror_texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let mirror = mirror_texts.join("\n");
        assert!(
            mirror.contains("Safe Delete applies only to One-Way Sync"),
            "Mirror Sync must explain why Safe Delete is unavailable in {mirror}"
        );
    }

    #[test]
    fn simple_mode_keeps_ssh_setup_plain_and_hides_transport_details() {
        let mut app = app();
        app.start_new_profile();
        app.form.peer_a.kind = EndpointKind::Ssh;
        app.form.peer_a.server = "backup.example.test".to_owned();
        app.form.peer_a.username = "sync-user".to_owned();
        app.form.peer_a.remote_path = "/srv/sync".to_owned();
        app.form.peer_a.authentication = AuthenticationForm::Agent;
        app.wizard_step = Some(ProfileWizardStep::SourceEndpoint);

        let (simple_texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let simple = simple_texts.join("\n");
        assert!(
            !simple.contains("Port"),
            "Simple Mode must hide SSH port in {simple}"
        );
        assert!(
            !simple.contains("SSH host identity is checked"),
            "Simple Mode must hide SSH host identity details in {simple}"
        );

        app.set_mode(ApplicationMode::Advanced);
        app.form.peer_a.authentication = AuthenticationForm::Key;
        app.form.peer_a.identity = "/home/user/.ssh/id_sync".to_owned();
        let (advanced_texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let advanced = advanced_texts.join("\n");
        assert!(
            advanced.contains("Port"),
            "Advanced Mode must expose the SSH port in {advanced}"
        );
        assert!(
            advanced.contains("SSH host identity is checked"),
            "Advanced Mode must expose SSH host identity guidance in {advanced}"
        );
        assert!(
            advanced.contains("Host identity: backup.example.test:22"),
            "Advanced Mode must show the nonsecret SSH host identity details in {advanced}"
        );
        assert!(
            advanced.contains("Approved fingerprint: none stored; interactive approval required"),
            "Advanced Mode must show that approval is required without exposing key material in {advanced}"
        );
        assert!(
            advanced.contains("/home/user/.ssh/id_sync"),
            "Advanced Mode must show the selected key reference without reading key contents in {advanced}"
        );
        assert!(
            advanced.contains("new or changed fingerprint blocks"),
            "Advanced Mode must explain changed-fingerprint blocking in {advanced}"
        );
    }

    #[test]
    fn invalid_endpoints_are_rejected_before_save() {
        let mut app = app();
        app.form = valid_form();
        app.form.peer_b.local_path.clear();
        let error = app.validate_profile().expect_err("empty path must block");
        assert_eq!(
            error,
            UiValidationError::EmptyLocalPath {
                peer: "Destination"
            }
        );
        assert!(app.profiles().is_empty());
    }

    #[test]
    fn profiles_round_trip_without_secret_input_or_arbitrary_arguments() {
        let mut app = app();
        app.form = valid_form();
        let id = app.save_profile().expect("save");
        assert_eq!(app.profiles().len(), 1);
        assert_eq!(app.profiles()[0].id(), id);
        assert_eq!(app.profiles()[0].profile().name(), "Documents backup");
        assert_eq!(
            app.profiles()[0].profile().peer_a().root(),
            PathBuf::from("/home/user/Documents")
        );
        assert!(app.status().contains("future runs"));
    }

    #[test]
    fn cloning_clears_saved_credentials_and_requires_a_real_endpoint_change() {
        let mut store = RunEvidenceStore::open_in_memory().expect("database");
        let mut source_form = valid_form();
        source_form.peer_b.kind = EndpointKind::Ssh;
        source_form.peer_b.server = "backup.example.com".to_owned();
        source_form.peer_b.username = "sync-user".to_owned();
        source_form.peer_b.remote_path = "/srv/backup".to_owned();
        source_form.peer_b.authentication = AuthenticationForm::SavedPassword;
        source_form.peer_b.secret_reference = "backup-password".to_owned();
        let source = source_form.build().expect("source profile");
        let source_id = store.create_profile(&source).expect("source profile").id();
        let mut app = SyncPlusApp::new_with_store(store).expect("app");

        app.clone_profile(source_id).expect("clone profile");
        assert_eq!(app.form.id, None);
        assert_eq!(app.form.peer_b.secret_reference, "");
        assert_eq!(
            app.form.peer_b.authentication,
            AuthenticationForm::NeedsConfiguration
        );
        app.form.peer_b.name = "renamed destination label".to_owned();
        assert_eq!(
            app.save_profile(),
            Err(UiValidationError::SshAuthenticationRequired)
        );

        app.form.peer_b.authentication = AuthenticationForm::Agent;
        assert_eq!(
            app.save_profile(),
            Err(UiValidationError::CloneEndpointsUnchanged)
        );
        app.form.peer_b.remote_path = "/srv/backup-copy".to_owned();
        let clone_id = app.save_profile().expect("changed endpoint clone");
        let clone = app
            .profiles()
            .iter()
            .find(|profile| profile.id() == clone_id)
            .expect("saved clone");
        assert_eq!(
            clone.profile().peer_b().root(),
            PathBuf::from("/srv/backup-copy")
        );
        assert!(!clone.authorizations().allow_unattended_destructive());
        assert!(!clone.authorizations().allow_unattended_permanent_removal());
    }

    #[test]
    fn cloning_requires_authorization_choice_and_never_copies_permanent_removal() {
        let mut store = RunEvidenceStore::open_in_memory().expect("database");
        let mut source_form = valid_form();
        source_form.safe_delete = true;
        source_form.deletion_method = Some(DeletionMethod::PermanentRemoval);
        let source = source_form.build().expect("source profile");
        let source_id = store
            .create_profile_with_authorizations(&source, AuthorizationSnapshot::new(true, true))
            .expect("authorized source profile")
            .id();
        let mut app = SyncPlusApp::new_with_store(store).expect("app");

        app.clone_profile(source_id).expect("clone profile");
        assert_eq!(app.form.deletion_method, Some(DeletionMethod::Trash));
        app.form.peer_a.local_path = "/home/user/other-documents".to_owned();
        assert_eq!(
            app.save_profile(),
            Err(UiValidationError::CloneAuthorizationConfirmationRequired)
        );

        app.form.clone_authorization_confirmed = true;
        let clone_id = app.save_profile().expect("explicitly confirmed clone");
        let clone = app
            .profiles()
            .iter()
            .find(|profile| profile.id() == clone_id)
            .expect("saved clone");
        assert_eq!(
            clone.profile().options().deletion_method,
            Some(DeletionMethod::Trash)
        );
        assert!(!clone.authorizations().allow_unattended_destructive());
        assert!(!clone.authorizations().allow_unattended_permanent_removal());
    }

    #[test]
    fn clone_copy_authorization_is_explicit_advanced_only_and_excludes_permanent_removal() {
        let mut store = RunEvidenceStore::open_in_memory().expect("database");
        let mut source_form = valid_form();
        source_form.safe_delete = true;
        source_form.deletion_method = Some(DeletionMethod::PermanentRemoval);
        let source = source_form.build().expect("source profile");
        let source_id = store
            .create_profile_with_authorizations(&source, AuthorizationSnapshot::new(true, true))
            .expect("authorized source profile")
            .id();
        let mut app = SyncPlusApp::new_with_store(store).expect("app");
        app.clone_profile(source_id).expect("clone profile");
        app.form.peer_b.local_path = "/home/user/other-backup".to_owned();
        app.form.clone_authorization_choice = CloneAuthorizationChoice::CopyUnattendedDestructive;
        app.form.clone_authorization_confirmed = true;
        assert_eq!(
            app.save_profile(),
            Err(UiValidationError::CloneAuthorizationConfirmationRequired)
        );

        app.set_mode(ApplicationMode::Advanced);
        let clone_id = app.save_profile().expect("advanced explicit copy");
        let clone = app
            .profiles()
            .iter()
            .find(|profile| profile.id() == clone_id)
            .expect("saved clone");
        assert!(clone.authorizations().allow_unattended_destructive());
        assert!(!clone.authorizations().allow_unattended_permanent_removal());
    }

    #[test]
    fn saved_password_form_accepts_only_a_keyring_reference() {
        let mut form = valid_form();
        form.peer_b.kind = EndpointKind::Ssh;
        form.peer_b.server = "backup.example.com".to_owned();
        form.peer_b.username = "sync-user".to_owned();
        form.peer_b.remote_path = "/srv/backup".to_owned();
        form.peer_b.authentication = AuthenticationForm::SavedPassword;
        form.peer_b.secret_reference = "backup-password".to_owned();
        let profile = form.build().expect("reference is valid");
        assert!(matches!(
            profile.peer_b().ssh_peer().expect("ssh").authentication(),
            SshAuthentication::SavedPassword(_)
        ));
        form.peer_b.secret_reference = "top secret password".to_owned();
        assert_eq!(
            form.build().expect_err("secret-like invalid reference"),
            UiValidationError::InvalidSavedSecretReference
        );
    }

    #[test]
    fn saved_password_profiles_require_an_available_keyring_entry() {
        let store = RunEvidenceStore::open_in_memory().expect("database");
        let mut app =
            SyncPlusApp::new_with_store_and_secret_store(store, AvailableSecretStore).expect("app");
        app.form = valid_form();
        app.form.peer_b.kind = EndpointKind::Ssh;
        app.form.peer_b.server = "backup.example.com".to_owned();
        app.form.peer_b.username = "sync-user".to_owned();
        app.form.peer_b.remote_path = "/srv/backup".to_owned();
        app.form.peer_b.authentication = AuthenticationForm::SavedPassword;
        app.form.peer_b.secret_reference = "backup-password".to_owned();

        app.save_profile().expect("keyring entry is available");
        assert!(matches!(
            app.profiles()[0]
                .profile()
                .peer_b()
                .ssh_peer()
                .expect("ssh")
                .authentication(),
            SshAuthentication::SavedPassword(_)
        ));
    }

    #[test]
    fn analyze_profile_builds_reviewable_plan_with_exclusions_and_preview() {
        let (form, _source, base) = filesystem_form();
        let mut app = app();
        app.form = form;

        app.analyze_profile().expect("local analysis should pass");
        let review = app.review.as_ref().expect("review state");
        let analysis = review.analysis.as_ref().expect("fresh analysis");
        assert!(review.precheck.as_ref().expect("precheck").can_execute());
        assert!(
            analysis
                .source_inventory()
                .excluded_items()
                .any(|item| item.relative_path() == std::path::Path::new("ignored.tmp"))
        );
        assert!(analysis.plan().summary().overwrite_count() >= 1);
        assert!(analysis.specification().preview().contains("rsync"));
        assert!(
            !analysis
                .specification()
                .preview()
                .contains("test-only-secret")
        );
        assert!(app.status().contains("Fresh Analysis ready"));

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn advanced_review_shows_the_validated_process_command_as_read_only_diagnostics() {
        let (form, _source, base) = filesystem_form();
        let mut app = app();
        app.set_mode(ApplicationMode::Advanced);
        app.form = form;

        app.analyze_profile().expect("local analysis should pass");
        app.show_sync_workspace();
        app.workspace_tab = WorkspaceTab::Review;
        let (texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let review = texts.join("\n");

        assert!(review.contains("Validated process specification (read-only)"));
        assert!(review.contains("validated Process Specification"));
        assert!(review.contains("rsync"));

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn review_shows_effective_options_and_execution_consequences() {
        let (mut form, _source, base) = filesystem_form();
        form.safe_delete = true;
        form.deletion_method = Some(DeletionMethod::Trash);
        form.destination_cleanup = true;
        form.partial_transfer_policy = PartialTransferPolicy::KeepPartialForResume;
        form.retry_attempts = "5".to_owned();
        form.retry_delay_millis = "250".to_owned();
        form.bandwidth_limit_kib_per_second = "512".to_owned();
        form.timestamps = true;
        form.schedule_enabled = true;
        form.profile_authorizations = AuthorizationSnapshot::new(true, false);

        let mut app = app();
        app.set_mode(ApplicationMode::Advanced);
        app.form = form;
        app.analyze_profile().expect("local analysis should pass");
        app.show_sync_workspace();
        app.workspace_tab = WorkspaceTab::Review;
        let (texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let review = texts.join("\n");

        for expected in [
            "Effective configuration",
            "Application mode: Advanced Mode",
            "Sync mode: One-Way Sync",
            "Safe Delete: Enabled",
            "Deletion Method (saved profile policy): Trash (manual choice required at Synchronise)",
            "Destination Cleanup: Enabled",
            "Permanent Removal (saved profile policy): Not selected",
            "Unattended Run: Enabled",
            "Partial transfers: Keep partial files for reviewed resume",
            "Retries: 5 attempts; initial delay 250 ms",
            "Bandwidth limit: 512 KiB/s",
            "Excluded patterns: 1",
        ] {
            assert!(
                review.contains(expected),
                "Review must show {expected}: {review}"
            );
        }

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn stale_analysis_is_rejected_when_mode_or_authorization_changes() {
        let profile = valid_form().build().expect("valid profile");
        let result = ProfileAnalysisResult {
            configuration: AnalysisConfiguration::new(
                profile.clone(),
                ApplicationMode::Simple,
                AuthorizationSnapshot::default(),
                false,
            ),
            precheck: Err("test result".to_owned()),
            analysis: None,
        };

        assert!(result.configuration.matches(
            &profile,
            ApplicationMode::Simple,
            AuthorizationSnapshot::default(),
            false,
        ));
        assert!(!result.configuration.matches(
            &profile,
            ApplicationMode::Advanced,
            AuthorizationSnapshot::default(),
            false,
        ));
        assert!(!result.configuration.matches(
            &profile,
            ApplicationMode::Simple,
            AuthorizationSnapshot::new(true, false),
            false,
        ));

        let current_profile = valid_form()
            .build()
            .expect("the profile comparison receives validated core data");
        assert!(analysis_result_matches_current_configuration(
            &result,
            &current_profile,
            ApplicationMode::Simple,
            AuthorizationSnapshot::default(),
            false,
        ));
    }

    #[test]
    fn execution_confirmation_rejects_changed_configuration() {
        let (form, _source, base) = filesystem_form();
        let mut app = app();
        app.form = form;
        app.analyze_profile().expect("local analysis should pass");

        app.form.profile_authorizations = AuthorizationSnapshot::new(true, false);
        let error = app
            .confirm_review()
            .expect_err("changed authorization must invalidate confirmation");
        assert!(
            matches!(error, UiValidationError::Analysis(ref message) if message.contains("stale")),
            "unexpected error: {error:?}"
        );
        assert!(!app.review.as_ref().expect("review state").confirmed);

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn worker_analysis_result_is_rejected_when_current_configuration_changes() {
        let (form, _source, base) = filesystem_form();
        let mut app = app();
        app.form = form;
        let profile = app.form.build().expect("valid profile");
        let (sender, receiver) = mpsc::channel();
        sender
            .send(AnalysisWorkerEvent::Done(Box::new(ProfileAnalysisResult {
                configuration: AnalysisConfiguration::new(
                    profile.clone(),
                    ApplicationMode::Simple,
                    AuthorizationSnapshot::default(),
                    false,
                ),
                precheck: Err("test result".to_owned()),
                analysis: None,
            })))
            .expect("worker result receiver");
        drop(sender);
        app.active_analysis = Some(ActiveAnalysis {
            receiver,
            started: Instant::now(),
            profile_name: profile.name().to_owned(),
            source: profile.peer_a().root().display().to_string(),
            destination: profile.peer_b().root().display().to_string(),
            phase: AnalysisPhase::CheckingFolders,
            kind: AnalysisKind::DryRun,
        });
        app.form.profile_authorizations = AuthorizationSnapshot::new(true, false);

        app.poll_analysis();

        assert!(app.active_analysis.is_none());
        assert!(
            app.status()
                .contains("older profile, mode, or authorization")
        );
        assert!(!app.can_synchronise());

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn manual_run_cannot_start_after_confirmation_configuration_changes() {
        let (form, _source, base) = filesystem_form();
        let mut app = app();
        app.form = form;
        app.analyze_profile().expect("local analysis should pass");
        app.confirm_review()
            .expect("the clean review should be confirmed");
        app.folder_gate = FolderGate::Ready;

        app.form.profile_authorizations = AuthorizationSnapshot::new(true, false);
        let error = app
            .start_manual_run()
            .expect_err("a changed authorization must block the run");
        assert!(
            matches!(error, UiValidationError::Analysis(ref message) if message.contains("stale")),
            "unexpected error: {error:?}"
        );
        assert!(app.active_manual_run.is_none());

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn execution_confirmation_describes_the_manual_deletion_choice() {
        let (mut form, _source, base) = filesystem_form();
        form.safe_delete = true;
        form.deletion_method = Some(DeletionMethod::PermanentRemoval);
        let mut app = app();
        app.set_mode(ApplicationMode::Advanced);
        app.form = form;
        app.analyze_profile().expect("local analysis should pass");
        app.manual_deletion_method = Some(DeletionMethod::Trash);
        app.show_sync_workspace();
        app.workspace_tab = WorkspaceTab::Review;

        let (texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let review = texts.join("\n");
        assert!(review.contains("Deletion Method: Trash"), "{review}");
        assert!(
            review.contains("Permanent Removal: Not selected for this manual Sync Run"),
            "{review}"
        );

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn unavailable_source_is_a_precheck_blocker_and_cannot_be_confirmed() {
        let (mut form, _source, base) = filesystem_form();
        let missing = base.join("missing-source");
        form.peer_a.local_path = missing.display().to_string();
        let mut app = app();
        app.form = form;

        assert_eq!(
            app.analyze_profile(),
            Err(UiValidationError::PrecheckBlocked)
        );
        let review = app.review.as_ref().expect("blocked review state");
        let precheck = review.precheck.as_ref().expect("precheck result");
        assert!(!precheck.can_execute());
        assert!(!precheck.blockers().is_empty());
        assert!(app.confirm_review().is_err());

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn explicit_confirmation_rechecks_stale_analysis() {
        let (form, source, base) = filesystem_form();
        let mut app = app();
        app.form = form;
        app.analyze_profile().expect("local analysis should pass");

        app.confirm_review()
            .expect("the explicit confirmation method approves a clean review");
        assert!(app.review.as_ref().expect("review state").confirmed);
        fs::write(source.join("keep.txt"), b"changed after review").expect("change source");

        let error = app.confirm_review().expect_err("stale analysis must block");
        assert!(matches!(error, UiValidationError::Analysis(message) if message.contains("stale")));
        assert!(!app.review.as_ref().expect("review state").confirmed);

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn mirror_conflict_review_requires_explicit_decision_and_fresh_resolution_confirmation() {
        let (mut form, source, base) = filesystem_form();
        form.mode = SyncMode::Mirror;
        let mut app = app();
        app.set_mode(ApplicationMode::Advanced);
        app.form = form;

        app.analyze_profile().expect("mirror analysis should pass");
        let entries = app.conflict_entries().expect("mirror conflict review");
        assert_eq!(entries.len(), 1);
        assert!(entries[0].is_read_only());
        app.show_sync_workspace();
        app.workspace_tab = WorkspaceTab::Review;
        let (review_texts, _) = painted_output_for(&mut app, ThemePreference::Light);
        let review = review_texts.join("\n");
        assert!(
            review.contains("Mirror Sync does not produce one whole-tree command"),
            "Advanced Mirror Review must explain why there is no single command: {review}"
        );
        assert!(
            review.contains("same typed process specification"),
            "Advanced Mirror Review must expose the validated diagnostic boundary: {review}"
        );
        assert!(
            app.start_resolution_run().is_err(),
            "missing decisions must block"
        );

        app.set_conflict_resolution("keep.txt", ConflictResolution::KeepPeerA)
            .expect("whole-file decision");
        fs::write(source.join("keep.txt"), b"changed before resolution start")
            .expect("change source");
        assert!(
            app.start_resolution_run().is_err(),
            "stale resolution must block before start"
        );

        app.analyze_profile()
            .expect("fresh mirror analysis should pass");
        app.set_conflict_resolution("keep.txt", ConflictResolution::KeepPeerA)
            .expect("whole-file decision after fresh analysis");
        app.start_resolution_run()
            .expect("selected decision starts a fresh Resolution Run");
        assert!(!app.resolution_is_confirmed());
        let source_before = fs::read(source.join("keep.txt")).expect("source contents");
        let destination_before =
            fs::read(base.join("destination/keep.txt")).expect("destination contents");
        app.confirm_resolution_run()
            .expect("fresh Resolution Run confirmation should pass");
        assert!(app.resolution_is_confirmed());
        assert_eq!(
            fs::read(source.join("keep.txt")).expect("source contents"),
            source_before
        );
        assert_eq!(
            fs::read(base.join("destination/keep.txt")).expect("destination contents"),
            destination_before
        );

        fs::write(source.join("keep.txt"), b"changed after conflict review")
            .expect("change source");
        assert!(
            app.confirm_resolution_run().is_err(),
            "stale resolution must block"
        );
        assert!(!app.resolution_is_confirmed());

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn advanced_options_are_typed_and_round_trip_without_command_editing() {
        let mut form = valid_form();
        form.executable_permissions = false;
        form.timestamps = true;
        form.ownership = true;
        form.access_control_lists = true;
        form.extended_attributes = true;
        form.partial_transfer_policy = PartialTransferPolicy::KeepPartialForResume;
        form.retry_attempts = "5".to_owned();
        form.retry_delay_millis = "250".to_owned();
        form.bandwidth_limit_kib_per_second = "512".to_owned();

        let profile = form.build().expect("typed advanced options");
        let options = profile.options();
        assert!(!options.metadata.executable_permissions());
        assert!(options.metadata.timestamps());
        assert!(options.metadata.specialist_metadata().ownership());
        assert!(
            options
                .metadata
                .specialist_metadata()
                .access_control_lists()
        );
        assert!(options.metadata.specialist_metadata().extended_attributes());
        assert_eq!(
            options.partial_transfer_policy,
            PartialTransferPolicy::KeepPartialForResume
        );
        assert_eq!(options.retry_policy.max_attempts(), 5);
        assert_eq!(
            options.retry_policy.initial_delay(),
            Duration::from_millis(250)
        );
        assert_eq!(options.bandwidth_limit_kib_per_second, Some(512));
        assert!(
            !syncplus_core::ProcessSpecification::from_profile(&profile)
                .expect("validated specification")
                .preview()
                .contains("--arbitrary")
        );

        let mut advanced_app = app();
        advanced_app.form = valid_form();
        advanced_app.set_mode(ApplicationMode::Advanced);
        advanced_app.show_sync_workspace();
        advanced_app.workspace_tab = WorkspaceTab::Options;
        let (advanced_texts, _) = painted_output_for(&mut advanced_app, ThemePreference::Light);
        let advanced = advanced_texts.join("\n");
        for explanation in [
            "Preserve and verify executable permissions",
            "Preserve and verify timestamps",
            "Preserve and verify ownership",
            "Preserve and verify access-control lists",
            "Preserve and verify extended attributes",
        ] {
            assert!(
                advanced.contains(explanation),
                "Advanced Mode must show {explanation} in {advanced}"
            );
        }
        assert!(advanced.contains("precheck blocks the run"));
        assert!(advanced.contains("Mirror Equality"));

        form.retry_attempts = "11".to_owned();
        assert_eq!(form.build(), Err(UiValidationError::InvalidRetryAttempts));
        form.retry_attempts = "5".to_owned();
        form.retry_delay_millis = "3600001".to_owned();
        assert_eq!(form.build(), Err(UiValidationError::InvalidRetryDelay));
        form.retry_delay_millis = "250".to_owned();
        form.bandwidth_limit_kib_per_second = "0".to_owned();
        assert_eq!(form.build(), Err(UiValidationError::InvalidBandwidthLimit));
    }

    #[test]
    fn advanced_metadata_controls_round_trip_through_profile_persistence() {
        let mut syncplus = app();
        syncplus.set_mode(ApplicationMode::Advanced);
        let mut form = valid_form();
        form.executable_permissions = false;
        form.timestamps = true;
        form.ownership = true;
        form.access_control_lists = true;
        form.extended_attributes = true;
        syncplus.form = form;

        let id = syncplus.save_profile().expect("save profile");
        let persisted = syncplus
            .profiles()
            .iter()
            .find(|profile| profile.id() == id)
            .expect("persisted profile");
        let restored = ProfileForm::from_persisted(persisted);

        assert!(!restored.executable_permissions);
        assert!(restored.timestamps);
        assert!(restored.ownership);
        assert!(restored.access_control_lists);
        assert!(restored.extended_attributes);
    }

    #[test]
    fn help_catalog_covers_required_topics_with_complete_safe_guidance() {
        let required_topics = [
            HelpTopic::Modes,
            HelpTopic::OneWaySync,
            HelpTopic::SafeDelete,
            HelpTopic::MirrorSync,
            HelpTopic::ConflictReview,
            HelpTopic::Exclusions,
            HelpTopic::SshAuthentication,
            HelpTopic::Recovery,
            HelpTopic::RunReports,
            HelpTopic::DestructiveActions,
            HelpTopic::ExecutionFailures,
        ];

        for topic in required_topics {
            let entry = help_entry(topic);
            assert!(!entry.title.is_empty());
            assert!(!entry.what.is_empty());
            assert!(!entry.why.is_empty());
            assert!(!entry.how.is_empty());
            assert!(!entry.when.is_empty());
            assert!(!entry.consequences.is_empty());
            assert!(!entry.limitations.is_empty());
            assert!(!entry.next_action.is_empty());
            let content = format!(
                "{} {} {} {} {} {} {} {}",
                entry.title,
                entry.what,
                entry.why,
                entry.how,
                entry.when,
                entry.consequences,
                entry.limitations,
                entry.next_action
            );
            assert!(!content.contains("test-only-secret"));
            assert!(!content.contains("private-key-material"));
            assert!(!content.contains("file-content-sentinel"));
        }

        assert!(help_topics().len() >= required_topics.len());
    }

    #[test]
    fn report_statuses_select_the_matching_help_guidance() {
        assert_eq!(
            help_topic_for_report_status(RunReportStatus::InProgress),
            HelpTopic::ProgressAndCancellation
        );
        assert_eq!(
            help_topic_for_report_status(RunReportStatus::Blocked),
            HelpTopic::PrecheckBlockers
        );
        assert_eq!(
            help_topic_for_report_status(RunReportStatus::Failed),
            HelpTopic::ExecutionFailures
        );
        assert_eq!(
            help_topic_for_report_status(RunReportStatus::RecoveryReview),
            HelpTopic::Recovery
        );
        assert_eq!(
            help_topic_for_report_status(RunReportStatus::Completed),
            HelpTopic::RunReports
        );
    }

    #[test]
    fn contextual_help_maps_every_required_surface_to_text_guidance() {
        let surfaces = [
            (HelpSurface::Profile, HelpTopic::Modes),
            (HelpSurface::Plan, HelpTopic::PlanAndConfirmation),
            (HelpSurface::ConflictReview, HelpTopic::ConflictReview),
            (HelpSurface::Progress, HelpTopic::ProgressAndCancellation),
            (HelpSurface::Report, HelpTopic::RunReports),
            (HelpSurface::Recovery, HelpTopic::Recovery),
            (HelpSurface::Clone, HelpTopic::CloneProfile),
        ];

        for (surface, expected_topic) in surfaces {
            let topic = help_topic_for_surface(surface);
            assert_eq!(topic, expected_topic);
            assert!(!help_entry(topic).next_action.is_empty());
        }
    }

    #[test]
    fn help_panel_renders_text_controls_in_light_and_dark_themes() {
        for theme in [egui::ThemePreference::Light, egui::ThemePreference::Dark] {
            egui::__run_test_ui(|ui| {
                ui.ctx().set_theme(theme);
                let mut selected_topic = HelpTopic::Modes;
                draw_help(ui, &mut selected_topic);
                assert_eq!(selected_topic, HelpTopic::Modes);
            });
        }
    }

    fn collect_painted_text(shape: &egui::Shape, texts: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_painted_text(shape, texts);
                }
            }
            _ => {}
        }
    }

    fn collect_painted_colors(shape: &egui::Shape, colors: &mut Vec<egui::Color32>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_painted_colors(shape, colors);
                }
            }
            egui::Shape::Circle(circle) => {
                colors.push(circle.fill);
                colors.push(circle.stroke.color);
            }
            egui::Shape::Ellipse(ellipse) => {
                colors.push(ellipse.fill);
                colors.push(ellipse.stroke.color);
            }
            egui::Shape::LineSegment { stroke, .. } => colors.push(stroke.color),
            egui::Shape::Path(path) => {
                colors.push(path.fill);
                if let egui::epaint::ColorMode::Solid(color) = path.stroke.color {
                    colors.push(color);
                }
            }
            egui::Shape::Rect(rect) => {
                colors.push(rect.fill);
                colors.push(rect.stroke.color);
            }
            egui::Shape::Text(text) => {
                colors.push(text.fallback_color);
                if let Some(color) = text.override_text_color {
                    colors.push(color);
                }
                colors.push(text.underline.color);
            }
            egui::Shape::Mesh(mesh) => {
                for vertex in &mesh.vertices {
                    colors.push(vertex.color);
                }
            }
            _ => {}
        }
    }

    fn painted_output_for(
        app: &mut SyncPlusApp,
        theme: ThemePreference,
    ) -> (Vec<String>, Vec<egui::Color32>) {
        painted_shapes_for(app, theme, false)
    }

    fn painted_window_for(
        app: &mut SyncPlusApp,
        theme: ThemePreference,
    ) -> (Vec<String>, Vec<egui::Color32>) {
        painted_shapes_for(app, theme, true)
    }

    fn painted_shapes_for(
        app: &mut SyncPlusApp,
        theme: ThemePreference,
        include_sidebar: bool,
    ) -> (Vec<String>, Vec<egui::Color32>) {
        painted_shapes_for_size(app, theme, include_sidebar, None)
    }

    fn painted_shapes_for_size(
        app: &mut SyncPlusApp,
        theme: ThemePreference,
        include_sidebar: bool,
        screen: Option<egui::Vec2>,
    ) -> (Vec<String>, Vec<egui::Color32>) {
        app.set_theme(theme);
        let context = egui::Context::default();
        let mut input = egui::RawInput::default();
        if let Some(size) = screen {
            input.screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size));
        }
        let output = context.run_ui(input, |context| {
            app.apply_theme(context);
            if include_sidebar {
                let ctx = context.clone();
                egui::Panel::left("workspace-sidebar").show(context, |ui| {
                    app.draw_sidebar(ui);
                    app.draw_sidebar_actions(ui, &ctx);
                });
            }
            egui::CentralPanel::default().show(context, |ui| app.draw_central_content(ui));
        });
        let mut texts = Vec::new();
        let mut colors = Vec::new();
        for clipped_shape in &output.shapes {
            collect_painted_text(&clipped_shape.shape, &mut texts);
            collect_painted_colors(&clipped_shape.shape, &mut colors);
        }
        output.drop_without_applying_deltas();
        (texts, colors)
    }

    fn app_with_saved_profile() -> SyncPlusApp {
        let mut syncplus = app();
        let profile = SyncProfile::new(
            "Documents backup",
            Peer::new("source", PathBuf::from("/source")),
            Peer::new("destination", PathBuf::from("/destination")),
        );
        let persisted = syncplus.store.create_profile(&profile).expect("profile");
        syncplus.profiles = syncplus.store.list_profiles().expect("profiles");
        syncplus.form = ProfileForm::from_persisted(&persisted);
        syncplus.show_welcome();
        syncplus
    }

    fn assert_no_forbidden_hues(colors: &[egui::Color32], screen: &str, appearance: &str) {
        for color in colors {
            let opaque = egui::Color32::from_rgb(color.r(), color.g(), color.b());
            assert_ne!(
                opaque, FORBIDDEN_MAGENTA,
                "{appearance} {screen} painted magenta"
            );
            assert_ne!(
                opaque, FORBIDDEN_NEON_MINT,
                "{appearance} {screen} painted neon mint"
            );
            assert_ne!(opaque, FORBIDDEN_TEAL, "{appearance} {screen} painted teal");
        }
    }

    #[test]
    fn theme_preference_is_persisted_in_application_database() {
        let store = RunEvidenceStore::open_in_memory().expect("database");
        let mut app = SyncPlusApp::new_with_store(store).expect("app");
        for theme in [
            ThemePreference::Light,
            ThemePreference::Dark,
            ThemePreference::System,
        ] {
            app.set_theme(theme);
            assert_eq!(app.theme(), theme);
        }
    }

    #[test]
    fn switching_appearance_restyles_window_tokens_immediately() {
        let mut app = app();
        let context = egui::Context::default();
        let expected = BrandTheme::desktop();

        app.set_theme(ThemePreference::Dark);
        app.apply_theme(&context);
        context.all_styles_mut(|style| {
            assert!(!style.visuals.dark_mode);
            assert_eq!(style.visuals.panel_fill, expected.surface);
            assert_eq!(style.visuals.window_fill, expected.surface);
            assert_eq!(style.visuals.selection.stroke.color, expected.primary);
            assert_eq!(style.visuals.hyperlink_color, expected.companion);
            assert_eq!(style.visuals.error_fg_color, expected.danger);
            assert_eq!(style.visuals.warn_fg_color, expected.warning);
            assert_ne!(
                style.visuals.widgets.hovered.bg_stroke.color,
                FORBIDDEN_MAGENTA
            );
        });

        app.set_theme(ThemePreference::Light);
        app.apply_theme(&context);
        context.all_styles_mut(|style| {
            assert_eq!(style.visuals.panel_fill, expected.surface);
            assert_eq!(style.visuals.window_fill, expected.surface);
            assert_eq!(style.visuals.selection.stroke.color, expected.primary);
        });
    }

    #[test]
    fn representative_screens_render_in_both_appearances() {
        let screens: [(&str, fn(&mut SyncPlusApp), &[&str]); 7] = [
            (
                "Overview",
                |app| app.show_welcome(),
                &[
                    crate::chrome::EMPTY_OVERVIEW_TITLE,
                    crate::chrome::EMPTY_OVERVIEW_PRIMARY,
                ],
            ),
            ("Profiles", |app| app.show_profiles(), &["Profiles"]),
            (
                "Settings",
                |app| app.show_settings(),
                &["Workflow mode", "Simple Mode", "Advanced Mode"],
            ),
            ("wizard", |app| app.start_new_profile(), &["Sync method"]),
            (
                "Sync workspace",
                |app| app.show_sync_workspace(),
                &["Synchronise", "One-Way Sync", "Source folder"],
            ),
            (
                "Run Reports",
                |app| app.show_reports(),
                &["Recovery Review"],
            ),
            (
                "Help",
                |app| app.show_help(HelpTopic::Recovery),
                &["Recovery Review"],
            ),
        ];

        for theme in [ThemePreference::Light, ThemePreference::Dark] {
            let appearance = match theme {
                ThemePreference::Light => "light",
                ThemePreference::Dark => "dark",
                ThemePreference::System => "system",
            };
            for (screen, setup, required) in screens {
                let mut app = app();
                setup(&mut app);
                let (texts, colors) = painted_output_for(&mut app, theme);
                let joined = texts.join("\n");
                for needle in required {
                    assert!(
                        texts.iter().any(|text| text.contains(needle)),
                        "{appearance} {screen} missing {needle:?} in {joined}"
                    );
                }
                assert_no_forbidden_hues(&colors, screen, appearance);
            }
        }
    }

    #[test]
    fn empty_and_populated_overview_are_evidenced_in_both_appearances() {
        for theme in [ThemePreference::Light, ThemePreference::Dark] {
            let appearance = match theme {
                ThemePreference::Light => "light",
                ThemePreference::Dark => "dark",
                ThemePreference::System => "system",
            };
            let mut empty = app();
            empty.show_welcome();
            let (texts, colors) = painted_window_for(&mut empty, theme);
            let joined = texts.join("\n");
            assert!(
                texts
                    .iter()
                    .any(|text| text.contains(crate::chrome::EMPTY_OVERVIEW_TITLE)),
                "{appearance} empty Overview missing title in {joined}"
            );
            assert!(
                texts
                    .iter()
                    .any(|text| text.contains(crate::chrome::EMPTY_OVERVIEW_PRIMARY)),
                "{appearance} empty Overview missing primary action in {joined}"
            );
            assert!(
                texts
                    .iter()
                    .any(|text| text.contains(crate::chrome::EMPTY_OVERVIEW_KICKER)),
                "{appearance} empty Overview missing trusted-transfer copy in {joined}"
            );
            assert!(
                texts.iter().any(|text| text.contains("Files transferred")),
                "{appearance} empty Overview missing Files transferred in {joined}"
            );
            assert!(
                texts.iter().any(|text| text.contains("Active profiles")),
                "{appearance} empty Overview missing Active profiles in {joined}"
            );
            assert!(
                texts.iter().any(|text| text.contains("Source folder")),
                "{appearance} empty Overview missing Source folder in {joined}"
            );
            assert!(
                texts.iter().any(|text| text.contains("Destination folder")),
                "{appearance} empty Overview missing Destination folder in {joined}"
            );
            assert!(
                texts.iter().any(|text| text.contains("Settings")),
                "{appearance} chrome missing Settings in {joined}"
            );
            assert!(
                texts.iter().any(|text| text.contains("Exit")),
                "{appearance} chrome missing quiet Exit in {joined}"
            );
            assert!(
                !texts.iter().any(|text| text.trim() == "Recovery Review"),
                "{appearance} Recovery Review remained a permanent nav item in {joined}"
            );
            assert!(
                !joined.contains("in rhythm."),
                "{appearance} empty Overview kept marketing display type"
            );
            assert_no_forbidden_hues(&colors, "empty Overview", appearance);

            let mut populated = app_with_saved_profile();
            let (texts, colors) = painted_window_for(&mut populated, theme);
            let joined = texts.join("\n");
            assert!(
                texts
                    .iter()
                    .any(|text| text.contains(crate::chrome::EMPTY_OVERVIEW_TITLE)),
                "{appearance} populated Overview missing welcome title in {joined}"
            );
            assert!(
                texts
                    .iter()
                    .any(|text| text.contains(crate::chrome::EMPTY_OVERVIEW_PRIMARY)),
                "{appearance} populated Overview missing Create Sync Profile now in {joined}"
            );
            assert!(
                texts.iter().any(|text| text.contains("Documents backup")),
                "{appearance} populated Overview missing Sync Profile in {joined}"
            );
            assert!(
                texts.iter().any(|text| text.contains("Source folder")),
                "{appearance} populated Overview missing Source folder in {joined}"
            );
            assert!(
                texts.iter().any(|text| text.contains("Destination folder")),
                "{appearance} populated Overview missing Destination folder in {joined}"
            );
            assert!(
                texts
                    .iter()
                    .any(|text| text.contains(crate::chrome::NO_SYNC_RUN_YET)),
                "{appearance} populated Overview missing last Sync Run in {joined}"
            );
            assert!(
                texts
                    .iter()
                    .any(|text| text.contains(crate::chrome::NEXT_ACTION_REVIEW_PLAN)),
                "{appearance} populated Overview missing next safe action in {joined}"
            );
            assert!(
                texts
                    .iter()
                    .any(|text| text.contains(crate::chrome::PRIMARY_SYNCHRONISE)),
                "{appearance} populated Overview missing Synchronise in {joined}"
            );
            assert!(
                !joined.contains("in rhythm.") && !joined.contains("A calmer way to"),
                "{appearance} populated Overview kept marketing display type"
            );
            assert_no_forbidden_hues(&colors, "populated Overview", appearance);
        }
    }

    #[test]
    fn sync_workspace_loads_the_selected_profile_and_keeps_reports_separate() {
        let mut app = app_with_saved_profile();
        app.show_sync_workspace();
        let (texts, _) = painted_output_for(&mut app, ThemePreference::Dark);
        let joined = texts.join("\n");
        assert!(
            joined.contains("Synchronise")
                && joined.contains("Options")
                && joined.contains("Review")
                && joined.contains("Report"),
            "Sync workspace missing Synchronise, Options, Review, and Report tabs in {joined}"
        );
        assert!(
            joined.contains(workspace::ONE_WAY_TITLE),
            "Sync workspace missing One-Way Sync method card in {joined}"
        );
        assert!(
            joined.contains("Source folder") && joined.contains("Destination folder"),
            "Sync workspace missing the two folder pickers in {joined}"
        );
        assert!(
            joined.contains("Browse"),
            "Sync workspace missing folder browse in {joined}"
        );
        assert!(
            !texts.iter().any(|text| text.trim() == "Advance"),
            "Sync workspace must not use an Advance tab in {joined}"
        );
        assert!(
            joined.contains("Check folders") || joined.contains("Dry run · Analyze"),
            "Sync workspace missing Fresh Analysis in {joined}"
        );
        assert!(
            joined.contains("Save profile"),
            "Sync workspace missing profile save in {joined}"
        );
        assert!(
            joined.contains("This computer"),
            "Sync workspace missing compact folder location choice in {joined}"
        );
        assert!(
            !joined.contains("No arbitrary commands") && !joined.contains("Help: Profile guidance"),
            "Sync workspace kept the verbose header dump in {joined}"
        );
        let typical = Some(egui::vec2(1280.0, 720.0));
        let (texts, _) = painted_shapes_for_size(&mut app, ThemePreference::Dark, false, typical);
        let joined = texts.join("\n");
        assert!(
            joined.contains("Source folder")
                && joined.contains("Destination folder")
                && joined.contains("Task name"),
            "typical window must keep the two-folder setup on Synchronise, got {joined}"
        );
        app.workspace_tab = WorkspaceTab::Options;
        let (texts, _) = painted_output_for(&mut app, ThemePreference::Dark);
        let joined = texts.join("\n");
        assert!(
            joined.contains("Exclusions") && joined.contains("*.tmp"),
            "Options missing the single exclusion list in {joined}"
        );
        assert!(
            !joined.contains("Help & safety"),
            "Options still dumped Help & safety in {joined}"
        );
        app.workspace_tab = WorkspaceTab::Review;
        let (texts, _) = painted_output_for(&mut app, ThemePreference::Dark);
        let joined = texts.join("\n");
        assert!(
            joined.contains("No plan yet") && joined.contains("Dry run reads both folders"),
            "Review tab missing a useful empty state in {joined}"
        );
        assert!(
            joined.contains("Documents backup"),
            "Sync workspace missing the selected Sync Profile in {joined}"
        );
        assert!(
            !joined.contains("Sync Runs and Recovery Review"),
            "Sync workspace still dumped historical Run Reports in {joined}"
        );
        app.show_profiles();
        let (texts, _) = painted_output_for(&mut app, ThemePreference::Dark);
        let joined = texts.join("\n");
        assert!(
            joined.contains("Open Sync workspace"),
            "Profiles missing Open Sync workspace in {joined}"
        );
        assert!(
            !joined.contains("Dry run · Analyze"),
            "Profiles still hosted Fresh Analysis in {joined}"
        );
        app.show_reports();
        let (texts, _) = painted_output_for(&mut app, ThemePreference::Dark);
        let joined = texts.join("\n");
        assert!(
            joined.contains("Run Reports"),
            "Reports missing Run Reports in {joined}"
        );
    }

    #[test]
    fn save_profile_is_inactive_until_the_loaded_form_changes() {
        let mut app = app_with_saved_profile();
        app.show_sync_workspace();
        assert!(
            !app.profile_form_is_dirty(),
            "a freshly loaded Sync Profile should not look unsaved"
        );
        app.form.name = "Renamed backup".to_owned();
        assert!(
            app.profile_form_is_dirty(),
            "editing a field should make Save available"
        );
    }

    #[test]
    fn workspace_help_and_confirmation_render_at_minimum_and_typical_widths() {
        let screens: [(&str, fn(&mut SyncPlusApp), &[&str]); 3] = [
            (
                "wizard",
                |app| app.start_new_profile(),
                &["Upcoming", "Current step"],
            ),
            (
                "Sync workspace",
                |app| app.show_sync_workspace(),
                &["Sync workspace", "Save profile"],
            ),
            (
                "Help",
                |app| app.show_help(HelpTopic::GettingStarted),
                &["Help & Support"],
            ),
        ];
        for width in [960.0_f32, 1280.0_f32] {
            for theme in [ThemePreference::Light, ThemePreference::Dark] {
                for (screen, setup, required) in screens {
                    let mut app = app();
                    setup(&mut app);
                    let (texts, colors) = painted_shapes_for_size(
                        &mut app,
                        theme,
                        false,
                        Some(egui::vec2(width, 600.0)),
                    );
                    let joined = texts.join("\n");
                    for needle in required {
                        assert!(
                            texts.iter().any(|text| text.contains(needle)),
                            "{width} {screen} missing {needle:?} in {joined}"
                        );
                    }
                    assert_no_forbidden_hues(&colors, screen, "appearance");
                }
            }
        }
    }

    #[test]
    fn quit_dialog_copy_keeps_recovery_review_and_inherits_appearance_tokens() {
        assert!(QUIT_ACTIVE_RUN_COPY.contains("Recovery Review"));
        assert!(QUIT_STOPPING_COPY.contains("Recovery Review"));
        let mut app = app();
        let context = egui::Context::default();
        let expected = BrandTheme::desktop();
        for theme in [ThemePreference::Dark, ThemePreference::Light] {
            app.set_theme(theme);
            app.apply_theme(&context);
            context.all_styles_mut(|style| {
                assert_eq!(style.visuals.window_fill, expected.surface);
                assert_eq!(style.visuals.panel_fill, expected.surface);
                assert!(!style.visuals.dark_mode);
            });
        }
    }

    #[test]
    fn safety_copy_keeps_labels_and_does_not_rely_on_colour_alone() {
        assert_eq!(
            run_report_status_label(RunReportStatus::RecoveryReview),
            "Recovery Review required"
        );
        assert_eq!(
            run_report_status_label(RunReportStatus::Completed),
            "Completed"
        );
        assert_eq!(run_report_status_label(RunReportStatus::Blocked), "Blocked");
        assert!(run_recovery_message(RunReportStatus::Interrupted).contains("Recovery Review"));
        assert!(
            help_entry(HelpTopic::PlanAndConfirmation)
                .what
                .contains("Execution Confirmation")
        );
        assert!(
            help_entry(HelpTopic::Recovery)
                .title
                .contains("Recovery Review")
        );
        assert_eq!(PATH_RISK_WARNING_LABEL, "Path Risk Warning");
    }

    #[test]
    fn precheck_diagnostic_identifies_scope_and_safe_next_action() {
        let (mut form, _source, base) = filesystem_form();
        let missing = base.join("missing-source");
        form.peer_a.local_path = missing.display().to_string();
        let profile = form.build().expect("valid profile with unavailable source");
        let precheck = RunPrecheck::check(&profile, &LocalPrecheckProbe::default())
            .expect("precheck returns blockers");
        let blocker = precheck.blockers().first().expect("source blocker");

        let diagnostic = format_precheck_diagnostic(&profile, blocker);
        assert!(diagnostic.contains("Profile: Filesystem review"));
        assert!(diagnostic.contains("Peer: Source"));
        assert!(diagnostic.contains("Account: not applicable (local peer)"));
        assert!(diagnostic.contains("Scope:"));
        assert!(diagnostic.contains("Reason:"));
        assert!(diagnostic.contains("Next action:"));
        assert!(!diagnostic.contains("test-only-secret"));
        assert!(!diagnostic.contains("file-content-sentinel"));

        fs::remove_dir_all(base).expect("test directory cleanup");
    }

    #[test]
    fn ssh_precheck_message_identifies_peer_account_scope_and_next_action() {
        let mut form = valid_form();
        form.peer_b.kind = EndpointKind::Ssh;
        form.peer_b.server = "backup.example.com".to_owned();
        form.peer_b.username = "sync-user".to_owned();
        form.peer_b.remote_path = "/srv/backup".to_owned();
        form.peer_b.authentication = AuthenticationForm::Agent;
        let profile = form.build().expect("valid SSH profile");

        let message = SyncPlusApp::fresh_local_precheck(&profile)
            .expect_err("SSH precheck requires the typed SSH workflow");
        assert!(message.contains("Profile: Documents backup"));
        assert!(message.contains("Peer: Backup disk (account sync-user@backup.example.com:22)"));
        assert!(message.contains("Account: sync-user"));
        assert!(message.contains("Scope: /srv/backup"));
        assert!(message.contains("Reason:"));
        assert!(message.contains("Next action:"));
        assert!(!message.contains("test-only-secret"));
        assert!(!message.contains("private-key-material"));
        assert!(!message.contains("file-content-sentinel"));
    }
}
