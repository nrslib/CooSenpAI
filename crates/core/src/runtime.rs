use crate::companion::{
    AttachmentOcrFailureKind, CompanionAgent, CompanionError, CompanionResponse,
};
use crate::config::{invalidates_running_operations, validate_config, Config, ConfigPaths};
use crate::judge::JudgeAgent;
use crate::locale::{text, Locale, TextKey};
use crate::memory::{MemoryService, MemoryStatus};
use crate::observer::{
    ObservationFrameInput, ObserverAgent, ObserverError, ObserverExecutionAttempt,
};
use crate::ports::RuntimeLogger;
use crate::provider::ProviderUsage;
use crate::state::ObservationRecord;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[path = "runtime_support.rs"]
mod support;
pub use support::empty_runtime;
use support::{
    config_update_last_error, control_uses_observer, drain_closed_commands,
    initialization_error_kind, linked_cancellation,
};
#[path = "runtime_control_operation.rs"]
mod control_operation;
#[path = "runtime_initialization.rs"]
mod initialization;
#[path = "runtime_microphone_commands.rs"]
mod microphone_commands;
#[path = "runtime_observation_handle.rs"]
mod observation_handle;
#[path = "runtime_operation.rs"]
mod operation;
#[path = "runtime_operation_state.rs"]
mod operation_state;
use operation_state::{
    wait_for_running, AppendPendingResult, CancellationResult, OperationCancellation,
    OperationLane, PendingUserDrain, RunningOperation, StartResult,
};
#[path = "runtime_types.rs"]
mod types;
pub use crate::judge::JudgeDecision;
pub use crate::judge::JudgeFeedApplyResult;
pub use types::{
    CompanionDecision, CompanionObservationResult, ObservationDelivery, ObserverExecution,
    ObserverExecutionRole, RuntimeAgents, RuntimeAttachmentOcrFailure, RuntimeError,
    RuntimeErrorKind, RuntimeErrorSource, RuntimeFactory, RuntimeLastError, RuntimePhase,
    RuntimeSnapshot, RuntimeUserResponseFailure, UserInterruption,
};
#[path = "runtime_handle_types.rs"]
mod handle_types;
use handle_types::{
    ControlCommand, ObserveRequest, PriorityCommand, UserCommand, UserQueueCommand,
};
pub use handle_types::{ProviderStartGate, RuntimeHandle};
#[path = "runtime_stream.rs"]
mod stream;
use stream::{ProviderStreamUpdate, RuntimeProviderEvents};
#[path = "runtime_thought.rs"]
mod thought;
#[path = "runtime_user_handle.rs"]
mod user_handle;
#[path = "runtime_watch_scope.rs"]
mod watch_scope;

const COMMAND_CAPACITY: usize = 64;
const MAX_QUEUED_USER_COMMANDS_PER_TURN: usize = COMMAND_CAPACITY;
const MAX_QUEUED_CONTROL_COMMANDS_PER_TURN: usize = 8;

impl RuntimeHandle {
    pub async fn delete_conversation_log_day(
        &self,
        paths: ConfigPaths,
        date: chrono::NaiveDate,
    ) -> Result<(), RuntimeError> {
        self.ensure_open()?;
        let (response, result) = oneshot::channel();
        self.priority_tx
            .send(PriorityCommand::DeleteConversationLogDay {
                paths: Box::new(paths),
                date,
                response,
            })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }

    pub async fn reset_companion_emotions(&self) -> Result<(), RuntimeError> {
        self.ensure_open()?;
        let (response, result) = oneshot::channel();
        self.priority_tx
            .send(PriorityCommand::ResetCompanionEmotions { response })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }
    pub async fn update_config(&self, config: Config) -> Result<u64, RuntimeError> {
        self.ensure_open()?;
        validate_config(&config).map_err(RuntimeError::from)?;
        let (response, result) = oneshot::channel();
        self.priority_tx
            .send(PriorityCommand::UpdateConfig {
                config: Box::new(config),
                response,
            })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }

    pub async fn replace_config(
        &self,
        config: Config,
        agents: RuntimeAgents,
    ) -> Result<u64, RuntimeError> {
        self.ensure_open()?;
        validate_config(&config).map_err(RuntimeError::from)?;
        let (response, result) = oneshot::channel();
        self.priority_tx
            .send(PriorityCommand::ReplaceConfig {
                config: Box::new(config),
                agents: Box::new(agents),
                response,
            })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }

    pub async fn enter_degraded(&self, error: RuntimeLastError) -> Result<u64, RuntimeError> {
        self.ensure_open()?;
        self.cancel_operations();
        let (response, result) = oneshot::channel();
        self.priority_tx
            .send(PriorityCommand::EnterDegraded { error, response })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }

    pub async fn consolidate_memory(&self, period: String) -> Result<u64, RuntimeError> {
        self.ensure_open()?;
        let (response, result) = oneshot::channel();
        self.control_tx
            .send(ControlCommand::ConsolidateMemory { period, response })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }

    pub async fn feed_judge(
        &self,
        input_id: String,
        sign: crate::judge::JudgeFeedSign,
        strength: f64,
    ) -> Result<(), RuntimeError> {
        self.feed_judge_with_event(input_id, sign, strength)
            .await
            .map(|_| ())
    }

    pub async fn feed_judge_with_event(
        &self,
        input_id: String,
        sign: crate::judge::JudgeFeedSign,
        strength: f64,
    ) -> Result<String, RuntimeError> {
        self.ensure_open()?;
        let event_id = format!("coosenpai:explicit:{}", uuid::Uuid::new_v4());
        self.feed_judge_with_event_id(event_id.clone(), input_id, sign, strength)
            .await?;
        Ok(event_id)
    }

    pub async fn feed_judge_with_event_id(
        &self,
        event_id: String,
        input_id: String,
        sign: crate::judge::JudgeFeedSign,
        strength: f64,
    ) -> Result<(), RuntimeError> {
        self.feed_judge_with_event_id_result(event_id, input_id, sign, strength)
            .await
            .map(|_| ())
    }

    pub async fn feed_judge_with_event_id_result(
        &self,
        event_id: String,
        input_id: String,
        sign: crate::judge::JudgeFeedSign,
        strength: f64,
    ) -> Result<JudgeFeedApplyResult, RuntimeError> {
        self.send_judge_feed(event_id, input_id, sign, strength, false)
            .await
    }

    pub async fn correct_judge_feed(
        &self,
        event_id: String,
        input_id: String,
        sign: crate::judge::JudgeFeedSign,
        strength: f64,
    ) -> Result<(), RuntimeError> {
        self.correct_judge_feed_result(event_id, input_id, sign, strength)
            .await
            .map(|_| ())
    }

    pub async fn correct_judge_feed_result(
        &self,
        event_id: String,
        input_id: String,
        sign: crate::judge::JudgeFeedSign,
        strength: f64,
    ) -> Result<JudgeFeedApplyResult, RuntimeError> {
        self.send_judge_feed(event_id, input_id, sign, strength, false)
            .await
    }

    pub async fn cancel_judge_feed(
        &self,
        event_id: String,
        input_id: String,
        sign: crate::judge::JudgeFeedSign,
        strength: f64,
    ) -> Result<(), RuntimeError> {
        self.cancel_judge_feed_result(event_id, input_id, sign, strength)
            .await
            .map(|_| ())
    }

    pub async fn cancel_judge_feed_result(
        &self,
        event_id: String,
        input_id: String,
        sign: crate::judge::JudgeFeedSign,
        strength: f64,
    ) -> Result<JudgeFeedApplyResult, RuntimeError> {
        self.send_judge_feed(event_id, input_id, sign, strength, true)
            .await
    }

    async fn send_judge_feed(
        &self,
        event_id: String,
        input_id: String,
        sign: crate::judge::JudgeFeedSign,
        strength: f64,
        cancelled: bool,
    ) -> Result<JudgeFeedApplyResult, RuntimeError> {
        self.ensure_open()?;
        let (response, result) = oneshot::channel();
        self.control_tx
            .send(ControlCommand::JudgeFeed {
                event_id,
                input_id,
                sign,
                strength,
                cancelled,
                response,
            })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }

    pub fn snapshot(&self) -> RuntimeSnapshot {
        self.snapshot_rx.borrow().clone()
    }

    pub fn brain_activity_history(&self) -> crate::brain_activity::BrainActivityHistory {
        self.judge_trace_store.brain_activity_history()
    }

    pub fn brain_activity_record(
        &self,
        generation: u64,
        record_id: u64,
        input_id: &str,
    ) -> Option<crate::brain_activity::BrainActivityRecord> {
        self.judge_trace_store
            .brain_activity_record(generation, record_id, input_id)
    }

    pub fn brain_activity_for_input(
        &self,
        input_id: &str,
    ) -> Option<crate::brain_activity::BrainActivityObservation> {
        self.judge_trace_store.brain_activity_for_input(input_id)
    }

    pub fn judge_trace_for_input(&self, input_id: &str) -> Option<crate::judge::JudgeTrace> {
        self.judge_trace_store.get(input_id)
    }

    pub fn judge_trace_for_observation(
        &self,
        observation_id: &str,
    ) -> Option<crate::judge::JudgeTrace> {
        self.judge_trace_store.get_for_observation(observation_id)
    }

    pub fn install_fixture_judge_trace(
        &self,
        observation: &crate::state::ObservationRecord,
        trace: crate::judge::JudgeTrace,
    ) {
        self.judge_trace_store.insert_for_fixture(trace);
        self.judge_trace_store.associate_observation(observation);
    }

    pub fn subscribe_snapshots(&self) -> watch::Receiver<RuntimeSnapshot> {
        self.snapshot_rx.clone()
    }

    pub fn config(&self) -> Config {
        self.config_rx.borrow().clone()
    }

    pub fn request_shutdown(&self) {
        self.cancellation.cancel();
    }

    pub fn cancel_operations(&self) {
        self.operation_cancellation.cancel_current();
    }

    pub(super) fn cancel_operations_for_config_update(&self) {
        self.operation_cancellation
            .cancel_current_for_config_update();
    }

    pub fn block_provider_starts(&self) -> ProviderStartGate {
        ProviderStartGate::new(self.operation_cancellation.clone())
    }

    pub fn block_provider_starts_for_config_change(
        &self,
        next: &Config,
    ) -> Option<ProviderStartGate> {
        invalidates_running_operations(&self.config_rx.borrow(), next)
            .then(|| self.block_provider_starts_for_config_update())
    }

    fn block_provider_starts_for_config_update(&self) -> ProviderStartGate {
        ProviderStartGate::new_for_config_update(self.operation_cancellation.clone())
    }

    pub async fn shutdown(&self) -> Result<(), RuntimeError> {
        self.request_shutdown();
        let mut snapshot_rx = self.snapshot_rx.clone();
        loop {
            if snapshot_rx.borrow().phase == RuntimePhase::Stopping {
                return Ok(());
            }
            snapshot_rx
                .changed()
                .await
                .map_err(|_| RuntimeError::ResponseDropped)?;
        }
    }

    fn ensure_open(&self) -> Result<(), RuntimeError> {
        if self.cancellation.is_cancelled() {
            Err(RuntimeError::Closed)
        } else {
            Ok(())
        }
    }
}

enum ProviderBuildStatus {
    Ready,
    Failed { since: Instant, failures: u64 },
    // provider 構築が成功しても、既存の失敗表示は companion 初期化まで保持する。
    RecoveredBeforeInitialization,
}

pub struct RuntimeActor {
    observer: Option<ObserverAgent>,
    judge: std::sync::Arc<JudgeAgent>,
    companion: Option<CompanionAgent>,
    config: Config,
    full_config_revision: u64,
    revision: u64,
    pending_observations: Vec<ObservationRecord>,
    observation_delivery: ObservationDelivery,
    phase: RuntimePhase,
    observer_execution: Option<ObserverExecution>,
    observer_execution_tx: mpsc::UnboundedSender<ObserverExecutionAttempt>,
    factory: Option<std::sync::Arc<dyn RuntimeFactory>>,
    logger: Option<std::sync::Arc<dyn RuntimeLogger>>,
    initialization_retry_at: Option<Instant>,
    initialization_retry_delay: Duration,
    user_retry_at: Option<Instant>,
    user_retry_delay: Duration,
    last_error: Option<RuntimeLastError>,
    suppressed_terminal_user_failure_ids: HashSet<String>,
    provider_build_status: ProviderBuildStatus,
    memory: Option<MemoryService>,
    memory_run_at: Option<Instant>,
    operation_cancellation: std::sync::Arc<OperationCancellation>,
    watch_scope_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    watch_scope_cancellation: std::sync::Arc<std::sync::Mutex<CancellationToken>>,
    user_input_sequence: std::sync::Arc<std::sync::atomic::AtomicU64>,
    watch_scope_commit_lock: std::sync::Arc<std::sync::Mutex<()>>,
    turn_commit_lock: std::sync::Arc<std::sync::Mutex<()>>,
    companion_display_name: String,
    runtime_user_queue:
        std::sync::Arc<std::sync::Mutex<VecDeque<crate::companion_storage::PendingUserMessage>>>,
    user_command_tx: mpsc::Sender<UserCommand>,
    hearing_context: std::sync::Arc<std::sync::Mutex<crate::hearing_context::HearingContextBuffer>>,
    user_preparer:
        std::sync::Arc<std::sync::RwLock<Option<crate::companion::user::UserMessagePreparer>>>,
    active_user_message_id: Option<String>,
    cancelled_user_message_ids: Vec<String>,
    carried_cancelled_user_message_ids: Vec<String>,
    cancelled_message_status_loaded: bool,
    companion_draft: Option<String>,
    conversation_revision: u64,
    latest_companion_thought: Option<String>,
    latest_companion_decision: Option<CompanionDecision>,
    judge_generation: u64,
    latest_judge_decision: Option<crate::judge::JudgeDecision>,
    judge_trace_store: crate::judge::JudgeTraceStore,
    latest_user_interruption: Option<UserInterruption>,
    companion_decision_sequence: u64,
    latest_companion_thought_generation: Option<u64>,
    provider_usage: ProviderUsage,
    companion_recovery_pending: bool,
    companion_recovery_at: Option<Instant>,
    automatic_companion_recovery: bool,
    stream_tx: mpsc::UnboundedSender<ProviderStreamUpdate>,
    user_waiters: HashMap<String, oneshot::Sender<Result<CompanionResponse, RuntimeError>>>,
    user_work_pending: bool,
    user_commands_blocked: bool,
    user_cancel_recovery: Option<String>,
    agent_rebuild_pending: bool,
    work_offer_publication: CancellationToken,
    reused_agent_updates: support::ReusedAgentUpdates,
    reused_agent_retry_at: Option<Instant>,
}

fn update_observer_execution_attempt(
    execution: &mut Option<ObserverExecution>,
    update: &ObserverExecutionAttempt,
) -> bool {
    let Some(execution) = execution
        .as_mut()
        .filter(|execution| execution.id == update.execution_id)
    else {
        return false;
    };
    if update.attempt <= execution.attempt {
        return false;
    }
    execution.attempt = update.attempt;
    true
}

impl RuntimeActor {
    fn clear_observer_execution(&mut self, snapshot_tx: &watch::Sender<RuntimeSnapshot>) {
        if self.observer_execution.take().is_some() {
            self.revision = self.revision.saturating_add(1);
            self.publish(snapshot_tx);
        }
    }
}

impl RuntimeActor {
    pub fn spawn(
        config: Config,
        observer: Option<ObserverAgent>,
        companion: Option<CompanionAgent>,
    ) -> RuntimeHandle {
        Self::spawn_internal(
            config,
            observer,
            companion,
            None,
            None,
            CancellationToken::new(),
            None,
        )
    }

    pub fn spawn_with_factory(
        config: Config,
        observer: Option<ObserverAgent>,
        companion: Option<CompanionAgent>,
        factory: std::sync::Arc<dyn RuntimeFactory>,
    ) -> RuntimeHandle {
        Self::spawn_internal(
            config,
            observer,
            companion,
            Some(factory),
            None,
            CancellationToken::new(),
            None,
        )
    }

    pub fn spawn_with_logger(
        config: Config,
        observer: Option<ObserverAgent>,
        companion: Option<CompanionAgent>,
        logger: std::sync::Arc<dyn RuntimeLogger>,
    ) -> RuntimeHandle {
        Self::spawn_internal(
            config,
            observer,
            companion,
            None,
            Some(logger),
            CancellationToken::new(),
            None,
        )
    }

    pub fn spawn_degraded_with_logger_and_cancellation(
        config: Config,
        logger: std::sync::Arc<dyn RuntimeLogger>,
        cancellation: CancellationToken,
        error: RuntimeLastError,
    ) -> RuntimeHandle {
        Self::spawn_internal(
            config,
            None,
            None,
            None,
            Some(logger),
            cancellation,
            Some(error),
        )
    }

    pub fn spawn_with_factory_logger_and_cancellation(
        config: Config,
        observer: Option<ObserverAgent>,
        companion: Option<CompanionAgent>,
        factory: std::sync::Arc<dyn RuntimeFactory>,
        logger: std::sync::Arc<dyn RuntimeLogger>,
        cancellation: CancellationToken,
    ) -> RuntimeHandle {
        Self::spawn_internal(
            config,
            observer,
            companion,
            Some(factory),
            Some(logger),
            cancellation,
            None,
        )
    }

    pub fn spawn_agents_with_factory_logger_and_cancellation(
        config: Config,
        mut agents: RuntimeAgents,
        factory: std::sync::Arc<dyn RuntimeFactory>,
        logger: std::sync::Arc<dyn RuntimeLogger>,
        cancellation: CancellationToken,
    ) -> RuntimeHandle {
        Self::spawn_internal_with_memory(
            config,
            agents.observer.take(),
            agents.companion.take(),
            agents.memory.take(),
            agents.observation_delivery,
            Some(factory),
            Some(logger),
            cancellation,
            None,
        )
    }

    fn spawn_internal(
        config: Config,
        observer: Option<ObserverAgent>,
        companion: Option<CompanionAgent>,
        factory: Option<std::sync::Arc<dyn RuntimeFactory>>,
        logger: Option<std::sync::Arc<dyn RuntimeLogger>>,
        cancellation: CancellationToken,
        initial_error: Option<RuntimeLastError>,
    ) -> RuntimeHandle {
        Self::spawn_internal_with_memory(
            config,
            observer,
            companion,
            None,
            ObservationDelivery::Companion,
            factory,
            logger,
            cancellation,
            initial_error,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_internal_with_memory(
        config: Config,
        observer: Option<ObserverAgent>,
        companion: Option<CompanionAgent>,
        memory: Option<MemoryService>,
        observation_delivery: ObservationDelivery,
        factory: Option<std::sync::Arc<dyn RuntimeFactory>>,
        logger: Option<std::sync::Arc<dyn RuntimeLogger>>,
        cancellation: CancellationToken,
        initial_error: Option<RuntimeLastError>,
    ) -> RuntimeHandle {
        Self::spawn_internal_with_memory_and_judge(
            config,
            observer,
            companion,
            memory,
            observation_delivery,
            factory,
            logger,
            cancellation,
            initial_error,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_internal_with_memory_and_judge(
        config: Config,
        observer: Option<ObserverAgent>,
        mut companion: Option<CompanionAgent>,
        memory: Option<MemoryService>,
        observation_delivery: ObservationDelivery,
        factory: Option<std::sync::Arc<dyn RuntimeFactory>>,
        logger: Option<std::sync::Arc<dyn RuntimeLogger>>,
        cancellation: CancellationToken,
        initial_error: Option<RuntimeLastError>,
        judge_override: Option<std::sync::Arc<JudgeAgent>>,
    ) -> RuntimeHandle {
        let companion_display_name = companion.as_ref().map_or_else(
            || config.companion.display_name.clone(),
            |agent| agent.display_name().to_owned(),
        );
        if let Some(agent) = companion.take() {
            companion = Some(
                agent.with_proactive_work_offers_enabled(config.work.proactive_offers_enabled),
            );
        }
        let runtime_user_queue = std::sync::Arc::new(std::sync::Mutex::new(VecDeque::new()));
        let mut hearing_buffer = crate::hearing_context::HearingContextBuffer::default();
        hearing_buffer.set_persistent(observation_delivery == ObservationDelivery::Companion);
        let hearing_context = std::sync::Arc::new(std::sync::Mutex::new(hearing_buffer));
        if let Some(companion) = companion.as_mut() {
            companion.set_hearing_context(std::sync::Arc::clone(&hearing_context));
        }
        let user_preparer =
            std::sync::Arc::new(std::sync::RwLock::new(companion.as_ref().map(|agent| {
                agent.user_message_preparer_with_runtime_queue(runtime_user_queue.clone())
            })));
        let (control_tx, mut control_rx) = mpsc::channel(COMMAND_CAPACITY);
        let (priority_tx, mut priority_rx) = mpsc::channel::<PriorityCommand>(COMMAND_CAPACITY);
        let (user_tx, mut user_rx) = mpsc::channel(COMMAND_CAPACITY);
        let (stream_tx, mut stream_rx) = mpsc::unbounded_channel();
        let (observer_execution_tx, mut observer_execution_rx) = mpsc::unbounded_channel();
        let judge_feedback_store = companion
            .as_ref()
            .and_then(CompanionAgent::judge_feedback_store_path);
        let automatic_companion_recovery = judge_override.is_none();
        let judge_config = factory.as_ref().map_or_else(
            || config.judge.clone(),
            |factory| factory.resolve_judge_config(&config),
        );
        let judge = judge_override.unwrap_or_else(|| {
            std::sync::Arc::new(
                JudgeAgent::new(judge_config)
                    .with_feedback_store_if_present(judge_feedback_store)
                    .with_logger(logger.clone()),
            )
        });
        let judge_trace_store = judge.trace_store();
        let handle_judge_trace_store = judge_trace_store.clone();
        let (snapshot_tx, snapshot_rx) = watch::channel(RuntimeSnapshot {
            companion_emotions: crate::emotion::EmotionState::default(),
            revision: 0,
            phase: RuntimePhase::Idle,
            observer_execution: None,
            pending_observations: 0,
            last_error: initial_error.clone(),
            companion_retry_in_seconds: None,
            pending_deliveries: 0,
            delivery_outbox_blocked: false,
            memory_status: memory
                .as_ref()
                .map_or_else(MemoryStatus::default, |service| service.status().clone()),
            companion_display_name: companion_display_name.clone(),
            proactive_limit_reached: companion
                .as_ref()
                .is_some_and(CompanionAgent::proactive_limit_reached),
            active_user_message_id: None,
            user_work_pending: false,
            work_offer: None,
            cancelled_user_message_ids: Vec::new(),
            carried_cancelled_user_message_ids: Vec::new(),
            companion_draft: None,
            conversation_revision: 0,
            latest_companion_thought: None,
            latest_companion_decision: None,
            latest_judge_decision: None,
            latest_user_interruption: None,
            latest_companion_thought_generation: None,
            provider_usage: ProviderUsage::default(),
        });
        let (config_tx, config_rx) = watch::channel(config.clone());
        let actor_cancellation = cancellation.clone();
        let operation_cancellation =
            std::sync::Arc::new(OperationCancellation::new(cancellation.clone()));
        let watch_scope_generation = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        let watch_scope_cancellation =
            std::sync::Arc::new(std::sync::Mutex::new(cancellation.child_token()));
        let user_input_sequence = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let watch_scope_commit_lock = std::sync::Arc::new(std::sync::Mutex::new(()));
        let turn_commit_lock = std::sync::Arc::new(std::sync::Mutex::new(()));
        let actor_operation_cancellation = operation_cancellation.clone();
        let actor_watch_scope_generation = watch_scope_generation.clone();
        let actor_watch_scope_cancellation = watch_scope_cancellation.clone();
        let actor_user_input_sequence = user_input_sequence.clone();
        let actor_watch_scope_commit_lock = watch_scope_commit_lock.clone();
        let actor_turn_commit_lock = turn_commit_lock.clone();
        let actor_user_preparer = user_preparer.clone();
        let actor_user_command_tx = user_tx.clone();
        let actor_control_tx = control_tx.clone();
        tokio::spawn(async move {
            let initialization_retry_at = if initial_error.is_none()
                && (companion.is_some()
                    || (observer.is_none()
                        && companion.is_none()
                        && memory.is_none()
                        && factory.is_some()))
            {
                Some(Instant::now())
            } else {
                None
            };
            let mut actor = Self {
                observer,
                judge,
                companion,
                full_config_revision: config.revision,
                config,
                revision: 0,
                pending_observations: Vec::new(),
                observation_delivery,
                phase: RuntimePhase::Idle,
                observer_execution: None,
                observer_execution_tx,
                factory,
                logger,
                initialization_retry_at,
                initialization_retry_delay: Duration::from_secs(1),
                user_retry_at: None,
                user_retry_delay: Duration::from_secs(1),
                last_error: initial_error,
                suppressed_terminal_user_failure_ids: HashSet::new(),
                provider_build_status: ProviderBuildStatus::Ready,
                memory_run_at: memory.as_ref().map(|_| Instant::now()),
                memory,
                operation_cancellation: actor_operation_cancellation,
                watch_scope_generation: actor_watch_scope_generation,
                watch_scope_cancellation: actor_watch_scope_cancellation,
                user_input_sequence: actor_user_input_sequence,
                watch_scope_commit_lock: actor_watch_scope_commit_lock,
                turn_commit_lock: actor_turn_commit_lock,
                companion_display_name,
                runtime_user_queue,
                user_command_tx: actor_user_command_tx,
                hearing_context,
                user_preparer: actor_user_preparer,
                active_user_message_id: None,
                cancelled_user_message_ids: Vec::new(),
                carried_cancelled_user_message_ids: Vec::new(),
                cancelled_message_status_loaded: false,
                companion_draft: None,
                conversation_revision: 0,
                latest_companion_thought: None,
                latest_companion_decision: None,
                judge_generation: 0,
                latest_judge_decision: None,
                judge_trace_store: judge_trace_store.clone(),
                latest_user_interruption: None,
                companion_decision_sequence: 0,
                latest_companion_thought_generation: None,
                provider_usage: ProviderUsage::default(),
                companion_recovery_pending: false,
                companion_recovery_at: None,
                automatic_companion_recovery,
                stream_tx,
                user_waiters: HashMap::new(),
                user_work_pending: false,
                user_commands_blocked: false,
                user_cancel_recovery: None,
                agent_rebuild_pending: false,
                work_offer_publication: CancellationToken::new(),
                reused_agent_updates: support::ReusedAgentUpdates::default(),
                reused_agent_retry_at: None,
            };
            let mut running_observer: Option<RunningOperation> = None;
            actor.sync_microphone_command_policy();
            let mut running_coo: Option<RunningOperation> = None;
            let mut volatile_users = VecDeque::new();
            let mut control_queue = VecDeque::new();
            let mut user_commands_processed = 0;
            let mut control_commands_processed = 0;
            if let Some(logger) = &actor.logger {
                let _ = logger.write("INFO", "CooSenpAI runtimeを初期化しました。");
            }
            loop {
                actor.apply_returned_agent_config(
                    running_coo.is_none(),
                    running_observer.is_none(),
                    &snapshot_tx,
                );
                for _ in
                    0..MAX_QUEUED_USER_COMMANDS_PER_TURN.saturating_sub(user_commands_processed)
                {
                    let Ok(command) = user_rx.try_recv() else {
                        break;
                    };
                    user_commands_processed += 1;
                    actor.accept_user_command(
                        command,
                        &mut volatile_users,
                        &mut running_coo,
                        &mut running_observer,
                        &snapshot_tx,
                    );
                }
                if running_coo.is_none()
                    && priority_rx.is_empty()
                    && !actor.companion_config_pending()
                    && !actor.operation_cancellation.provider_starts_blocked()
                {
                    if actor.user_work_is_pending(&volatile_users) {
                        actor.user_work_pending = true;
                    }
                    // 復旧は観察完了を待つ。新しいチャットによる中断は受付時に行う。
                    if actor.user_work_is_pending(&volatile_users)
                        && actor.user_cancel_recovery.is_none()
                        && actor.pending_user_can_start()
                        && running_observer
                            .as_ref()
                            .is_none_or(RunningOperation::was_preempted_for_user)
                    {
                        match actor.start_pending_user_operation(
                            &mut volatile_users,
                            &snapshot_tx,
                            running_observer
                                .as_ref()
                                .is_some_and(|operation| !operation.was_preempted_for_user()),
                        ) {
                            StartResult::Running(operation) => {
                                running_coo = Some(*operation);
                            }
                            StartResult::Completed => {
                                actor.user_work_pending = actor.queued_user_work(&volatile_users);
                                actor.revision = actor.revision.saturating_add(1);
                                actor.publish(&snapshot_tx);
                            }
                        }
                    }
                    if running_coo.is_none()
                        && !actor.user_work_is_pending(&volatile_users)
                        && actor.automatic_companion_recovery
                        && actor.companion_recovery_pending
                        && actor.companion_recovery_can_start()
                    {
                        actor.companion_recovery_pending = false;
                        if let StartResult::Running(operation) =
                            actor.start_companion_recovery_operation(&snapshot_tx)
                        {
                            running_coo = Some(*operation);
                        }
                    }
                }
                for _ in 0..MAX_QUEUED_CONTROL_COMMANDS_PER_TURN
                    .saturating_sub(control_commands_processed)
                {
                    if control_queue.len() >= COMMAND_CAPACITY {
                        break;
                    }
                    let Ok(command) = control_rx.try_recv() else {
                        break;
                    };
                    control_commands_processed += 1;
                    control_queue.push_back(command);
                }
                let control_queue_len = control_queue.len();
                let mut observer_started = false;
                let mut coo_started = false;
                for _ in 0..control_queue_len {
                    let Some(command) = control_queue.pop_front() else {
                        break;
                    };
                    if let ControlCommand::JudgeCompleted {
                        generation,
                        decision,
                    } = command
                    {
                        actor.apply_judge_decision(generation, decision, &snapshot_tx);
                        continue;
                    }
                    let hearing_command = if let ControlCommand::BeginHearingSession {
                        cancellation,
                        response,
                        ..
                    } = &command
                    {
                        if response.is_closed() {
                            continue;
                        }
                        if !cancellation.is_cancelled()
                            && (!priority_rx.is_empty()
                                || actor.operation_cancellation.provider_starts_blocked()
                                || (!actor.hearing_session_provider_build_failed()
                                    && actor.hearing_session_initialization_pending()))
                        {
                            control_queue.push_back(command);
                            continue;
                        }
                        true
                    } else {
                        false
                    };
                    let observer_command = control_uses_observer(&command);
                    if matches!(&command, ControlCommand::CompanionObservations { .. })
                        && actor.observation_delivery == ObservationDelivery::Companion
                        && actor.user_work_is_pending(&volatile_users)
                    {
                        if let ControlCommand::CompanionObservations {
                            observations,
                            response,
                            ..
                        } = command
                        {
                            actor.defer_companion_observation_wake(
                                observations,
                                response,
                                &snapshot_tx,
                            );
                        }
                        continue;
                    }
                    let lane_free = if hearing_command {
                        true
                    } else if observer_command {
                        !observer_started && running_observer.is_none()
                    } else {
                        !coo_started
                            && running_coo.is_none()
                            && !actor.companion_config_pending()
                            && !actor.user_work_is_pending(&volatile_users)
                    };
                    if !lane_free {
                        control_queue.push_back(command);
                        continue;
                    }
                    match actor
                        .start_control_operation(
                            command,
                            &snapshot_tx,
                            &config_tx,
                            &actor_control_tx,
                        )
                        .await
                    {
                        StartResult::Running(operation) if observer_command => {
                            running_observer = Some(*operation);
                            observer_started = true;
                        }
                        StartResult::Running(operation) => {
                            running_coo = Some(*operation);
                            coo_started = true;
                        }
                        StartResult::Completed => {}
                    }
                }
                let coo_idle = running_coo.is_none();
                let reused_agent_retry_at = actor.reused_agent_retry_at;
                let initialization_retry_deadline = actor
                    .initialization_retry_at
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(24 * 60 * 60));
                let user_retry_deadline = actor
                    .user_retry_at
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(24 * 60 * 60));
                let memory_deadline = actor
                    .memory_run_at
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(24 * 60 * 60));
                let companion_recovery_deadline = actor
                    .companion_recovery_at
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(24 * 60 * 60));
                let fairness_deadline = tokio::time::sleep(Duration::from_millis(1));
                tokio::pin!(fairness_deadline);
                let observer_cancellation = running_observer
                    .as_ref()
                    .map(|operation| operation.cancellation.clone());
                let observer_cancellation_event = async move {
                    match observer_cancellation {
                        Some(cancellation) => cancellation.cancelled().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::pin!(observer_cancellation_event);
                tokio::select! {
                    biased;
                    _ = actor_cancellation.cancelled() => {
                        if let Some(operation) = running_observer.take() {
                            actor.clear_observer_execution(&snapshot_tx);
                            let _ = operation.cancel_and_wait().await;
                            actor.operation_cancellation.renew_lane(OperationLane::Observer);
                        }
                        if let Some(operation) = running_coo.take() {
                            let _ = operation.cancel_and_wait().await;
                            actor.operation_cancellation.renew_lane(OperationLane::Coo);
                        }
                        actor.close_user_waiters();
                        actor.judge.shutdown().await;
                        break;
                    }
                    _ = &mut observer_cancellation_event, if actor.observer_execution.is_some() => {
                        actor.clear_observer_execution(&snapshot_tx);
                    }
                    _ = &mut fairness_deadline, if user_commands_processed >= MAX_QUEUED_USER_COMMANDS_PER_TURN
                        || control_commands_processed >= MAX_QUEUED_CONTROL_COMMANDS_PER_TURN => {
                        user_commands_processed = 0;
                        control_commands_processed = 0;
                    }
                    observer_result = wait_for_running(&mut running_observer), if running_observer.is_some() && priority_rx.is_empty() => {
                        if let Some(operation) = running_observer.take() {
                            let _ = actor
                                .finish_operation(operation, observer_result, &snapshot_tx)
                                .await;
                            if actor.queued_user_work(&volatile_users) {
                                actor.user_work_pending = true;
                            }
                            if !actor.user_work_is_pending(&volatile_users) && !actor.pending_observations.is_empty() {
                                actor.companion_recovery_pending = true;
                            }
                        }
                        actor.phase = if running_coo.is_some() { RuntimePhase::Companion } else { RuntimePhase::Idle };
                        actor.revision = actor.revision.saturating_add(1);
                        actor.publish(&snapshot_tx);
                    }
                    coo_result = wait_for_running(&mut running_coo), if running_coo.is_some()
                        && user_commands_processed < MAX_QUEUED_USER_COMMANDS_PER_TURN => {
                        for _ in 0..MAX_QUEUED_USER_COMMANDS_PER_TURN
                            .saturating_sub(user_commands_processed)
                        {
                            let Ok(command) = user_rx.try_recv() else {
                                break;
                            };
                            user_commands_processed += 1;
                            actor.accept_user_command(
                                command,
                                &mut volatile_users,
                                &mut running_coo,
                                &mut running_observer,
                                &snapshot_tx,
                            );
                        }
                        if let Some(operation) = running_coo.take() {
                            let was_user_operation = operation.is_user();
                            match actor
                                .finish_operation(operation, coo_result, &snapshot_tx)
                                .await
                            {
                                PendingUserDrain::Continue => actor.user_work_pending = true,
                                PendingUserDrain::Pause => {
                                    actor.user_work_pending = actor.queued_user_work(&volatile_users)
                                }
                                PendingUserDrain::Unchanged => {}
                            }
                            if was_user_operation && !actor.pending_observations.is_empty() {
                                actor.companion_recovery_pending = true;
                            }
                        }
                        actor.phase = if running_observer.is_some() { RuntimePhase::Observing } else { RuntimePhase::Idle };
                        actor.revision = actor.revision.saturating_add(1);
                        actor.publish(&snapshot_tx);
                    }
                    Some(command) = priority_rx.recv() => {
                        if let Err(error) = actor.validate_user_target(&command) {
                            match command {
                                PriorityCommand::CancelUser { response, .. } => { let _ = response.send(Err(error)); }
                                PriorityCommand::RetryUser { response, .. } => { let _ = response.send(Err(error)); }
                                _ => unreachable!("only targeted user commands are validated"),
                            }
                            continue;
                        }
                        let config_update_cancels = if let Some(config) = command.config_update() {
                            match actor.merge_config_update(config.clone()) {
                                Ok(merged) => {
                                    if matches!(&command, PriorityCommand::UpdateConfigWithoutFactory { .. }) {
                                        actor.allowlist_scope_changed(&merged)
                                    } else {
                                        invalidates_running_operations(&actor.config, &merged)
                                    }
                                }
                                Err(error) => {
                                    command.reject_config_update(error);
                                    continue;
                                }
                            }
                        } else {
                            false
                        };
                        match command {
                            PriorityCommand::ResetCompanionEmotions { response } => {
                                let result = actor.reset_companion_emotions();
                                actor.publish(&snapshot_tx);
                                let _ = response.send(result);
                            }
                            PriorityCommand::CancelUser { response, .. } => {
                                let input_id = actor
                                    .active_user_message_id
                                    .clone()
                                    .or_else(|| actor.terminal_user_input_id());
                                let mut termination_ack = true;
                                if let Some(operation) = running_coo.take() {
                                    let agents_replaced = operation.agents_replaced;
                                    match operation.cancel_and_wait().await {
                                        CancellationResult::Outcome(outcome) => {
                                            actor.restore_cancelled_operation(outcome, agents_replaced, &snapshot_tx);
                                        }
                                        CancellationResult::TerminatedWithoutOutcome => {
                                            if let Some(input_id) = input_id.as_deref() {
                                                if let Err(_error) = actor
                                                    .cancel_user_input_after_termination(input_id)
                                                {
                                                    actor.user_cancel_recovery = Some(input_id.to_owned());
                                                    actor.user_retry_at = Some(Instant::now() + Duration::from_secs(1));
                                                    termination_ack = false;
                                                }
                                            } else {
                                                termination_ack = false;
                                            }
                                        }
                                    }
                                    actor.operation_cancellation.renew_lane(OperationLane::Coo);
                                }
                                let result = if !termination_ack {
                                    Err(RuntimeError::Closed)
                                } else if let Some(ref input_id) = input_id {
                                    actor.cancel_user_input(input_id)
                                } else {
                                    actor.cancel_active_user()
                                };
                                if let Some(input_id) = input_id {
                                    actor.respond_user_waiters(&[input_id], Err(RuntimeError::Closed));
                                }
                                let _ = response.send(result);
                                actor.publish(&snapshot_tx);
                            }
                            PriorityCommand::UpdateWorkConfig {
                                work,
                                config_revision,
                                response,
                            } => {
                                let result = actor.update_work_config(
                                    work,
                                    config_revision,
                                    &snapshot_tx,
                                    &config_tx,
                                    running_coo.is_some(),
                                );
                                let _ = response.send(result);
                            }
                            PriorityCommand::UpdateWatchEnabled {
                                enabled,
                                config_revision,
                                response,
                            } => {
                                let revision = actor.update_watch_enabled(
                                    enabled,
                                    config_revision,
                                    &snapshot_tx,
                                    &config_tx,
                                );
                                let _ = response.send(Ok(revision));
                            }
                            PriorityCommand::UpdateKeymap {
                                keymap,
                                config_revision,
                                response,
                            } => {
                                let revision = actor.update_keymap(
                                    keymap,
                                    config_revision,
                                    &snapshot_tx,
                                    &config_tx,
                                );
                                let _ = response.send(Ok(revision));
                            }
                            PriorityCommand::UpdateConfigWithoutFactory { config, response }
                                if !config_update_cancels => {
                                let result = actor.update_config_without_factory(
                                    *config, &config_tx, running_coo.is_some(), running_observer.is_some(),
                                );
                                let _ = response.send(result);
                                actor.publish(&snapshot_tx);
                            }
                            PriorityCommand::UpdateAudioConfig { audio, config_revision, response } => {
                                let result = actor.update_audio_config(
                                    audio,
                                    config_revision,
                                    &snapshot_tx,
                                    &config_tx,
                                );
                                let _ = response.send(result);
                            }
                            PriorityCommand::UpdateConfig { config, response }
                                if !config_update_cancels => {
                                let result = if let Some(factory) = actor.factory.clone() {
                                    async {
                                        let merged = actor.merge_config_update(config.as_ref().clone())?;
                                        let agents = factory.build_preserving_operations(&merged).await
                                            .map_err(RuntimeError::Factory)?;
                                        actor.apply_prepared_config_preserving_operations(
                                            *config, agents, &mut running_coo, &mut running_observer, &config_tx,
                                        )
                                    }.await
                                } else {
                                    actor.update_config_without_factory(
                                        *config, &config_tx, running_coo.is_some(), running_observer.is_some(),
                                    )
                                };
                                actor.publish(&snapshot_tx);
                                let _ = response.send(result);
                            }
                            PriorityCommand::ReplaceConfig { config, agents, response }
                                if !config_update_cancels => {
                                let result = actor.apply_prepared_config_preserving_operations(
                                    *config, *agents, &mut running_coo, &mut running_observer, &config_tx,
                                );
                                actor.publish(&snapshot_tx);
                                let _ = response.send(result);
                            }
                            command => {
                                if let Some(config) = command.config_update() {
                                    if matches!(&command, PriorityCommand::UpdateConfigWithoutFactory { .. }) {
                                        if let Err(error) = actor.validate_no_factory_config_update(config) {
                                            command.reject_config_update(error);
                                            continue;
                                        }
                                    }
                                    actor.begin_config_cancellation(config);
                                }
                                let clear_user_state = matches!(
                                    &command,
                                    PriorityCommand::Quiesce {
                                        clear_user_state: true,
                                        ..
                                    }
                                );
                                let interrupted_operation = running_observer.is_some() || running_coo.is_some();
                                if let Some(operation) = running_observer.take() {
                                    let agents_replaced = operation.agents_replaced;
                                    if let Some(logger) = &actor.logger {
                                        let _ = logger.write("INFO", &format!("runtime 操作を中断しました: operation={} reason={}", operation.kind_label(), command.cancellation_reason()));
                                    }
                                    actor.clear_observer_execution(&snapshot_tx);
                                    if let CancellationResult::Outcome(outcome) =
                                        operation.cancel_and_wait().await
                                    {
                                        actor.restore_cancelled_operation(outcome, agents_replaced, &snapshot_tx);
                                    } else {
                                        actor.observer_execution = None;
                                    }
                                    actor.operation_cancellation.renew_lane(OperationLane::Observer);
                                }
                                if let Some(operation) = running_coo.take() {
                                    let agents_replaced = operation.agents_replaced;
                                    if let Some(logger) = &actor.logger {
                                        let _ = logger.write("INFO", &format!("runtime 操作を中断しました: operation={} reason={}", operation.kind_label(), command.cancellation_reason()));
                                    }
                                    let user_input_ids = operation.user_input_ids().to_vec();
                                    match operation.cancel_and_wait().await {
                                        CancellationResult::Outcome(outcome) => {
                                            actor.restore_cancelled_operation(outcome, agents_replaced, &snapshot_tx);
                                        }
                                        CancellationResult::TerminatedWithoutOutcome => {
                                            for input_id in &user_input_ids {
                                                if actor
                                                    .cancel_user_input_after_termination(input_id)
                                                    .is_err()
                                                {
                                                    actor.user_cancel_recovery =
                                                        Some(input_id.clone());
                                                    actor.user_retry_at = Some(
                                                        Instant::now() + Duration::from_secs(1),
                                                    );
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    actor.operation_cancellation.renew_lane(OperationLane::Coo);
                                    actor.respond_user_waiters(&user_input_ids, Err(RuntimeError::Closed));
                                }
                                if clear_user_state {
                                    volatile_users.clear();
                                    actor.close_user_waiters();
                                    actor.user_work_pending = false;
                                    actor.user_commands_blocked = true;
                                }
                                if config_update_cancels {
                                    actor.phase = RuntimePhase::Idle;
                                }
                                actor.operation_cancellation.cancel_current();
                                if actor
                                    .handle_priority(
                                        command,
                                        interrupted_operation,
                                        &mut volatile_users,
                                        &snapshot_tx,
                                        &config_tx,
                                    )
                                    .await
                                {
                                    break;
                                }
                            }
                        }
                    }
                    Some(command) = control_rx.recv(), if control_commands_processed < MAX_QUEUED_CONTROL_COMMANDS_PER_TURN && control_queue.len() < COMMAND_CAPACITY => {
                        if control_queue.len() < COMMAND_CAPACITY {
                            control_commands_processed += 1;
                            control_queue.push_back(command);
                        }
                    }
                    Some(update) = stream_rx.recv() => {
                        let input_id = match &update {
                            ProviderStreamUpdate::Dispatched { input_id, .. }
                            | ProviderStreamUpdate::Delta { input_id, .. }
                            | ProviderStreamUpdate::Reset { input_id }
                            | ProviderStreamUpdate::Committed { input_id }
                            | ProviderStreamUpdate::Usage { input_id, .. } => input_id,
                        };
                        if matches!(&update, ProviderStreamUpdate::Dispatched { .. })
                            || actor.active_user_message_id.as_ref() == Some(input_id)
                        {
                            match update {
                                ProviderStreamUpdate::Dispatched { interrupted_input_ids, .. } => {
                                    actor.record_carried_cancelled_messages(&interrupted_input_ids);
                                }
                                ProviderStreamUpdate::Delta { text, .. } => {
                                    actor.companion_draft.get_or_insert_with(String::new).push_str(&text);
                                }
                                ProviderStreamUpdate::Reset { .. } => actor.companion_draft = None,
                                ProviderStreamUpdate::Committed { .. } => {
                                    actor.companion_draft = None;
                                    actor.conversation_revision = actor.conversation_revision.saturating_add(1);
                                }
                                ProviderStreamUpdate::Usage { usage, .. } => actor.provider_usage = usage,
                            }
                            actor.revision = actor.revision.saturating_add(1);
                            actor.publish(&snapshot_tx);
                        }
                    }
                    Some(update) = observer_execution_rx.recv() => {
                        let changed = update_observer_execution_attempt(
                            &mut actor.observer_execution,
                            &update,
                        );
                        if changed {
                            actor.revision = actor.revision.saturating_add(1);
                            actor.publish(&snapshot_tx);
                        }
                        let _ = update.acknowledged.send(());
                    }
                    _ = tokio::time::sleep_until(user_retry_deadline), if coo_idle && actor.user_retry_at.is_some() && !actor.operation_cancellation.provider_starts_blocked() => {
                        if let Some(input_id) = actor.user_cancel_recovery.clone() {
                            if actor.cancel_user_input_after_termination(&input_id).is_ok() {
                                actor.user_cancel_recovery = None;
                                actor.user_retry_at = None;
                                actor.user_work_pending = true;
                            } else {
                                actor.schedule_user_retry(RuntimeErrorKind::Provider, &snapshot_tx);
                            }
                        } else {
                            actor.user_retry_at = None;
                            actor.user_work_pending = true;
                        }
                    }
                    _ = tokio::time::sleep_until(reused_agent_retry_at.unwrap_or_else(Instant::now)), if reused_agent_retry_at.is_some()
                        && coo_idle && actor.companion_config_pending() => {}
                    _ = tokio::time::sleep_until(initialization_retry_deadline), if coo_idle && !actor.companion_config_pending() && (actor.agent_rebuild_pending || !actor.user_work_is_pending(&volatile_users) || actor.companion.is_none()) && actor.initialization_retry_at.is_some() && !actor.operation_cancellation.provider_starts_blocked() => {
                        if let StartResult::Running(operation) = actor.start_initialization_operation(&snapshot_tx) {
                            running_coo = Some(*operation);
                        }
                    }
                    _ = tokio::time::sleep_until(companion_recovery_deadline), if coo_idle && !actor.user_work_is_pending(&volatile_users) && actor.companion_recovery_at.is_some() && !actor.operation_cancellation.provider_starts_blocked() => {
                        actor.companion_recovery_at = None;
                        actor.companion_recovery_pending = true;
                    }
                    _ = tokio::time::sleep_until(memory_deadline), if coo_idle && !actor.user_work_is_pending(&volatile_users) && actor.memory_run_at.is_some() && !actor.operation_cancellation.provider_starts_blocked() => {
                        if let StartResult::Running(operation) = actor.start_memory_operation() {
                            running_coo = Some(*operation);
                        }
                    }
                    _ = actor.operation_cancellation.wait_for_provider_starts(), if actor.operation_cancellation.provider_starts_blocked() => {}
                    Some(command) = user_rx.recv(), if user_commands_processed < MAX_QUEUED_USER_COMMANDS_PER_TURN => {
                        user_commands_processed += 1;
                        actor.accept_user_command(
                            command,
                            &mut volatile_users,
                            &mut running_coo,
                            &mut running_observer,
                            &snapshot_tx,
                        );
                    }
                    else => break,
                }
            }
            actor.close_user_waiters();
            drain_closed_commands(&mut control_rx, &mut priority_rx, &mut user_rx);
            if let Some(factory) = &actor.factory {
                factory.shutdown().await;
            }
            actor.phase = RuntimePhase::Stopping;
            actor.publish(&snapshot_tx);
            if let Some(logger) = &actor.logger {
                let _ = logger.write("INFO", "CooSenpAI runtimeを停止しました。");
            }
        });
        RuntimeHandle {
            control_tx,
            priority_tx,
            user_tx,
            cancellation,
            operation_cancellation,
            watch_scope_generation,
            watch_scope_cancellation,
            user_input_sequence,
            watch_scope_commit_lock,
            turn_commit_lock,
            snapshot_rx,
            config_rx,
            user_preparer,
            judge_trace_store: handle_judge_trace_store,
        }
    }

    fn apply_prepared_config_preserving_operations(
        &mut self,
        config: Config,
        agents: RuntimeAgents,
        running_coo: &mut Option<RunningOperation>,
        running_observer: &mut Option<RunningOperation>,
        config_tx: &watch::Sender<Config>,
    ) -> Result<u64, RuntimeError> {
        let revision = self.replace_config(config, agents, false, running_coo.is_some())?;
        // The old tasks still commit their results, but no longer own the agent slots.
        for (lane, running) in [
            (OperationLane::Observer, running_observer),
            (OperationLane::Coo, running_coo),
        ] {
            if let Some(operation) = running {
                operation.agents_replaced = true;
            } else {
                self.operation_cancellation.renew_lane(lane);
            }
        }
        self.agent_rebuild_pending = false;
        self.publish_config(config_tx);
        Ok(revision)
    }

    async fn handle_priority(
        &mut self,
        command: PriorityCommand,
        interrupted_operation: bool,
        volatile_users: &mut VecDeque<crate::companion_storage::PendingUserMessage>,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
        config_tx: &watch::Sender<Config>,
    ) -> bool {
        match command {
            PriorityCommand::ResetCompanionEmotions { response } => {
                let result = self.reset_companion_emotions();
                self.publish(snapshot_tx);
                let _ = response.send(result);
            }
            PriorityCommand::CancelUser { response, .. } => {
                let _ = response.send(self.cancel_active_user());
                self.publish(snapshot_tx);
            }
            PriorityCommand::RetryUser { input_id, response } => {
                let result = self.retry_user(input_id.as_deref());
                if result.is_ok() {
                    self.user_work_pending = true;
                }
                let _ = response.send(result);
                self.publish(snapshot_tx);
            }
            PriorityCommand::UpdateWorkConfig {
                work,
                config_revision,
                response,
            } => {
                let result =
                    self.update_work_config(work, config_revision, snapshot_tx, config_tx, false);
                let _ = response.send(result);
            }
            PriorityCommand::UpdateWatchEnabled {
                enabled,
                config_revision,
                response,
            } => {
                let revision =
                    self.update_watch_enabled(enabled, config_revision, snapshot_tx, config_tx);
                let _ = response.send(Ok(revision));
            }
            PriorityCommand::UpdateKeymap {
                keymap,
                config_revision,
                response,
            } => {
                let revision = self.update_keymap(keymap, config_revision, snapshot_tx, config_tx);
                let _ = response.send(Ok(revision));
            }
            PriorityCommand::UpdateAudioConfig {
                audio,
                config_revision,
                response,
            } => {
                let result =
                    self.update_audio_config(audio, config_revision, snapshot_tx, config_tx);
                let _ = response.send(result);
            }
            PriorityCommand::UpdateConfig { config, response } => {
                let result = if interrupted_operation && self.factory.is_none() {
                    Err(RuntimeError::Factory(
                        text(
                            TextKey::RuntimeFactoryRebuildUnavailable,
                            Locale::from_config(&self.config.ui.language),
                        )
                        .to_owned(),
                    ))
                } else {
                    self.update_config(*config).await
                };
                if result.is_ok() {
                    self.publish_config(config_tx);
                } else if let Err(error) = &result {
                    if !matches!(
                        error,
                        RuntimeError::Config(crate::config::ConfigError::RevisionConflict { .. })
                    ) {
                        self.enter_degraded(config_update_last_error(
                            error,
                            Locale::from_config(&self.config.ui.language),
                        ));
                    }
                }
                let _ = response.send(result);
                self.publish(snapshot_tx);
            }
            PriorityCommand::UpdateConfigWithoutFactory { config, response } => {
                let result = self.update_config_without_factory(*config, config_tx, false, false);
                self.operation_cancellation.renew();
                let _ = response.send(result);
                self.publish(snapshot_tx);
            }
            PriorityCommand::ReplaceConfig {
                config,
                agents,
                response,
            } => {
                let result = self.replace_config(*config, *agents, true, false);
                if result.is_ok() {
                    self.publish_config(config_tx);
                }
                let _ = response.send(result);
                self.publish(snapshot_tx);
            }
            PriorityCommand::EnterDegraded { error, response } => {
                let revision = self.enter_degraded(error);
                let _ = response.send(Ok(revision));
                self.publish(snapshot_tx);
            }
            PriorityCommand::Quiesce {
                response,
                clear_user_state,
            } => {
                let revision = self.quiesce_runtime(clear_user_state);
                let _ = response.send(Ok(revision));
                self.publish(snapshot_tx);
            }
            PriorityCommand::DeleteConversationLogDay {
                paths,
                date,
                response,
            } => {
                let result = self.delete_conversation_log_day(paths.as_ref(), date, volatile_users);
                self.operation_cancellation.renew();
                let _ = response.send(result);
                self.publish(snapshot_tx);
            }
        }
        false
    }
}
