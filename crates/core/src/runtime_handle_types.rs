use super::*;
use std::sync::Arc;

pub(super) enum ControlCommand {
    BeginHearingSession {
        generation: u64,
        cancellation: CancellationToken,
        response: oneshot::Sender<
            Result<(String, crate::hearing_ingestion::HearingAudioIngestion), RuntimeError>,
        >,
    },
    Observe(ObserveRequest),
    Heartbeat {
        stagnation: Option<crate::state::StagnationObservation>,
        cancellation: CancellationToken,
        response: oneshot::Sender<Result<ObservationRecord, RuntimeError>>,
    },
    CompanionObservations {
        observations: Vec<ObservationRecord>,
        context_notice: Option<String>,
        cancellation: CancellationToken,
        response: oneshot::Sender<Result<CompanionObservationResult, RuntimeError>>,
    },
    ProcessCompanionMailbox {
        cancellation: CancellationToken,
        response: oneshot::Sender<Result<CompanionResponse, RuntimeError>>,
    },
    JudgeFeed {
        event_id: String,
        input_id: String,
        sign: crate::judge::JudgeFeedSign,
        strength: f64,
        cancelled: bool,
        response: oneshot::Sender<Result<crate::judge::JudgeFeedApplyResult, RuntimeError>>,
    },
    JudgeCompleted {
        generation: u64,
        decision: crate::judge::JudgeDecision,
    },
    ReplaceCompanion {
        companion: Box<CompanionAgent>,
        config: Option<Box<Config>>,
        response: oneshot::Sender<Result<u64, RuntimeError>>,
    },
    ConsolidateMemory {
        period: String,
        response: oneshot::Sender<Result<u64, RuntimeError>>,
    },
}

pub(super) struct ObserveRequest {
    pub(super) frames: Vec<ObservationFrameInput>,
    pub(super) capture_directories: Option<Arc<Vec<tempfile::TempDir>>>,
    pub(super) audio: Vec<crate::state::AudioObservation>,
    pub(super) user_input_sequence: Option<u64>,
    pub(super) allow_companion_delivery: bool,
    pub(super) cancellation: CancellationToken,
    pub(super) response: oneshot::Sender<Result<ObservationRecord, RuntimeError>>,
}

pub(super) struct UserQueueCommand {
    pub(super) input_id: String,
    pub(super) response: Option<oneshot::Sender<Result<CompanionResponse, RuntimeError>>>,
}

pub(super) enum UserCommand {
    Enqueue(Box<UserQueueCommand>),
    WorkOfferDeclined {
        response: oneshot::Sender<Result<(), RuntimeError>>,
    },
}

pub(super) enum PriorityCommand {
    ResetCompanionEmotions {
        response: oneshot::Sender<Result<(), RuntimeError>>,
    },
    CancelUser {
        input_id: Option<String>,
        response: oneshot::Sender<Result<(), RuntimeError>>,
    },
    RetryUser {
        input_id: Option<String>,
        response: oneshot::Sender<Result<String, RuntimeError>>,
    },
    UpdateConfig {
        config: Box<Config>,
        response: oneshot::Sender<Result<u64, RuntimeError>>,
    },
    UpdateConfigWithoutFactory {
        config: Box<Config>,
        response: oneshot::Sender<Result<u64, RuntimeError>>,
    },
    UpdateWorkConfig {
        work: crate::work::WorkConfig,
        config_revision: Option<u64>,
        response: oneshot::Sender<Result<u64, RuntimeError>>,
    },
    UpdateWatchEnabled {
        enabled: bool,
        config_revision: Option<u64>,
        response: oneshot::Sender<Result<u64, RuntimeError>>,
    },
    UpdateKeymap {
        keymap: crate::config::KeymapConfig,
        config_revision: u64,
        response: oneshot::Sender<Result<u64, RuntimeError>>,
    },
    UpdateAudioConfig {
        audio: crate::config::AudioConfig,
        config_revision: u64,
        response: oneshot::Sender<Result<u64, RuntimeError>>,
    },
    ReplaceConfig {
        config: Box<Config>,
        agents: Box<RuntimeAgents>,
        response: oneshot::Sender<Result<u64, RuntimeError>>,
    },
    EnterDegraded {
        error: RuntimeLastError,
        response: oneshot::Sender<Result<u64, RuntimeError>>,
    },
    Quiesce {
        response: oneshot::Sender<Result<u64, RuntimeError>>,
        clear_user_state: bool,
    },
    DeleteConversationLogDay {
        paths: Box<crate::config::ConfigPaths>,
        date: chrono::NaiveDate,
        response: oneshot::Sender<Result<(), RuntimeError>>,
    },
}

impl PriorityCommand {
    pub(super) fn config_update(&self) -> Option<&Config> {
        match self {
            Self::UpdateConfig { config, .. }
            | Self::UpdateConfigWithoutFactory { config, .. }
            | Self::ReplaceConfig { config, .. } => Some(config),
            _ => None,
        }
    }

    pub(super) fn reject_config_update(self, error: RuntimeError) {
        let response = match self {
            Self::UpdateConfig { response, .. }
            | Self::UpdateConfigWithoutFactory { response, .. }
            | Self::ReplaceConfig { response, .. } => response,
            _ => unreachable!("only config update commands are validated"),
        };
        let _ = response.send(Err(error));
    }

    pub(super) fn cancellation_reason(&self) -> &'static str {
        match self {
            Self::ResetCompanionEmotions { .. } => "emotion-reset",
            Self::CancelUser { .. } => "user-cancel",
            Self::RetryUser { .. } => "user-retry",
            Self::UpdateConfig { .. }
            | Self::UpdateConfigWithoutFactory { .. }
            | Self::ReplaceConfig { .. }
            | Self::UpdateKeymap { .. } => "config-update",
            Self::UpdateWorkConfig { .. } => "work-config",
            Self::UpdateWatchEnabled { .. } => "watch-intent",
            Self::UpdateAudioConfig { .. } => "audio-config",
            Self::EnterDegraded { .. } => "degraded",
            Self::Quiesce { .. } => "quiesce",
            Self::DeleteConversationLogDay { .. } => "conversation-log-delete",
        }
    }
}

#[derive(Clone)]
pub struct RuntimeHandle {
    pub(super) control_tx: mpsc::Sender<ControlCommand>,
    pub(super) priority_tx: mpsc::Sender<PriorityCommand>,
    pub(super) user_tx: mpsc::Sender<UserCommand>,
    pub(super) cancellation: CancellationToken,
    pub(super) operation_cancellation: std::sync::Arc<OperationCancellation>,
    pub(super) watch_scope_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub(super) watch_scope_cancellation: std::sync::Arc<std::sync::Mutex<CancellationToken>>,
    pub(super) user_input_sequence: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub(super) watch_scope_commit_lock: std::sync::Arc<std::sync::Mutex<()>>,
    pub(super) turn_commit_lock: std::sync::Arc<std::sync::Mutex<()>>,
    pub(super) snapshot_rx: watch::Receiver<RuntimeSnapshot>,
    pub(super) config_rx: watch::Receiver<Config>,
    pub(super) user_preparer:
        std::sync::Arc<std::sync::RwLock<Option<crate::companion::user::UserMessagePreparer>>>,
    pub(super) judge_trace_store: crate::judge::JudgeTraceStore,
}

pub struct ProviderStartGate {
    operation_cancellation: std::sync::Arc<OperationCancellation>,
    active: bool,
}

impl ProviderStartGate {
    pub(super) fn new(operation_cancellation: std::sync::Arc<OperationCancellation>) -> Self {
        operation_cancellation.block_provider_starts();
        Self {
            operation_cancellation,
            active: true,
        }
    }

    pub(super) fn new_for_config_update(
        operation_cancellation: std::sync::Arc<OperationCancellation>,
    ) -> Self {
        operation_cancellation.block_provider_starts_for_config_update();
        Self {
            operation_cancellation,
            active: true,
        }
    }

    pub fn release(mut self) {
        self.operation_cancellation.unblock_provider_starts();
        self.active = false;
    }
}

impl Drop for ProviderStartGate {
    fn drop(&mut self) {
        if self.active {
            self.operation_cancellation.unblock_provider_starts();
        }
    }
}
