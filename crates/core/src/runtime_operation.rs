use super::operation_state::{
    OperationCancellationHandle, OperationCancellationReason, OperationLane, OperationOutcome,
    OperationReply, RunningOperation, StartResult, UserAppendControl,
};
use super::support::WorkOfferAgent;
use super::*;
use crate::companion_storage::PendingUserMessage;
use crate::observer::ScopedObservationOptions;
use crate::persistence::PersistenceError;
use futures_util::FutureExt;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::task::JoinError;
use uuid::Uuid;

fn judge_silenced_observation(
    frames: &[ObservationFrameInput],
    audio: &[crate::state::AudioObservation],
) -> ObservationRecord {
    let input_id = frames
        .first()
        .map(|frame| frame.context_id.as_str())
        .or_else(|| audio.first().map(|record| record.id.as_str()))
        .unwrap_or("unknown");
    let now = frames
        .first()
        .map(|frame| {
            frame
                .captured_at
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        })
        .or_else(|| audio.first().map(|record| record.created_at.clone()))
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    ObservationRecord::NoChange(crate::state::NoChangeObservation {
        kind: "no-change".to_owned(),
        schema_version: 1,
        id: format!("judge-silenced:{input_id}:{}", Uuid::new_v4()),
        created_at: now.clone(),
        window_start: now.clone(),
        window_end: now,
        stagnation: None,
    })
}

impl RuntimeActor {
    pub(super) fn preempt_operation_for_user(&mut self, operation: &mut RunningOperation) -> bool {
        if !operation.preempt_for_user() {
            return false;
        }
        if operation.is_observer() || operation.is_proactive() {
            self.latest_user_interruption = Some(UserInterruption {
                sequence: self.revision.saturating_add(1),
                occurred_at: chrono::Utc::now()
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                observer: operation.is_observer()
                    || self.latest_user_interruption.as_ref().is_some_and(|event| {
                        event.sequence == self.revision.saturating_add(1) && event.observer
                    }),
                proactive: !operation.is_observer()
                    || self.latest_user_interruption.as_ref().is_some_and(|event| {
                        event.sequence == self.revision.saturating_add(1) && event.proactive
                    }),
            });
            if let Some(logger) = &self.logger {
                if let Err(error) = logger.write(
                    "INFO",
                    &format!("利用者入力で中断: operation={}", operation.kind_label()),
                ) {
                    self.last_error = Some(RuntimeLastError {
                        kind: RuntimeErrorKind::Logging,
                        source: RuntimeErrorSource::Runtime,
                        occurred_at: chrono::Utc::now()
                            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                        message: Some(error.to_string()),
                        issues: Vec::new(),
                        attachment_ocr: None,
                        user_response: None,
                        user_input_id: None,
                    });
                }
            }
        }
        true
    }

    pub(super) fn start_pending_user_operation(
        &mut self,
        volatile_users: &mut std::collections::VecDeque<PendingUserMessage>,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
        observer_active: bool,
    ) -> StartResult {
        let Some(mut companion) = self.companion.take() else {
            return StartResult::Completed;
        };
        if let Err(error) = companion.recover_active_turn_commit() {
            self.schedule_initialization_retry(initialization_error_kind(&error), snapshot_tx);
            self.companion = Some(companion);
            return StartResult::Completed;
        }
        match companion.settle_exhausted_user_responses() {
            Ok(settled) => self.restore_settled_user_failure(&settled, RuntimeErrorKind::Provider),
            Err(error) => {
                self.schedule_user_retry(initialization_error_kind(&error), snapshot_tx);
                self.companion = Some(companion);
                return StartResult::Completed;
            }
        }
        let persistent_queue = companion.uses_persistent_user_queue();
        let inputs = if persistent_queue {
            while let Some(input) = volatile_users.pop_front() {
                if let Err(error) = companion.persist_prepared_user_input(input) {
                    self.schedule_user_retry(initialization_error_kind(&error), snapshot_tx);
                    self.companion = Some(companion);
                    return StartResult::Completed;
                }
            }
            match companion.next_pending_user_messages(self.config.chat.while_thinking == "append")
            {
                Ok(inputs) => inputs,
                Err(error) => {
                    self.schedule_user_retry(initialization_error_kind(&error), snapshot_tx);
                    self.companion = Some(companion);
                    return StartResult::Completed;
                }
            }
        } else {
            let mut inputs = Vec::new();
            if let Some(input) = volatile_users.pop_front() {
                inputs.push(input);
            }
            inputs
        };
        if let Err(error) = self.restore_cancelled_message_status(&companion) {
            self.schedule_user_retry(initialization_error_kind(&error), snapshot_tx);
            self.companion = Some(companion);
            return StartResult::Completed;
        }
        /*
         * The durable queue is the source of truth for owned runtimes. The
         * volatile branch is used only by the CLI's non-owning companion.
         */
        if inputs.is_empty() {
            let terminal_error_kind = self
                .last_error
                .as_ref()
                .filter(|error| error.is_user_response_error() || error.is_attachment_error())
                .map_or(RuntimeErrorKind::Provider, |error| error.kind);
            if let Err(error) = self.restore_terminal_user_failure(&companion, terminal_error_kind)
            {
                self.schedule_user_retry(initialization_error_kind(&error), snapshot_tx);
                self.companion = Some(companion);
                return StartResult::Completed;
            }
            self.revision = self.revision.saturating_add(1);
            self.publish(snapshot_tx);
            self.companion = Some(companion);
            return StartResult::Completed;
        }
        if let Err(error) = companion.set_pending_observation_in_progress(observer_active) {
            self.schedule_user_retry(initialization_error_kind(&error), snapshot_tx);
            self.companion = Some(companion);
            return StartResult::Completed;
        }
        let mut inputs = inputs;
        for input in &mut inputs {
            input.observation_in_progress = observer_active;
        }
        if let Err(error) = companion.queue_observations_for_user(&self.pending_observations) {
            self.schedule_user_retry(initialization_error_kind(&error), snapshot_tx);
            self.companion = Some(companion);
            return StartResult::Completed;
        }
        self.spawn_user_operation(companion, inputs, snapshot_tx)
    }

    fn spawn_user_operation(
        &mut self,
        mut companion: CompanionAgent,
        inputs: Vec<PendingUserMessage>,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) -> StartResult {
        let input_ids = inputs
            .iter()
            .map(|input| input.id.clone())
            .collect::<Vec<_>>();
        let Some(input_id) = input_ids.first().cloned() else {
            self.companion = Some(companion);
            return StartResult::Completed;
        };
        let Some(cancellation) = self
            .operation_cancellation
            .cancellation_for_start_lane(OperationLane::Coo)
        else {
            self.companion = Some(companion);
            return StartResult::Completed;
        };
        let operation_generation = match companion
            .user_message_preparer()
            .begin_operation(&input_ids)
        {
            Ok(generation) => generation,
            Err(error) => {
                self.schedule_user_retry(initialization_error_kind(&error), snapshot_tx);
                self.companion = Some(companion);
                return StartResult::Completed;
            }
        };
        let append_mode = self.config.chat.while_thinking == "append";
        let dispatch_seq = companion.active_user_dispatch_seq();
        let provider = companion.provider_client();
        let append_preparer = append_mode.then(|| {
            companion.user_message_preparer_with_runtime_queue(self.runtime_user_queue.clone())
        });
        let (additional_tx, additional_rx) = tokio::sync::mpsc::unbounded_channel();
        let accepted_mid_turn_ids = Arc::new(Mutex::new(HashSet::new()));
        self.phase = RuntimePhase::Companion;
        self.initialization_retry_at = None;
        self.initialization_retry_delay = Duration::from_secs(1);
        self.active_user_message_id = Some(input_id.clone());
        self.companion_draft = None;
        self.revision = self.revision.saturating_add(1);
        self.publish(snapshot_tx);
        let provider_cancellation = cancellation.token.clone();
        let catch_panic_to_keep_agent = self.factory.is_none();
        let events: Arc<dyn crate::provider::ProviderEventSink> = Arc::new(RuntimeProviderEvents {
            input_id: input_id.clone(),
            sender: self.stream_tx.clone(),
            accepted_mid_turn_ids: accepted_mid_turn_ids.clone(),
        });
        let task = tokio::spawn(async move {
            let process = companion.process_user_messages_streaming(
                inputs,
                provider_cancellation,
                Some(events),
                append_mode.then_some(additional_rx),
                accepted_mid_turn_ids,
                operation_generation,
            );
            let result = if catch_panic_to_keep_agent {
                std::panic::AssertUnwindSafe(process)
                    .catch_unwind()
                    .await
                    .map_or_else(
                        |_| Err(RuntimeError::Closed),
                        |result| result.map_err(RuntimeError::from),
                    )
            } else {
                process.await.map_err(RuntimeError::from)
            };
            Box::new(OperationOutcome::User {
                companion: Box::new(companion),
                active_input_id: input_id,
                operation_generation,
                result,
            })
        });
        let user_append = append_preparer.map(|preparer| UserAppendControl {
            tracked_input_ids: input_ids.iter().cloned().collect(),
            operation_input_ids: input_ids.clone(),
            operation_generation,
            dispatch_seq,
            sender: additional_tx,
            provider,
            preparer,
            restart_requested: false,
        });
        StartResult::Running(Box::new(RunningOperation::user(
            cancellation,
            input_ids.clone(),
            OperationReply::User(input_ids),
            task,
            user_append,
        )))
    }

    pub(super) fn start_initialization_operation(
        &mut self,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) -> StartResult {
        if self.agent_rebuild_pending
            || (self.observer.is_none() && self.companion.is_none() && self.memory.is_none())
        {
            let Some(factory) = self.factory.clone() else {
                self.initialization_retry_at = None;
                return StartResult::Completed;
            };
            let Some(cancellation) = self.operation_cancellation.cancellation_for_start() else {
                return StartResult::Completed;
            };
            let config = self.config.clone();
            let task = tokio::spawn(async move {
                Box::new(OperationOutcome::BuildAgents(
                    factory.build(&config).await.map(Box::new),
                ))
            });
            return StartResult::Running(Box::new(RunningOperation::new(
                cancellation,
                OperationReply::None,
                task,
            )));
        }
        let Some(cancellation) = self.operation_cancellation.cancellation_for_start() else {
            return StartResult::Completed;
        };
        let Some(mut companion) = self.companion.take() else {
            self.initialization_retry_at = None;
            if self.last_error.take().is_some() {
                self.revision = self.revision.saturating_add(1);
                self.publish(snapshot_tx);
            }
            return StartResult::Completed;
        };
        let delivery_status_before = companion.pending_delivery_status();
        let provider_cancellation = cancellation.token.clone();
        let catch_panic_to_keep_agent = self.factory.is_none();
        let task = tokio::spawn(async move {
            let initialize = companion.initialize(provider_cancellation);
            let result = if catch_panic_to_keep_agent {
                std::panic::AssertUnwindSafe(initialize)
                    .catch_unwind()
                    .await
                    .map_or_else(
                        |_| {
                            Err(CompanionError::Persistence(PersistenceError::Invalid(
                                "companion 初期化が panic しました".to_owned(),
                            )))
                        },
                        |result| result.map(|_| ()),
                    )
            } else {
                initialize.await.map(|_| ())
            };
            Box::new(OperationOutcome::Initialize {
                companion: Box::new(companion),
                delivery_status_before,
                result,
            })
        });
        StartResult::Running(Box::new(RunningOperation::new(
            cancellation,
            OperationReply::None,
            task,
        )))
    }

    pub(super) fn start_companion_recovery_operation(
        &mut self,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) -> StartResult {
        let runtime_observations = self.pending_observations.clone();
        let Some(cancellation) = self.operation_cancellation.cancellation_for_start() else {
            return StartResult::Completed;
        };
        let Some(mut companion) = self.take_companion_for_proactive() else {
            return StartResult::Completed;
        };
        if let Err(error) = companion.recover_active_turn_commit() {
            self.schedule_initialization_retry(initialization_error_kind(&error), snapshot_tx);
            self.companion = Some(companion);
            return StartResult::Completed;
        }
        let observations = match companion.pending_proactive_observations() {
            Ok(mut observations) => {
                observations.extend(runtime_observations);
                let mut seen = std::collections::HashSet::new();
                observations.retain(|observation| seen.insert(observation.id().to_owned()));
                observations
            }
            Err(error) => {
                self.companion = Some(companion);
                self.schedule_initialization_retry(initialization_error_kind(&error), snapshot_tx);
                return StartResult::Completed;
            }
        };
        let user_epoch = match companion.user_epoch() {
            Ok(epoch) => epoch,
            Err(error) => {
                self.companion = Some(companion);
                self.schedule_user_retry(initialization_error_kind(&error), snapshot_tx);
                return StartResult::Completed;
            }
        };
        let provider_cancellation = cancellation.token.clone();
        let catch_panic_to_keep_agent = self.factory.is_none();
        self.phase = RuntimePhase::Companion;
        self.publish(snapshot_tx);
        let task = tokio::spawn(async move {
            let process =
                companion.process_observations_candidate(observations, None, provider_cancellation);
            let result = if catch_panic_to_keep_agent {
                std::panic::AssertUnwindSafe(process)
                    .catch_unwind()
                    .await
                    .map_or_else(
                        |_| Err(RuntimeError::Closed),
                        |result| result.map_err(RuntimeError::from),
                    )
            } else {
                process.await.map_err(RuntimeError::from)
            };
            Box::new(OperationOutcome::CompanionObservations {
                companion: Box::new(companion),
                user_epoch,
                result,
            })
        });
        StartResult::Running(Box::new(RunningOperation::proactive(
            cancellation,
            None,
            OperationReply::None,
            task,
        )))
    }

    pub(super) fn start_memory_operation(&mut self) -> StartResult {
        let Some(cancellation) = self.operation_cancellation.cancellation_for_start() else {
            return StartResult::Completed;
        };
        let Some(mut memory) = self.memory.take() else {
            self.memory_run_at = None;
            return StartResult::Completed;
        };
        let provider_cancellation = cancellation.token.clone();
        let catch_panic_to_keep_agent = self.factory.is_none();
        let task = tokio::spawn(async move {
            let run_due = memory.run_due(provider_cancellation);
            if catch_panic_to_keep_agent {
                let _ = std::panic::AssertUnwindSafe(run_due).catch_unwind().await;
            } else {
                let _ = run_due.await;
            }
            Box::new(OperationOutcome::Memory(Box::new(memory)))
        });
        StartResult::Running(Box::new(RunningOperation::new(
            cancellation,
            OperationReply::None,
            task,
        )))
    }

    pub(super) fn start_judge_feed(
        &mut self,
        event_id: String,
        input_id: String,
        sign: crate::judge::JudgeFeedSign,
        strength: f64,
        cancelled: bool,
        response: oneshot::Sender<Result<crate::judge::JudgeFeedApplyResult, RuntimeError>>,
    ) -> StartResult {
        let Some(cancellation) = self
            .operation_cancellation
            .cancellation_for_start_lane(OperationLane::Coo)
        else {
            let _ = response.send(Err(RuntimeError::ProviderStartsBlocked));
            return StartResult::Completed;
        };
        let judge = self.judge.clone();
        let token = cancellation.token.clone();
        let task = tokio::spawn(async move {
            let result = judge
                .feed_event_with_result(
                    crate::judge::JudgeFeedEvent {
                        event_id: &event_id,
                        input_id: &input_id,
                        event_time: None,
                        sign,
                        strength,
                        source: crate::judge::JudgeFeedSource::Explicit,
                        cancelled,
                    },
                    token,
                )
                .await
                .map_err(|error| RuntimeError::Factory(error.to_string()));
            Box::new(OperationOutcome::JudgeFeed { result })
        });
        StartResult::Running(Box::new(RunningOperation::new(
            cancellation,
            OperationReply::JudgeFeed(response),
            task,
        )))
    }

    pub(super) async fn finish_operation(
        &mut self,
        operation: RunningOperation,
        result: Result<Box<OperationOutcome>, JoinError>,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) -> PendingUserDrain {
        let observer_operation = operation.is_observer();
        let operation_cancelled = operation.cancellation.is_cancelled();
        let observer_cancelled = observer_operation && operation_cancelled;
        let coo_cancelled = !observer_operation && operation_cancelled;
        let user_input_ids = operation.user_input_ids().to_vec();
        let agents_replaced = operation.agents_replaced;
        if observer_operation {
            self.observer_execution = None;
        }
        if let Some(stop) = &operation.relay_stop {
            stop.cancel();
        }
        let pending_user_drain = match result {
            Ok(outcome) => self.apply_operation_outcome(*outcome, operation, snapshot_tx),
            Err(_) => {
                if !agents_replaced {
                    self.agent_rebuild_pending = true;
                }
                if user_input_ids.is_empty() {
                    operation.reply.send_closed();
                } else {
                    self.respond_user_waiters(&user_input_ids, Err(RuntimeError::Closed));
                }
                self.last_error = Some(RuntimeLastError {
                    kind: RuntimeErrorKind::Provider,
                    source: if user_input_ids.is_empty() {
                        RuntimeErrorSource::Companion
                    } else {
                        RuntimeErrorSource::UserResponse
                    },
                    occurred_at: chrono::Utc::now()
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    message: Some("provider 操作が異常終了しました".to_owned()),
                    issues: Vec::new(),
                    attachment_ocr: None,
                    user_response: None,
                    user_input_id: user_input_ids.first().cloned(),
                });
                if !user_input_ids.is_empty() {
                    self.schedule_user_retry(RuntimeErrorKind::Provider, snapshot_tx);
                }
                self.schedule_initialization_retry(RuntimeErrorKind::Provider, snapshot_tx);
                PendingUserDrain::Unchanged
            }
        };
        if agents_replaced && !observer_operation {
            self.synchronize_replaced_companion_emotions(snapshot_tx);
        }
        if coo_cancelled {
            self.operation_cancellation.renew_lane(OperationLane::Coo);
        }
        if observer_cancelled {
            self.operation_cancellation
                .renew_lane(OperationLane::Observer);
        }
        self.apply_returned_agent_config(!observer_operation, observer_operation, snapshot_tx);
        self.revision = self.revision.saturating_add(1);
        self.publish(snapshot_tx);
        pending_user_drain
    }

    pub(super) fn restore_cancelled_operation(
        &mut self,
        outcome: Box<OperationOutcome>,
        agents_replaced: bool,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) {
        let observer_operation = matches!(&*outcome, OperationOutcome::Observe { .. });
        match *outcome {
            OperationOutcome::Observe { observer, .. } => {
                let mut observer = *observer;
                observer.clear_execution_reporter();
                if !agents_replaced {
                    self.observer = Some(observer);
                }
                self.observer_execution = None;
            }
            OperationOutcome::CompanionObservations {
                companion, result, ..
            } => {
                let mut companion = *companion;
                if let Ok(candidate) = result {
                    if let Err(error) = companion.discard_proactive_candidate(
                        &candidate.observations,
                        &candidate.consumed_observations,
                    ) {
                        self.schedule_initialization_retry(
                            initialization_error_kind(&error),
                            snapshot_tx,
                        );
                    }
                } else {
                    companion.discard_provider_session();
                }
                self.companion_recovery_pending = companion.has_pending_proactive_observations();
                self.companion_recovery_at = None;
                if !agents_replaced {
                    self.companion = Some(companion);
                }
            }
            OperationOutcome::CompanionMailbox { companion, .. } => {
                let mut companion = *companion;
                companion.discard_provider_session();
                if !agents_replaced {
                    self.companion = Some(companion);
                }
            }
            OperationOutcome::User { companion, .. } => {
                let mut companion = *companion;
                companion.discard_provider_session();
                if !agents_replaced {
                    self.companion = Some(companion);
                }
                self.active_user_message_id = None;
                self.companion_draft = None;
                self.user_work_pending = true;
            }
            OperationOutcome::Initialize { companion, .. } => {
                if !agents_replaced {
                    self.companion = Some(*companion);
                }
            }
            OperationOutcome::BuildAgents(_) => {}
            OperationOutcome::Memory(memory) | OperationOutcome::Consolidate { memory, .. } => {
                if !agents_replaced {
                    self.memory = Some(*memory);
                }
            }
            OperationOutcome::JudgeFeed { .. } => {}
        }
        if agents_replaced && !observer_operation {
            self.synchronize_replaced_companion_emotions(snapshot_tx);
        }
        self.apply_returned_agent_config(!observer_operation, observer_operation, snapshot_tx);
    }

    fn synchronize_replaced_companion_emotions(
        &mut self,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) {
        // A finishing turn can update the durable emotions after the new agent was installed.
        if let Some(companion) = self.companion.as_ref() {
            if let Err(error) = companion.synchronize_emotions() {
                self.schedule_initialization_retry(initialization_error_kind(&error), snapshot_tx);
            }
        }
    }

    pub(super) fn start_observe(
        &mut self,
        request: super::handle_types::ObserveRequest,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
        judge_result_tx: &tokio::sync::mpsc::Sender<ControlCommand>,
    ) -> StartResult {
        let super::handle_types::ObserveRequest {
            frames,
            capture_directories,
            audio,
            user_input_sequence,
            allow_companion_delivery,
            cancellation: request_cancellation,
            response,
        } = request;
        if user_input_sequence.is_some_and(|sequence| {
            self.user_input_sequence
                .load(std::sync::atomic::Ordering::Acquire)
                != sequence
        }) || request_cancellation.is_cancelled()
        {
            let _ = response.send(Err(RuntimeError::ObservationCancelled));
            return StartResult::Completed;
        }
        if !frames.is_empty() && !self.accepts_watch_scope(&frames) {
            let _ = response.send(Err(RuntimeError::StaleWatchScope));
            return StartResult::Completed;
        }
        let Some(runtime_cancellation) = self
            .operation_cancellation
            .cancellation_for_start_lane(OperationLane::Observer)
        else {
            let _ = response.send(Err(RuntimeError::ProviderStartsBlocked));
            return StartResult::Completed;
        };
        self.phase = RuntimePhase::Observing;
        self.publish(snapshot_tx);
        let Some(mut observer) = self.observer.take() else {
            let _ = response.send(Err(RuntimeError::ObserverUnavailable));
            self.phase = RuntimePhase::Idle;
            self.revision = self.revision.saturating_add(1);
            self.publish(snapshot_tx);
            return StartResult::Completed;
        };
        self.observer_execution = if !frames.is_empty() || !audio.is_empty() {
            let role = if frames.is_empty() {
                ObserverExecutionRole::Hearing
            } else {
                ObserverExecutionRole::Vision
            };
            let execution = ObserverExecution {
                id: uuid::Uuid::new_v4().to_string(),
                started_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                role,
                effort: match role {
                    ObserverExecutionRole::Vision => self.config.observer.vision.effort.clone(),
                    ObserverExecutionRole::Hearing => self.config.observer.hearing.effort.clone(),
                },
                attempt: 1,
                max_attempts: u8::try_from(crate::observer::MAX_OBSERVER_ATTEMPTS)
                    .expect("observer attempt limit fits in u8"),
            };
            observer
                .set_execution_reporter(execution.id.clone(), self.observer_execution_tx.clone());
            Some(execution)
        } else {
            None
        };
        self.revision = self.revision.saturating_add(1);
        self.publish(snapshot_tx);
        let (cancellation, relay_stop) = linked_cancellation(
            runtime_cancellation.token.clone(),
            request_cancellation,
            runtime_cancellation.cause.clone(),
        );
        let provider_cancellation = cancellation.clone();
        let scope_generation = self.watch_scope_generation.clone();
        let scope_commit_lock = self.watch_scope_commit_lock.clone();
        let expected_generation = frames.first().map_or_else(
            || {
                self.watch_scope_generation
                    .load(std::sync::atomic::Ordering::Acquire)
            },
            |frame| frame.scope_generation,
        );
        let catch_panic_to_keep_agent = self.factory.is_none();
        let hearing_context = self.hearing_context.clone();
        let audio_to_ack = audio.clone();
        let microphone_commands = if frames.is_empty() {
            hearing_context
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .microphone_command_candidates(&audio)
        } else {
            None
        };
        observer.classify_microphone_commands(microphone_commands.as_ref().map(|batch| {
            crate::observer::MicrophoneCommandPrompt {
                ids: batch.ids.clone(),
                companion_name: self.companion_display_name.clone(),
            }
        }));
        let judge = self.judge.clone();
        let judge_generation = self.judge_generation;
        let judge_follow = self.config.judge.follow;
        let judge_enabled = judge.enabled();
        if judge_enabled && !judge_follow {
            let judge = judge.clone();
            let evaluation = judge.track_evaluation();
            // Move a capture owner into the future before detaching: it must also
            // survive when the observer finishes before the judge starts polling.
            let directories_for_judge = capture_directories.clone();
            let frames_for_judge = frames.clone();
            let audio_for_judge = audio.clone();
            let result_tx = judge_result_tx.clone();
            let scope_cancellation = self.watch_scope_cancellation();
            let scope_generation_for_judge = scope_generation.clone();
            tokio::spawn(async move {
                let _evaluation = evaluation;
                let current_generation =
                    scope_generation_for_judge.load(std::sync::atomic::Ordering::Acquire);
                if frames_for_judge
                    .iter()
                    .any(|frame| frame.scope_generation != current_generation)
                {
                    return;
                }
                let evaluation = judge
                    .evaluate(&frames_for_judge, &audio_for_judge, scope_cancellation)
                    .await;
                drop(directories_for_judge);
                if let Some(decision) = evaluation.decision {
                    let _ = result_tx
                        .send(ControlCommand::JudgeCompleted {
                            generation: judge_generation,
                            decision,
                        })
                        .await;
                }
            });
        }
        let follow_evaluation = (judge_follow && judge_enabled).then(|| judge.track_evaluation());
        let observation_delivery = self.observation_delivery;
        let task = tokio::spawn(async move {
            let _capture_directories = capture_directories;
            let (judge_decision, companion_delivery) = if let Some(_evaluation) = follow_evaluation
            {
                let evaluation = judge
                    .evaluate(&frames, &audio, provider_cancellation.clone())
                    .await;
                (
                    evaluation.decision,
                    allow_companion_delivery && evaluation.companion_delivery,
                )
            } else {
                (None, allow_companion_delivery)
            };
            let silence = microphone_commands.is_none()
                && judge_decision.as_ref().is_some_and(|decision| {
                    judge_follow
                        && decision.action == crate::judge::JudgeAction::Silence
                        && !provider_cancellation.is_cancelled()
                });
            let result = if silence {
                let audio_ids = audio
                    .iter()
                    .map(|record| record.id.clone())
                    .collect::<Vec<_>>();
                observer
                    .mark_audio_consumed(&audio_ids)
                    .map(|_| judge_silenced_observation(&frames, &audio))
                    .map_err(RuntimeError::from)
            } else {
                let observe = observer.observe_scoped_with_companion_delivery(
                    frames,
                    audio,
                    provider_cancellation,
                    ScopedObservationOptions {
                        expected_generation,
                        scope_generation,
                        scope_commit_lock,
                        allow_companion_delivery: companion_delivery,
                    },
                );
                if catch_panic_to_keep_agent {
                    std::panic::AssertUnwindSafe(observe)
                        .catch_unwind()
                        .await
                        .map_or_else(
                            |_| Err(RuntimeError::Closed),
                            |result| match result {
                                Ok(observation) => Ok(ObservationRecord::Visual(observation)),
                                Err(ObserverError::OutboxPending { record }) => Ok(*record),
                                Err(ObserverError::StaleScope) => {
                                    Err(RuntimeError::StaleWatchScope)
                                }
                                Err(error) => Err(RuntimeError::from(error)),
                            },
                        )
                } else {
                    observe.await.map_or_else(
                        |error| match error {
                            ObserverError::OutboxPending { record } => Ok(*record),
                            ObserverError::StaleScope => Err(RuntimeError::StaleWatchScope),
                            error => Err(RuntimeError::from(error)),
                        },
                        |observation| Ok(ObservationRecord::Visual(observation)),
                    )
                }
            };
            // 保存済みの結果は、helper 再起動や返信先の取消、outbox 配達失敗でも消費する。
            let result = result.and_then(|record| {
                let mut buffer = hearing_context.lock().map_err(|_| {
                    CompanionError::Persistence(PersistenceError::Invalid(
                        "音声文脈のロックが壊れています".to_owned(),
                    ))
                })?;
                for record in &audio_to_ack {
                    buffer.acknowledge_saved_audio(&record.id);
                }
                if let ObservationRecord::Visual(observation) = &record {
                    for segment in &observation.audio_segments {
                        buffer.acknowledge_saved_audio(&segment.id);
                    }
                }
                Ok(record)
            });
            Box::new(OperationOutcome::Observe {
                observer: Box::new(observer),
                result,
                microphone_commands,
                judge_generation,
                judge_decision,
                companion_delivery: companion_delivery
                    && observation_delivery == ObservationDelivery::Companion,
            })
        });
        StartResult::Running(Box::new(RunningOperation::linked(
            cancellation,
            runtime_cancellation.cause,
            relay_stop,
            OperationReply::Observation(response),
            task,
        )))
    }

    pub(super) fn process_heartbeat(
        &mut self,
        stagnation: Option<crate::state::StagnationObservation>,
        cancellation: CancellationToken,
        response: oneshot::Sender<Result<ObservationRecord, RuntimeError>>,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) {
        let result = if cancellation.is_cancelled() {
            Err(RuntimeError::Closed)
        } else {
            match self.observer.as_mut() {
                Some(observer) => match observer.no_change_with_stagnation(stagnation) {
                    Ok(observation) => Ok(observation),
                    Err(ObserverError::OutboxPending { record }) => Ok(*record),
                    Err(error) => Err(RuntimeError::from(error)),
                },
                None => Err(RuntimeError::ObserverUnavailable),
            }
        };
        if self.observation_delivery == ObservationDelivery::Companion {
            if let Ok(observation) = &result {
                self.pending_observations.push(observation.clone());
            }
        }
        let _ = response.send(result);
        self.revision = self.revision.saturating_add(1);
        self.publish(snapshot_tx);
    }

    pub(super) fn start_companion_observations(
        &mut self,
        observations: Vec<ObservationRecord>,
        context_notice: Option<String>,
        request_cancellation: CancellationToken,
        response: oneshot::Sender<Result<CompanionObservationResult, RuntimeError>>,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) -> StartResult {
        let Some(runtime_cancellation) = self.operation_cancellation.cancellation_for_start()
        else {
            let _ = response.send(Err(RuntimeError::ProviderStartsBlocked));
            return StartResult::Completed;
        };
        self.phase = RuntimePhase::Companion;
        self.publish(snapshot_tx);
        let Some(mut companion) = self.take_companion_for_proactive() else {
            let _ = response.send(Err(RuntimeError::CompanionUnavailable));
            self.phase = RuntimePhase::Idle;
            self.revision = self.revision.saturating_add(1);
            self.publish(snapshot_tx);
            return StartResult::Completed;
        };
        let user_epoch = match companion.user_epoch() {
            Ok(epoch) => epoch,
            Err(error) => {
                self.companion = Some(companion);
                let _ = response.send(Err(RuntimeError::Companion(error)));
                return StartResult::Completed;
            }
        };
        let (cancellation, relay_stop) = linked_cancellation(
            runtime_cancellation.token.clone(),
            request_cancellation,
            runtime_cancellation.cause.clone(),
        );
        let provider_cancellation = cancellation.clone();
        let catch_panic_to_keep_agent = self.factory.is_none();
        let task = tokio::spawn(async move {
            let process = companion.process_observations_candidate(
                observations,
                context_notice,
                provider_cancellation,
            );
            let result = if catch_panic_to_keep_agent {
                std::panic::AssertUnwindSafe(process)
                    .catch_unwind()
                    .await
                    .map_or_else(
                        |_| Err(RuntimeError::Closed),
                        |result| result.map_err(RuntimeError::from),
                    )
            } else {
                process.await.map_err(RuntimeError::from)
            };
            Box::new(OperationOutcome::CompanionObservations {
                companion: Box::new(companion),
                user_epoch,
                result,
            })
        });
        StartResult::Running(Box::new(RunningOperation::proactive(
            OperationCancellationHandle {
                token: cancellation,
                cause: runtime_cancellation.cause,
            },
            Some(relay_stop),
            OperationReply::CompanionObservation(response),
            task,
        )))
    }

    pub(super) fn start_companion_mailbox(
        &mut self,
        request_cancellation: CancellationToken,
        response: oneshot::Sender<Result<CompanionResponse, RuntimeError>>,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) -> StartResult {
        let Some(runtime_cancellation) = self.operation_cancellation.cancellation_for_start()
        else {
            let _ = response.send(Err(RuntimeError::ProviderStartsBlocked));
            return StartResult::Completed;
        };
        self.phase = RuntimePhase::Companion;
        self.publish(snapshot_tx);
        if let Some(observer) = self.observer.as_mut() {
            observer.retry_pending_outbox();
        }
        let Some(mut companion) = self.take_companion_for_proactive() else {
            let _ = response.send(Err(RuntimeError::CompanionUnavailable));
            self.phase = RuntimePhase::Idle;
            self.revision = self.revision.saturating_add(1);
            self.publish(snapshot_tx);
            return StartResult::Completed;
        };
        let (cancellation, relay_stop) = linked_cancellation(
            runtime_cancellation.token.clone(),
            request_cancellation,
            runtime_cancellation.cause.clone(),
        );
        let provider_cancellation = cancellation.clone();
        let catch_panic_to_keep_agent = self.factory.is_none();
        let turn_commit_lock = self.turn_commit_lock.clone();
        let task = tokio::spawn(async move {
            let process = companion
                .process_incoming_mailbox_decision(provider_cancellation, Some(turn_commit_lock));
            let result = if catch_panic_to_keep_agent {
                std::panic::AssertUnwindSafe(process)
                    .catch_unwind()
                    .await
                    .map_or_else(
                        |_| Err(RuntimeError::Closed),
                        |result| result.map_err(RuntimeError::from),
                    )
            } else {
                process.await.map_err(RuntimeError::from)
            };
            Box::new(OperationOutcome::CompanionMailbox {
                companion: Box::new(companion),
                result,
            })
        });
        StartResult::Running(Box::new(RunningOperation::proactive(
            OperationCancellationHandle {
                token: cancellation,
                cause: runtime_cancellation.cause,
            },
            Some(relay_stop),
            OperationReply::Companion(response),
            task,
        )))
    }

    pub(super) fn start_consolidate(
        &mut self,
        period: String,
        response: oneshot::Sender<Result<u64, RuntimeError>>,
    ) -> StartResult {
        let Some(cancellation) = self.operation_cancellation.cancellation_for_start() else {
            let _ = response.send(Err(RuntimeError::ProviderStartsBlocked));
            return StartResult::Completed;
        };
        let Some(mut memory) = self.memory.take() else {
            let _ = response.send(Err(RuntimeError::Factory(
                text(
                    TextKey::RuntimeMemoryMaintenanceUnavailable,
                    Locale::from_config(&self.config.ui.language),
                )
                .to_owned(),
            )));
            return StartResult::Completed;
        };
        let provider_cancellation = cancellation.token.clone();
        let catch_panic_to_keep_agent = self.factory.is_none();
        let task = tokio::spawn(async move {
            let consolidate = memory.consolidate(&period, provider_cancellation);
            let result = if catch_panic_to_keep_agent {
                std::panic::AssertUnwindSafe(consolidate)
                    .catch_unwind()
                    .await
                    .map_or_else(
                        |_| Err("memory consolidation が panic しました".to_owned()),
                        |result| result.map(|_| ()).map_err(|error| error.to_string()),
                    )
            } else {
                consolidate
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            };
            Box::new(OperationOutcome::Consolidate {
                memory: Box::new(memory),
                result,
            })
        });
        StartResult::Running(Box::new(RunningOperation::new(
            cancellation,
            OperationReply::Revision(response),
            task,
        )))
    }

    fn apply_operation_outcome(
        &mut self,
        outcome: OperationOutcome,
        operation: RunningOperation,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) -> PendingUserDrain {
        let append_restart_requested = operation.append_restart_requested();
        let preempted_for_user = operation.was_preempted_for_user();
        let config_update_cancelled = operation.cancellation.is_cancelled()
            && operation.cancellation_reason() == Some(OperationCancellationReason::ConfigUpdate);
        let agents_replaced = operation.agents_replaced;
        let reply = operation.reply;
        let mut pending_user_drain = PendingUserDrain::Unchanged;
        match outcome {
            OperationOutcome::Observe {
                observer,
                result,
                mut microphone_commands,
                judge_generation,
                judge_decision,
                companion_delivery,
            } => {
                let mut observer = *observer;
                observer.clear_execution_reporter();
                if let Some(batch) = &mut microphone_commands {
                    batch.selected_ids = observer.take_microphone_command_ids();
                }
                if !agents_replaced {
                    self.observer = Some(observer);
                }
                if let Ok(observation) = &result {
                    self.judge_trace_store.associate_observation(observation);
                }
                if judge_generation == self.judge_generation {
                    if let Some(judge_decision) = judge_decision {
                        self.latest_judge_decision = Some(judge_decision);
                    }
                }
                let result = if config_update_cancelled {
                    Err(RuntimeError::ConfigUpdateCancelled)
                } else if preempted_for_user {
                    match result {
                        Err(RuntimeError::Observer(ObserverError::Provider(_))) | Ok(_) => {
                            Err(RuntimeError::ObservationCancelled)
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    match result {
                        Ok(observation) if !companion_delivery => Ok(observation),
                        Ok(observation) => {
                            self.pending_observations.push(observation.clone());
                            if let Some(companion) = self.companion.as_mut() {
                                if let Err(error) = companion
                                    .queue_observations_for_user(std::slice::from_ref(&observation))
                                {
                                    self.schedule_initialization_retry(
                                        initialization_error_kind(&error),
                                        snapshot_tx,
                                    );
                                    Err(RuntimeError::from(error))
                                } else {
                                    Ok(observation)
                                }
                            } else {
                                Ok(observation)
                            }
                        }
                        Err(error) => Err(error),
                    }
                };
                let result = result.and_then(|observation| {
                    self.enqueue_microphone_commands(microphone_commands)?;
                    Ok(observation)
                });
                self.clear_observation_in_progress();
                if let OperationReply::Observation(response) = reply {
                    let _ = response.send(result);
                }
            }
            OperationOutcome::CompanionObservations {
                companion,
                user_epoch,
                result,
            } => {
                let mut companion = *companion;
                let response_result: Result<CompanionObservationResult, RuntimeError> =
                    if config_update_cancelled {
                        if let Ok(candidate) = result {
                            if let Err(error) = companion.discard_proactive_candidate(
                                &candidate.observations,
                                &candidate.consumed_observations,
                            ) {
                                self.schedule_initialization_retry(
                                    initialization_error_kind(&error),
                                    snapshot_tx,
                                );
                            }
                        } else {
                            companion.discard_provider_session();
                        }
                        self.companion_recovery_pending =
                            companion.has_pending_proactive_observations();
                        self.companion_recovery_at = None;
                        Err(RuntimeError::ConfigUpdateCancelled)
                    } else if preempted_for_user {
                        let response = if let Ok(candidate) = result {
                            let call_id = candidate.call_id.clone();
                            let deferred = candidate.deferred && call_id.is_none();
                            if let Err(error) = companion.discard_proactive_candidate(
                                &candidate.observations,
                                &candidate.consumed_observations,
                            ) {
                                self.schedule_initialization_retry(
                                    initialization_error_kind(&error),
                                    snapshot_tx,
                                );
                            }
                            CompanionObservationResult {
                                response: crate::companion::silent_response(),
                                call_id,
                                deferred,
                            }
                        } else {
                            companion.discard_provider_session();
                            CompanionObservationResult {
                                response: crate::companion::silent_response(),
                                call_id: None,
                                deferred: true,
                            }
                        };
                        self.companion_recovery_pending = true;
                        self.companion_recovery_at = None;
                        Ok(response)
                    } else {
                        match result {
                            Ok(candidate) => {
                                let candidate_call_id = candidate.call_id.clone();
                                let candidate_deferred = candidate.deferred;
                                let stale = match (
                                    companion.user_epoch(),
                                    companion.has_pending_user_inputs(),
                                ) {
                                    (Ok(epoch), Ok(has_pending)) => {
                                        epoch != user_epoch || has_pending
                                    }
                                    _ => true,
                                };
                                if stale {
                                    let _ = companion.discard_proactive_candidate(
                                        &candidate.observations,
                                        &candidate.consumed_observations,
                                    );
                                    self.companion_recovery_pending = true;
                                    self.companion_recovery_at = None;
                                    Ok(CompanionObservationResult {
                                        response: crate::companion::silent_response(),
                                        deferred: candidate_deferred && candidate_call_id.is_none(),
                                        call_id: candidate_call_id,
                                    })
                                } else {
                                    let decision_produced = candidate.decision_produced;
                                    let candidate_observations = candidate.observations.clone();
                                    let candidate_consumed_observations =
                                        candidate.consumed_observations.clone();
                                    let turn_commit_lock = self.turn_commit_lock.clone();
                                    let _turn_commit_guard = turn_commit_lock
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                                    match companion.commit_proactive_candidate_if_current(
                                        candidate, user_epoch,
                                    ) {
                                        Ok(Some(commit)) => {
                                            let call_id =
                                                commit.call_id.clone().or(candidate_call_id);
                                            if decision_produced {
                                                self.accept_companion_response(
                                                    &companion,
                                                    &commit.response,
                                                    commit.consumed_ids.clone(),
                                                    call_id.clone(),
                                                    commit.utterance_observation_ids.clone(),
                                                );
                                            }
                                            self.pending_observations.retain(|observation| {
                                                !commit
                                                    .consumed_ids
                                                    .iter()
                                                    .any(|id| id == observation.id())
                                            });
                                            self.clear_non_user_error();
                                            if !agents_replaced {
                                                self.initialization_retry_at = None;
                                                self.initialization_retry_delay =
                                                    Duration::from_secs(1);
                                            }
                                            self.companion_recovery_at = companion
                                                .proactive_retry_after()
                                                .map(|delay| Instant::now() + delay);
                                            Ok(CompanionObservationResult {
                                                response: commit.response,
                                                deferred: candidate_deferred && call_id.is_none(),
                                                call_id,
                                            })
                                        }
                                        Ok(None) => {
                                            self.companion_recovery_pending = true;
                                            self.companion_recovery_at = None;
                                            let _ = companion.discard_proactive_candidate(
                                                &candidate_observations,
                                                &candidate_consumed_observations,
                                            );
                                            Ok(CompanionObservationResult {
                                                response: crate::companion::silent_response(),
                                                deferred: candidate_deferred
                                                    && candidate_call_id.is_none(),
                                                call_id: candidate_call_id,
                                            })
                                        }
                                        Err(error) => {
                                            if companion.has_active_turn_commit().unwrap_or(false) {
                                                self.companion_recovery_pending = true;
                                                self.companion_recovery_at = None;
                                            }
                                            if let Err(restore_error) = companion
                                                .discard_proactive_candidate(
                                                    &candidate_observations,
                                                    &candidate_consumed_observations,
                                                )
                                            {
                                                self.schedule_initialization_retry(
                                                    initialization_error_kind(&restore_error),
                                                    snapshot_tx,
                                                );
                                            }
                                            Err(RuntimeError::Companion(error))
                                        }
                                    }
                                }
                            }
                            Err(error) => {
                                companion.discard_provider_session();
                                if let RuntimeError::Companion(companion_error) = &error {
                                    self.schedule_initialization_retry(
                                        initialization_error_kind(companion_error),
                                        snapshot_tx,
                                    );
                                }
                                Err(error)
                            }
                        }
                    };
                if !agents_replaced {
                    self.companion = Some(companion);
                }
                if let OperationReply::CompanionObservation(response) = reply {
                    let _ = response.send(response_result);
                }
            }
            OperationOutcome::CompanionMailbox {
                companion,
                mut result,
            } => {
                let mut companion = *companion;
                if config_update_cancelled {
                    companion.discard_provider_session();
                    result = Err(RuntimeError::ConfigUpdateCancelled);
                } else if preempted_for_user {
                    companion.discard_provider_session();
                }
                let proactive_retry_after = if config_update_cancelled {
                    None
                } else {
                    companion.proactive_retry_after()
                };
                if preempted_for_user && !config_update_cancelled {
                    self.companion_recovery_pending = true;
                    self.companion_recovery_at = None;
                    result = Ok(None);
                }
                if result.is_ok() && !preempted_for_user {
                    if let Ok(Some(response)) = &result {
                        self.accept_companion_response(
                            &companion,
                            response,
                            Vec::new(),
                            None,
                            Vec::new(),
                        );
                    }
                    self.pending_observations.clear();
                    self.companion_recovery_at =
                        proactive_retry_after.map(|delay| Instant::now() + delay);
                }
                if !agents_replaced {
                    self.companion = Some(companion);
                }
                if let OperationReply::Companion(response) = reply {
                    let _ = response.send(result.map(|decision| {
                        decision.unwrap_or_else(crate::companion::silent_response)
                    }));
                }
            }
            OperationOutcome::User {
                companion,
                active_input_id: input_id,
                operation_generation,
                result,
            } => {
                let mut companion = *companion;
                let mut terminal_user_failure = false;
                let waiter_ids = match &reply {
                    OperationReply::User(ids) => ids.clone(),
                    _ => Vec::new(),
                };
                let mut response_ids = waiter_ids.clone();
                let mut retry_without_response = false;
                let response_result;
                let mut response_call_id = None;
                let cancelled = self
                    .cancelled_user_message_ids
                    .iter()
                    .any(|cancelled| cancelled == &input_id);
                if cancelled {
                    let _ = companion.cancel_user_message(&input_id);
                    companion.discard_provider_session();
                    response_result = Err(RuntimeError::Closed);
                    self.operation_cancellation.renew_lane(OperationLane::Coo);
                } else if matches!(
                    &result,
                    Err(RuntimeError::Companion(CompanionError::DispatchSuperseded))
                ) {
                    response_result = Err(RuntimeError::Closed);
                    retry_without_response = true;
                } else if append_restart_requested {
                    companion.discard_provider_session();
                    response_result = Err(RuntimeError::Closed);
                    retry_without_response = true;
                    self.operation_cancellation.renew_lane(OperationLane::Coo);
                } else {
                    let mut committed_result = match result {
                        Ok(completed) => {
                            response_ids = completed.input_ids.clone();
                            response_call_id = completed.call_id.clone();
                            let turn_commit_lock = self.turn_commit_lock.clone();
                            let _turn_commit_guard = turn_commit_lock
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            match companion.commit_user_candidate(&completed, operation_generation)
                            {
                                Ok(consumed_ids) => {
                                    let finalization = if companion.uses_persistent_user_queue() {
                                        companion
                                            .normalize_pending_user_messages(&completed.input_ids)
                                    } else {
                                        companion.finalize_user_responses(&completed.input_ids)
                                    };
                                    match finalization {
                                        Ok(()) => {
                                            self.pending_observations.retain(|observation| {
                                                !consumed_ids
                                                    .iter()
                                                    .any(|id| id == observation.id())
                                            });
                                            self.complete_user_response(
                                                &companion,
                                                &completed.input_ids,
                                            );
                                            Ok(completed.response.clone())
                                        }
                                        Err(error) => Err(RuntimeError::Companion(error)),
                                    }
                                }
                                Err(error) => {
                                    companion.discard_provider_session();
                                    Err(RuntimeError::Companion(error))
                                }
                            }
                        }
                        Err(error) => {
                            companion.discard_provider_session();
                            Err(error)
                        }
                    };
                    let attachment_reason = match &committed_result {
                        Err(RuntimeError::Companion(CompanionError::AttachmentOcr(reason))) => {
                            Some(*reason)
                        }
                        _ => None,
                    };
                    if let Some(reason) = attachment_reason {
                        self.preserve_proactive_during_user_failure(&companion);
                        match self.record_attachment_ocr_failure(
                            &companion,
                            &input_id,
                            reason,
                            snapshot_tx,
                        ) {
                            Ok(retryable) => terminal_user_failure = !retryable,
                            Err(error) => {
                                self.schedule_user_retry(
                                    initialization_error_kind(&error),
                                    snapshot_tx,
                                );
                                committed_result = Err(RuntimeError::Companion(error));
                            }
                        }
                    }
                    if let Err(RuntimeError::Companion(error)) = &committed_result {
                        if let Err(error) = companion
                            .record_user_response_failure(std::slice::from_ref(&input_id), error)
                        {
                            committed_result = Err(RuntimeError::Companion(error));
                        }
                    }
                    if committed_result.is_err() {
                        match companion.settle_exhausted_user_responses() {
                            Ok(exhausted) => {
                                terminal_user_failure |=
                                    exhausted.iter().any(|(id, _, _)| id == &input_id)
                            }
                            Err(error) => committed_result = Err(RuntimeError::Companion(error)),
                        }
                    }
                    if attachment_reason.is_none() {
                        if let Err(RuntimeError::Companion(error)) = &committed_result {
                            self.preserve_proactive_during_user_failure(&companion);
                            if let Some(logger) = &self.logger {
                                let action = if terminal_user_failure {
                                    "stop"
                                } else {
                                    "retry"
                                };
                                let _ = logger.write("WARN", &format!(
                                    "利用者応答が失敗しました: input-id={input_id} action={action} error-type={} error={error}",
                                    initialization_error_kind(error).as_str()
                                ));
                            }
                            if !terminal_user_failure {
                                self.schedule_user_retry(
                                    initialization_error_kind(error),
                                    snapshot_tx,
                                );
                            }
                        }
                    }
                    if terminal_user_failure {
                        let terminal_error_kind = match &committed_result {
                            Err(RuntimeError::Companion(error)) => initialization_error_kind(error),
                            _ => RuntimeErrorKind::Provider,
                        };
                        if let Err(error) =
                            self.restore_terminal_user_failure(&companion, terminal_error_kind)
                        {
                            self.schedule_user_retry(
                                initialization_error_kind(&error),
                                snapshot_tx,
                            );
                            committed_result = Err(RuntimeError::Companion(error));
                        }
                    }
                    if let Err(RuntimeError::Companion(CompanionError::OutputMessage(message))) =
                        &committed_result
                    {
                        if let Some(error) = self.last_error.as_mut() {
                            error.message = Some(message.clone());
                        }
                    }
                    response_result = committed_result;
                }
                self.resume_proactive_after_user(&companion, cancelled || response_result.is_ok());
                if let Ok(response) = &response_result {
                    self.accept_companion_response(
                        &companion,
                        response,
                        response_ids.clone(),
                        response_call_id,
                        Vec::new(),
                    );
                }
                if !agents_replaced {
                    self.companion = Some(companion);
                }
                self.active_user_message_id = None;
                self.companion_draft = None;
                let pending_user_work = match self.companion.as_ref() {
                    Some(companion) => match companion.has_runnable_user_inputs() {
                        Ok(pending) => pending,
                        Err(error) => {
                            self.schedule_user_retry(
                                initialization_error_kind(&error),
                                snapshot_tx,
                            );
                            true
                        }
                    },
                    None => false,
                };
                pending_user_drain = if cancelled
                    || retry_without_response
                    || append_restart_requested
                    || terminal_user_failure
                    || (response_result.is_ok() && pending_user_work)
                {
                    self.user_retry_at = None;
                    self.user_retry_delay = Duration::from_secs(1);
                    PendingUserDrain::Continue
                } else {
                    PendingUserDrain::Pause
                };
                if matches!(&reply, OperationReply::User(_)) && !retry_without_response {
                    self.respond_user_waiters(&response_ids, response_result);
                }
            }
            OperationOutcome::Initialize {
                companion,
                delivery_status_before,
                result,
            } => {
                if agents_replaced {
                    return PendingUserDrain::Continue;
                }
                let delivery_status_after = companion.pending_delivery_status();
                let result = result.and_then(|()| {
                    self.restore_cancelled_message_status(&companion)?;
                    self.restore_terminal_user_failure(&companion, RuntimeErrorKind::Provider)
                });
                let mut companion = *companion;
                if preempted_for_user {
                    companion.discard_provider_session();
                }
                self.companion = Some(companion);
                match result {
                    Ok(()) => {
                        pending_user_drain = PendingUserDrain::Continue;
                        if self.provider_build_failed {
                            self.clear_non_user_error();
                            self.provider_build_failed = false;
                        }
                        self.companion_recovery_pending = true;
                        self.initialization_retry_at = None;
                        self.initialization_retry_delay = Duration::from_secs(1);
                        if delivery_status_before != delivery_status_after {
                            self.revision = self.revision.saturating_add(1);
                        }
                    }
                    Err(error) => {
                        pending_user_drain = PendingUserDrain::Continue;
                        if let Some(logger) = &self.logger {
                            let _ = logger.write(
                                "WARN",
                                "companion の保留観察の初期化に失敗しました: error-type=initialization",
                            );
                        }
                        self.schedule_initialization_retry(
                            initialization_error_kind(&error),
                            snapshot_tx,
                        );
                    }
                }
            }
            OperationOutcome::BuildAgents(_) if agents_replaced => {}
            OperationOutcome::BuildAgents(result) => match result {
                Ok(mut agents) => {
                    let config = self.config.clone();
                    if let Some(companion) = agents.companion.as_mut() {
                        companion.set_proactive_work_offers_enabled(
                            config.work.proactive_offers_enabled,
                        );
                    }
                    if let Err(error) = self.reconcile_work_offers(
                        &config,
                        WorkOfferAgent::Replace(agents.companion.as_ref()),
                    ) {
                        self.schedule_initialization_retry(
                            initialization_error_kind(&error),
                            snapshot_tx,
                        );
                        return pending_user_drain;
                    }
                    if preempted_for_user {
                        if let Some(companion) = agents.companion.as_mut() {
                            companion.discard_provider_session();
                        }
                    }
                    self.observer = agents.observer.take();
                    self.observation_delivery = agents.observation_delivery;
                    if let Some(companion) = agents.companion.as_ref() {
                        self.companion_display_name = companion.display_name().to_owned();
                    }
                    self.companion = agents.companion.take();
                    self.refresh_judge(&config, true);
                    self.refresh_user_preparer();
                    self.memory = agents.memory.take();
                    self.memory_run_at = self.memory.as_ref().map(|_| Instant::now());
                    self.agent_rebuild_pending = false;
                    self.user_commands_blocked = false;
                    self.initialization_retry_at = Some(Instant::now());
                }
                Err(_) => {
                    self.provider_build_failed = true;
                    if let Some(logger) = &self.logger {
                        let _ = logger.write(
                            "WARN",
                            "provider の構成に失敗しました: error-type=provider-build",
                        );
                    }
                    self.schedule_initialization_retry(RuntimeErrorKind::Provider, snapshot_tx);
                }
            },
            OperationOutcome::Memory(memory) => {
                if !agents_replaced {
                    let retry_now = memory.was_preempted();
                    self.memory = Some(*memory);
                    self.memory_run_at = Some(if retry_now {
                        Instant::now()
                    } else {
                        Instant::now() + Duration::from_secs(60)
                    });
                }
            }
            OperationOutcome::Consolidate { memory, result } => {
                if !agents_replaced {
                    self.memory = Some(*memory);
                }
                let result = result
                    .map(|_| {
                        self.revision = self.revision.saturating_add(1);
                        self.revision
                    })
                    .map_err(RuntimeError::Factory);
                if let OperationReply::Revision(response) = reply {
                    let _ = response.send(result);
                }
            }
            OperationOutcome::JudgeFeed { result } => {
                if let OperationReply::JudgeFeed(response) = reply {
                    let _ = response.send(result);
                }
            }
        }
        pending_user_drain
    }
}
