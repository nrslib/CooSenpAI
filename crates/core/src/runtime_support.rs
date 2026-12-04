use super::operation_state::{OperationCancellationCause, OperationCancellationReason};
use super::*;
use crate::locale::{text, Locale, TextKey};
use crate::provider::ProviderErrorKind;

pub fn empty_runtime(config: Config) -> RuntimeHandle {
    RuntimeActor::spawn(config, None, None)
}

#[derive(Clone, Copy, Default)]
pub(super) struct ReusedAgentUpdates {
    companion: bool,
    observer: bool,
    work_offers: bool,
}

pub(super) enum WorkOfferAgent<'a> {
    Reuse,
    Replace(Option<&'a CompanionAgent>),
}

impl ReusedAgentUpdates {
    fn apply_companion(
        &mut self,
        companion: &mut CompanionAgent,
        config: &Config,
    ) -> Result<(), RuntimeError> {
        if self.companion {
            companion.update_config(config.companion.clone())?;
            self.companion = false;
        }
        if self.work_offers {
            companion.set_proactive_work_offers_enabled(config.work.proactive_offers_enabled);
            self.work_offers = false;
        }
        Ok(())
    }

    fn apply_observer(&mut self, observer: &mut ObserverAgent, config: &Config) {
        if self.observer {
            observer.update_observer_config(config.observer.clone());
            self.observer = false;
        }
    }

    fn clear_companion(&mut self) {
        self.companion = false;
        self.work_offers = false;
    }
}

impl RuntimeHandle {
    pub async fn update_work_config(
        &self,
        work: crate::work::WorkConfig,
    ) -> Result<u64, RuntimeError> {
        self.update_work_config_inner(work, None).await
    }

    pub async fn update_work_config_at(
        &self,
        work: crate::work::WorkConfig,
        config_revision: u64,
    ) -> Result<u64, RuntimeError> {
        self.update_work_config_inner(work, Some(config_revision))
            .await
    }

    async fn update_work_config_inner(
        &self,
        work: crate::work::WorkConfig,
        config_revision: Option<u64>,
    ) -> Result<u64, RuntimeError> {
        self.ensure_open()?;
        let (response, result) = oneshot::channel();
        self.priority_tx
            .send(PriorityCommand::UpdateWorkConfig {
                work,
                config_revision,
                response,
            })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }

    pub async fn update_watch_enabled(&self, enabled: bool) -> Result<u64, RuntimeError> {
        self.update_watch_enabled_inner(enabled, None).await
    }

    pub async fn update_watch_enabled_at(
        &self,
        enabled: bool,
        config_revision: u64,
    ) -> Result<u64, RuntimeError> {
        self.update_watch_enabled_inner(enabled, Some(config_revision))
            .await
    }

    async fn update_watch_enabled_inner(
        &self,
        enabled: bool,
        config_revision: Option<u64>,
    ) -> Result<u64, RuntimeError> {
        self.ensure_open()?;
        let (response, result) = oneshot::channel();
        self.priority_tx
            .send(PriorityCommand::UpdateWatchEnabled {
                enabled,
                config_revision,
                response,
            })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }

    pub async fn update_keymap(
        &self,
        keymap: crate::config::KeymapConfig,
        config_revision: u64,
    ) -> Result<u64, RuntimeError> {
        self.ensure_open()?;
        let (response, result) = oneshot::channel();
        self.priority_tx
            .send(PriorityCommand::UpdateKeymap {
                keymap,
                config_revision,
                response,
            })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }

    pub async fn update_config_without_factory(&self, config: Config) -> Result<u64, RuntimeError> {
        self.ensure_open()?;
        validate_config(&config).map_err(RuntimeError::from)?;
        let (response, result) = oneshot::channel();
        self.priority_tx
            .send(PriorityCommand::UpdateConfigWithoutFactory {
                config: Box::new(config),
                response,
            })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }

    pub async fn update_audio_config(
        &self,
        audio: crate::config::AudioConfig,
        config_revision: u64,
    ) -> Result<u64, RuntimeError> {
        self.ensure_open()?;
        let (response, result) = oneshot::channel();
        self.priority_tx
            .send(PriorityCommand::UpdateAudioConfig {
                audio,
                config_revision,
                response,
            })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }

    pub async fn replace_companion(&self, companion: CompanionAgent) -> Result<u64, RuntimeError> {
        self.replace_companion_inner(companion, None).await
    }

    pub async fn replace_companion_with_config(
        &self,
        config: Config,
        companion: CompanionAgent,
    ) -> Result<u64, RuntimeError> {
        self.replace_companion_inner(companion, Some(config)).await
    }

    async fn replace_companion_inner(
        &self,
        companion: CompanionAgent,
        config: Option<Config>,
    ) -> Result<u64, RuntimeError> {
        self.ensure_open()?;
        let (response, result) = oneshot::channel();
        self.control_tx
            .send(ControlCommand::ReplaceCompanion {
                companion: Box::new(companion),
                config: config.map(Box::new),
                response,
            })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        result.await.map_err(|_| RuntimeError::ResponseDropped)?
    }
}

pub(super) fn drain_closed_commands(
    control_rx: &mut mpsc::Receiver<ControlCommand>,
    priority_rx: &mut mpsc::Receiver<PriorityCommand>,
    user_rx: &mut mpsc::Receiver<UserCommand>,
) {
    while let Ok(command) = control_rx.try_recv() {
        let response = match command {
            ControlCommand::BeginHearingSession { response, .. } => {
                let _ = response.send(Err(RuntimeError::Closed));
                None
            }
            ControlCommand::Observe(ObserveRequest { response, .. })
            | ControlCommand::Heartbeat { response, .. } => Some(response),
            ControlCommand::CompanionObservations { response, .. } => {
                let _ = response.send(Err(RuntimeError::Closed));
                None
            }
            ControlCommand::ProcessCompanionMailbox { response, .. } => {
                let _ = response.send(Err(RuntimeError::Closed));
                None
            }
            ControlCommand::JudgeFeed { response, .. } => {
                let _ = response.send(Err(RuntimeError::Closed));
                None
            }
            ControlCommand::ReplaceCompanion { response, .. } => {
                let _ = response.send(Err(RuntimeError::Closed));
                None
            }
            ControlCommand::ConsolidateMemory { response, .. } => {
                let _ = response.send(Err(RuntimeError::Closed));
                None
            }
            ControlCommand::JudgeCompleted { .. } => None,
        };
        if let Some(response) = response {
            let _ = response.send(Err(RuntimeError::Closed));
        }
    }
    while let Ok(command) = priority_rx.try_recv() {
        match command {
            PriorityCommand::UpdateConfig { response, .. }
            | PriorityCommand::UpdateConfigWithoutFactory { response, .. }
            | PriorityCommand::UpdateWorkConfig { response, .. }
            | PriorityCommand::UpdateWatchEnabled { response, .. }
            | PriorityCommand::UpdateKeymap { response, .. }
            | PriorityCommand::UpdateAudioConfig { response, .. }
            | PriorityCommand::ReplaceConfig { response, .. }
            | PriorityCommand::EnterDegraded { response, .. } => {
                let _ = response.send(Err(RuntimeError::Closed));
            }
            PriorityCommand::Quiesce { response, .. } => {
                let _ = response.send(Err(RuntimeError::Closed));
            }
            PriorityCommand::DeleteConversationLogDay { response, .. } => {
                let _ = response.send(Err(RuntimeError::Closed));
            }
            PriorityCommand::CancelUser { response, .. }
            | PriorityCommand::ResetCompanionEmotions { response } => {
                let _ = response.send(Err(RuntimeError::Closed));
            }
            PriorityCommand::RetryUser { response, .. } => {
                let _ = response.send(Err(RuntimeError::Closed));
            }
        }
    }
    while let Ok(command) = user_rx.try_recv() {
        match command {
            UserCommand::Enqueue(command) => {
                if let Some(response) = command.response {
                    let _ = response.send(Err(RuntimeError::Closed));
                }
            }
            UserCommand::WorkOfferDeclined { response } => {
                let _ = response.send(Err(RuntimeError::Closed));
            }
        }
    }
}

impl RuntimeActor {
    pub(super) fn accept_user_command(
        &mut self,
        command: UserCommand,
        _volatile_users: &mut std::collections::VecDeque<
            crate::companion_storage::PendingUserMessage,
        >,
        running_coo: &mut Option<RunningOperation>,
        running_observer: &mut Option<RunningOperation>,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) {
        let command = match command {
            UserCommand::Enqueue(command) => command,
            UserCommand::WorkOfferDeclined { response } => {
                let result = if self.user_commands_blocked {
                    Err(RuntimeError::Closed)
                } else {
                    self.revision = self.revision.saturating_add(1);
                    self.publish(snapshot_tx);
                    Ok(())
                };
                let _ = response.send(result);
                return;
            }
        };
        let UserQueueCommand { input_id, response } = *command;
        if self.user_commands_blocked {
            if let Some(response) = response {
                let _ = response.send(Err(RuntimeError::Closed));
            }
            return;
        }
        if let Some(response) = response {
            self.user_waiters.insert(input_id.clone(), response);
        }
        let preparer = self.user_preparer.read().ok().and_then(|slot| slot.clone());
        let Some(preparer) = preparer else {
            self.respond_user_waiters(&[input_id], Err(RuntimeError::CompanionUnavailable));
            return;
        };
        let persistent_queue = preparer.uses_persistent_queue();
        if preparer.owns_user_queue() && !persistent_queue {
            self.respond_user_waiters(&[input_id], Err(RuntimeError::CompanionUnavailable));
            return;
        }
        if let Some(companion) = self.companion.as_ref() {
            if let Ok(Some(completed)) = companion.completed_user_response(&input_id) {
                self.respond_user_waiters(&[input_id], Ok(completed));
                self.revision = self.revision.saturating_add(1);
                self.publish(snapshot_tx);
                return;
            }
        }
        // 実行中 user 操作では append 処理が共有キューを消費する。
        let user_operation_running = running_coo.as_ref().is_some_and(RunningOperation::is_user);
        if !user_operation_running {
            if persistent_queue {
                match preparer.pending_message(&input_id) {
                    Ok(Some(input)) if input.user_seq == 0 => {
                        match preparer.take_runtime_input(&input_id) {
                            Ok(Some(input)) => _volatile_users.push_back(input),
                            Ok(None) => {
                                self.respond_user_waiters(
                                    &[input_id],
                                    Err(RuntimeError::CompanionUnavailable),
                                );
                                return;
                            }
                            Err(error) => {
                                self.respond_user_waiters(
                                    &[input_id],
                                    Err(RuntimeError::from(error)),
                                );
                                return;
                            }
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        self.respond_user_waiters(
                            &[input_id],
                            Err(RuntimeError::CompanionUnavailable),
                        );
                        return;
                    }
                    Err(error) => {
                        self.respond_user_waiters(&[input_id], Err(RuntimeError::from(error)));
                        return;
                    }
                }
            } else {
                match preparer.take_runtime_input(&input_id) {
                    Ok(Some(input)) => _volatile_users.push_back(input),
                    Ok(None) => {
                        self.respond_user_waiters(
                            &[input_id],
                            Err(RuntimeError::CompanionUnavailable),
                        );
                        return;
                    }
                    Err(error) => {
                        self.respond_user_waiters(&[input_id], Err(RuntimeError::from(error)));
                        return;
                    }
                }
            }
        }
        self.user_input_sequence
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.user_work_pending = true;
        if let Some(operation) = running_observer.as_mut() {
            if self.preempt_operation_for_user(operation) && operation.is_observer() {
                self.observer_execution = None;
            }
        }
        if let Some(operation) = running_coo.as_mut() {
            if self.preempt_operation_for_user(operation) {
                self.companion_recovery_pending = true;
            } else if operation.is_user() {
                match self.append_pending_user_inputs(operation) {
                    Ok(
                        AppendPendingResult::NotUser
                        | AppendPendingResult::NoNewInput
                        | AppendPendingResult::Appended
                        | AppendPendingResult::RestartRequested,
                    ) => {}
                    Err(error) => {
                        self.schedule_user_retry(initialization_error_kind(&error), snapshot_tx)
                    }
                }
            }
        }
        self.revision = self.revision.saturating_add(1);
        self.publish(snapshot_tx);
    }

    pub(super) fn close_user_waiters(&mut self) {
        for (_, response) in self.user_waiters.drain() {
            let _ = response.send(Err(RuntimeError::Closed));
        }
    }

    pub(super) fn defer_companion_observation_wake(
        &mut self,
        observations: Vec<ObservationRecord>,
        response: oneshot::Sender<Result<CompanionObservationResult, RuntimeError>>,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) {
        let mut durable_observations = self.pending_observations.clone();
        durable_observations.extend(observations);
        durable_observations.sort_by(|left, right| {
            left.created_at()
                .cmp(right.created_at())
                .then_with(|| left.id().cmp(right.id()))
        });
        durable_observations.dedup_by(|left, right| left.id() == right.id());
        let Some(companion) = self.companion.as_mut() else {
            let _ = response.send(Err(RuntimeError::CompanionUnavailable));
            return;
        };
        if let Err(error) = companion.queue_observations_for_user(&durable_observations) {
            self.retry_failed_initialization("pending-observations", &error, snapshot_tx);
            let _ = response.send(Err(RuntimeError::from(error)));
            return;
        }
        for observation in durable_observations {
            if !self
                .pending_observations
                .iter()
                .any(|pending| pending.id() == observation.id())
            {
                self.pending_observations.push(observation);
            }
        }
        let _ = response.send(Ok(CompanionObservationResult {
            response: crate::companion::silent_response(),
            call_id: None,
            deferred: true,
        }));
        self.revision = self.revision.saturating_add(1);
        self.publish(snapshot_tx);
    }

    pub(super) fn respond_user_waiters(
        &mut self,
        input_ids: &[String],
        result: Result<CompanionResponse, RuntimeError>,
    ) {
        match result {
            Ok(response) => {
                for input_id in input_ids {
                    if let Some(waiter) = self.user_waiters.remove(input_id) {
                        let _ = waiter.send(Ok(response.clone()));
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                let mut first = true;
                let mut error = Some(error);
                for input_id in input_ids {
                    let Some(waiter) = self.user_waiters.remove(input_id) else {
                        continue;
                    };
                    let error = if first {
                        first = false;
                        error.take().expect("first waiter error")
                    } else {
                        RuntimeError::Factory(message.clone())
                    };
                    let _ = waiter.send(Err(error));
                }
            }
        }
    }
}

/*
 * The observer is a separate provider lane. Audio observations use this lane
 * so they wait for a running observer agent without consuming the Coo lane.
 */
pub(super) fn control_uses_observer(command: &ControlCommand) -> bool {
    matches!(
        command,
        ControlCommand::Observe(_) | ControlCommand::Heartbeat { .. }
    )
}

impl RuntimeActor {
    pub(super) fn apply_judge_decision(
        &mut self,
        generation: u64,
        decision: crate::judge::JudgeDecision,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) {
        if generation != self.judge_generation {
            return;
        }
        self.latest_judge_decision = Some(decision);
        self.revision = self.revision.saturating_add(1);
        self.publish(snapshot_tx);
    }

    pub(super) fn update_work_config(
        &mut self,
        work: crate::work::WorkConfig,
        config_revision: Option<u64>,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
        config_tx: &watch::Sender<Config>,
        coo_running: bool,
    ) -> Result<u64, RuntimeError> {
        let mut config = self.config.clone();
        config.work = work;
        if let Some(config_revision) = config_revision {
            config.revision = config_revision;
        }
        self.apply_reused_config(config, config_tx, coo_running, true)?;
        self.publish(snapshot_tx);
        Ok(self.revision)
    }

    pub(super) fn update_watch_enabled(
        &mut self,
        enabled: bool,
        config_revision: Option<u64>,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
        config_tx: &watch::Sender<Config>,
    ) -> u64 {
        let config_revision_changed =
            config_revision.is_some_and(|revision| self.config.revision != revision);
        if self.config.watch.enabled != enabled || config_revision_changed {
            self.config.watch.enabled = enabled;
            if let Some(config_revision) = config_revision {
                self.config.revision = config_revision;
            }
            self.revision = self.revision.saturating_add(1);
            self.publish_config(config_tx);
            self.publish(snapshot_tx);
        }
        self.revision
    }

    pub(super) fn update_keymap(
        &mut self,
        keymap: crate::config::KeymapConfig,
        config_revision: u64,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
        config_tx: &watch::Sender<Config>,
    ) -> u64 {
        self.config.keymap = keymap;
        self.config.revision = config_revision;
        self.revision = self.revision.saturating_add(1);
        self.publish_config(config_tx);
        self.publish(snapshot_tx);
        self.revision
    }

    pub(super) fn update_audio_config(
        &mut self,
        audio: crate::config::AudioConfig,
        config_revision: u64,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
        config_tx: &watch::Sender<Config>,
    ) -> Result<u64, RuntimeError> {
        if config_revision < self.config.revision
            || (config_revision == self.config.revision && audio != self.config.audio)
        {
            return Err(crate::config::ConfigError::RevisionConflict {
                expected: config_revision,
                actual: self.config.revision,
            }
            .into());
        }
        let mut config = self.config.clone();
        config.audio = audio;
        config.revision = config_revision;
        validate_config(&config)?;
        self.config = config;
        self.revision = self.revision.saturating_add(1);
        self.publish_config(config_tx);
        self.publish(snapshot_tx);
        Ok(self.revision)
    }

    pub(super) fn append_pending_user_inputs(
        &mut self,
        operation: &mut RunningOperation,
    ) -> Result<AppendPendingResult, CompanionError> {
        operation.append_pending_inputs(|ids| {
            self.record_carried_cancelled_messages(ids);
        })
    }

    pub(super) fn cancel_active_user(&mut self) -> Result<(), RuntimeError> {
        let input_id = self
            .active_user_message_id
            .clone()
            .or_else(|| self.terminal_user_input_id())
            .ok_or_else(|| {
                RuntimeError::Factory(
                    text(
                        TextKey::RuntimeCancelableReplyMissing,
                        Locale::from_config(&self.config.ui.language),
                    )
                    .to_owned(),
                )
            })?;
        self.cancel_user_input(&input_id)
    }

    pub(super) fn cancel_user_input(&mut self, input_id: &str) -> Result<(), RuntimeError> {
        let runtime_has_observations = !self.pending_observations.is_empty();
        let resume_proactive = if let Some(companion) = self.companion.as_mut() {
            companion.cancel_user_message(input_id)?;
            let has_observations =
                companion.has_pending_proactive_observations() || runtime_has_observations;
            has_observations && companion.proactive_recovery_can_start(&self.pending_observations)
        } else {
            let preparer = self
                .user_preparer
                .read()
                .map_err(|_| RuntimeError::CompanionUnavailable)?
                .clone()
                .ok_or(RuntimeError::CompanionUnavailable)?;
            preparer.cancel(input_id)?;
            false
        };
        self.suppressed_terminal_user_failure_ids
            .insert(input_id.to_owned());
        self.operation_cancellation.cancel_lane(OperationLane::Coo);
        self.operation_cancellation.renew_lane(OperationLane::Coo);
        if self.last_error.as_ref().is_some_and(|error| {
            error.terminal_user_input_id() == Some(input_id)
                || error
                    .attachment_ocr
                    .as_ref()
                    .is_some_and(|failure| failure.input_id == input_id)
        }) {
            self.last_error = None;
            self.user_work_pending = true;
            self.user_retry_at = None;
            self.user_retry_delay = Duration::from_secs(1);
        }
        self.active_user_message_id = None;
        if resume_proactive {
            self.companion_recovery_pending = true;
            self.companion_recovery_at = None;
        }
        if !self
            .cancelled_user_message_ids
            .iter()
            .any(|value| value == input_id)
        {
            self.cancelled_user_message_ids.push(input_id.to_owned());
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    pub(super) fn cancel_user_input_after_termination(
        &mut self,
        input_id: &str,
    ) -> Result<(), RuntimeError> {
        if let Some(companion) = self.companion.as_mut() {
            companion.cancel_user_message_after_termination(input_id)?;
        } else {
            let preparer = self
                .user_preparer
                .read()
                .map_err(|_| RuntimeError::CompanionUnavailable)?
                .clone()
                .ok_or(RuntimeError::CompanionUnavailable)?;
            preparer.cancel_after_termination(input_id)?;
        }
        self.cancel_user_input(input_id)
    }

    pub(super) fn validate_user_target(
        &self,
        command: &PriorityCommand,
    ) -> Result<(), RuntimeError> {
        match command {
            PriorityCommand::CancelUser {
                input_id: Some(expected),
                ..
            } => {
                let current = self
                    .active_user_message_id
                    .clone()
                    .or_else(|| self.terminal_user_input_id());
                let current = current.as_deref() == Some(expected.as_str());
                if current || self.has_terminal_user_response(expected)? {
                    return Ok(());
                }
            }
            PriorityCommand::RetryUser {
                input_id: Some(expected),
                ..
            } => {
                if self
                    .active_user_message_id
                    .as_ref()
                    .is_some_and(|active| active != expected)
                {
                    return Err(RuntimeError::Factory(
                        "別の発言を処理中のため再試行を取り消しました".into(),
                    ));
                }
                self.retry_user_input_id(Some(expected))?;
                return Ok(());
            }
            _ => return Ok(()),
        }
        Err(RuntimeError::Factory(
            "対象の発言が変わったため操作を取り消しました".into(),
        ))
    }

    fn has_terminal_user_response(&self, input_id: &str) -> Result<bool, RuntimeError> {
        let Some(companion) = self.companion.as_ref() else {
            return Ok(false);
        };
        Ok(companion
            .terminal_user_responses()?
            .into_iter()
            .any(|(candidate, _, _)| candidate == input_id))
    }

    fn retry_user_input_id(&self, expected: Option<&str>) -> Result<String, RuntimeError> {
        if let Some(expected) = expected {
            if self.terminal_user_input_id().as_deref() == Some(expected)
                || self.has_terminal_user_response(expected)?
            {
                return Ok(expected.to_owned());
            }
            if self.user_retry_at.is_none()
                || !self
                    .last_error
                    .as_ref()
                    .is_some_and(|error| error.belongs_to_user_input(expected))
            {
                return Err(RuntimeError::Factory(
                    "再試行できる発言はありません".to_owned(),
                ));
            }
            let preparer = self
                .user_preparer
                .read()
                .map_err(|_| RuntimeError::CompanionUnavailable)?
                .clone()
                .ok_or(RuntimeError::CompanionUnavailable)?;
            if preparer
                .pending_messages()?
                .into_iter()
                .any(|input| input.id == expected && !input.is_terminal())
            {
                return Ok(expected.to_owned());
            }
            return Err(RuntimeError::Factory(
                "再試行できる発言はありません".to_owned(),
            ));
        }
        if let Some(input_id) = self.terminal_user_input_id() {
            return Ok(input_id);
        }
        if self.last_error.is_none() || self.user_retry_at.is_none() {
            return Err(RuntimeError::Factory(
                "再試行できる発言はありません".to_owned(),
            ));
        }
        let preparer = self
            .user_preparer
            .read()
            .map_err(|_| RuntimeError::CompanionUnavailable)?
            .clone()
            .ok_or(RuntimeError::CompanionUnavailable)?;
        preparer
            .pending_messages()?
            .into_iter()
            .find(|input| !input.is_terminal())
            .map(|input| input.id)
            .ok_or_else(|| {
                RuntimeError::Factory(
                    text(
                        TextKey::RuntimeRetryableReplyMissing,
                        Locale::from_config(&self.config.ui.language),
                    )
                    .to_owned(),
                )
            })
    }

    pub(super) fn retry_user(&mut self, expected: Option<&str>) -> Result<String, RuntimeError> {
        let input_id = self.retry_user_input_id(expected)?;
        let retry_input_id = self
            .user_preparer
            .read()
            .map_err(|_| RuntimeError::CompanionUnavailable)?
            .as_ref()
            .ok_or(RuntimeError::CompanionUnavailable)?
            .retry_user_input(&input_id)?;
        self.suppressed_terminal_user_failure_ids
            .insert(input_id.clone());
        self.operation_cancellation.renew();
        if self
            .last_error
            .as_ref()
            .is_some_and(|error| error.belongs_to_user_input(&input_id))
        {
            self.last_error = None;
        }
        self.user_retry_at = None;
        self.user_retry_delay = Duration::from_secs(1);
        self.active_user_message_id = None;
        self.revision = self.revision.saturating_add(1);
        Ok(retry_input_id)
    }

    pub(super) fn terminal_user_input_id(&self) -> Option<String> {
        if let Some(input_id) = self
            .last_error
            .as_ref()
            .and_then(RuntimeLastError::terminal_user_input_id)
        {
            return Some(input_id.to_owned());
        }
        let companion = self.companion.as_ref()?;
        companion
            .first_terminal_attachment_failure()
            .ok()
            .flatten()
            .map(|(input_id, _)| input_id)
            .or_else(|| {
                companion
                    .first_terminal_user_response()
                    .ok()
                    .flatten()
                    .map(|(input_id, _, _)| input_id)
            })
    }

    pub(super) fn refresh_user_preparer(&mut self) {
        self.cancelled_message_status_loaded = false;
        self.hearing_context
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_persistent(self.observation_delivery == ObservationDelivery::Companion);
        if let Some(companion) = self.companion.as_mut() {
            companion.set_hearing_context(self.hearing_context.clone());
        }
        if let Ok(mut slot) = self.user_preparer.write() {
            *slot = self.companion.as_ref().map(|companion| {
                companion.user_message_preparer_with_runtime_queue(self.runtime_user_queue.clone())
            });
        }
    }
    pub(super) fn take_companion_for_proactive(&mut self) -> Option<CompanionAgent> {
        let mut companion = self.companion.take()?;
        companion.set_work_offer_publication(self.work_offer_publication.clone());
        Some(companion)
    }

    pub(super) fn reconcile_work_offers(
        &mut self,
        config: &Config,
        companion: WorkOfferAgent<'_>,
    ) -> Result<(), CompanionError> {
        let provider_changed = self.config.companion.provider != config.companion.provider;
        let disabled =
            self.config.work.proactive_offers_enabled && !config.work.proactive_offers_enabled;
        let replacement_ineligible = matches!(companion, WorkOfferAgent::Replace(next)
            if !next.is_some_and(CompanionAgent::work_offers_eligible));
        if !provider_changed && !disabled && !replacement_ineligible {
            return Ok(());
        }

        // Serialize invalidation with offer creation in the mailbox and actor commit paths.
        let _guard = self
            .turn_commit_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(previous) = self
            .user_preparer
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            previous.invalidate_work_offers(provider_changed)?;
        }
        if let WorkOfferAgent::Replace(Some(next)) = companion {
            next.invalidate_work_offers(provider_changed)?;
        }
        std::mem::take(&mut self.work_offer_publication).cancel();
        Ok(())
    }

    pub(super) async fn replace_companion_config(
        &mut self,
        companion: CompanionAgent,
        config: Option<Config>,
    ) -> Result<u64, RuntimeError> {
        let config_revision = config.as_ref().map(|config| config.revision);
        let config = config
            .map(|config| self.merge_config_update(config))
            .transpose()?;
        let next_config = config.unwrap_or_else(|| self.config.clone());
        let invalidates_operations = invalidates_running_operations(&self.config, &next_config);
        let companion =
            companion.with_proactive_work_offers_enabled(next_config.work.proactive_offers_enabled);
        self.reconcile_work_offers(&next_config, WorkOfferAgent::Replace(Some(&companion)))?;
        companion.synchronize_emotions()?;
        self.companion = Some(companion);
        self.reused_agent_updates.clear_companion();
        if invalidates_operations {
            self.begin_config_cancellation(&next_config);
            self.operation_cancellation.renew();
        }
        self.refresh_judge(&next_config, invalidates_operations);
        self.config = next_config;
        if let Some(revision) = config_revision {
            self.full_config_revision = revision;
        }
        self.refresh_user_preparer();
        self.companion_display_name = self.companion.as_ref().map_or_else(
            || self.config.companion.display_name.clone(),
            |agent| agent.display_name().to_owned(),
        );
        self.user_commands_blocked = false;
        self.initialization_retry_delay = Duration::from_secs(1);
        self.initialization_retry_at = Some(Instant::now());
        self.revision = self.revision.saturating_add(1);
        Ok(self.revision)
    }

    pub(super) async fn update_config(&mut self, config: Config) -> Result<u64, RuntimeError> {
        let config_revision = config.revision;
        let config = self.merge_config_update(config)?;
        if let Some(factory) = &self.factory {
            let mut agents = factory
                .build(&config)
                .await
                .map_err(RuntimeError::Factory)?;
            self.record_provider_build_recovery();
            let next_companion = agents.companion.take().map(|companion| {
                companion.with_proactive_work_offers_enabled(config.work.proactive_offers_enabled)
            });
            self.reconcile_work_offers(&config, WorkOfferAgent::Replace(next_companion.as_ref()))?;
            if let Some(companion) = &next_companion {
                companion.synchronize_emotions()?;
                self.companion_display_name = companion.display_name().to_owned();
            }
            self.observer = agents.observer.take();
            self.observation_delivery = agents.observation_delivery;
            self.companion = next_companion;
            self.reused_agent_updates = ReusedAgentUpdates::default();
            self.reused_agent_retry_at = None;
            self.refresh_user_preparer();
            self.memory = agents.memory.take();
            self.memory_run_at = self.memory.as_ref().map(|_| Instant::now());
            self.initialization_retry_delay = Duration::from_secs(1);
            self.initialization_retry_at = self.companion.as_ref().map(|_| Instant::now());
            self.user_commands_blocked = false;
        } else {
            self.validate_reused_providers(&config)?;
            self.reconcile_work_offers(&config, WorkOfferAgent::Reuse)?;
            if let Some(companion) = self.companion.as_mut() {
                companion.set_proactive_work_offers_enabled(config.work.proactive_offers_enabled);
                companion.update_config(config.companion.clone())?;
            }
            if let Some(observer) = self.observer.as_mut() {
                observer.update_observer_config(config.observer.clone());
            }
        }
        self.invalidate_watch_context_if_allowlist_changed(&config)?;
        self.refresh_judge(&config, true);
        self.operation_cancellation.renew();
        self.full_config_revision = config_revision;
        self.config = config;
        self.revision = self.revision.saturating_add(1);
        Ok(self.revision)
    }

    fn validate_reused_providers(&self, config: &Config) -> Result<(), RuntimeError> {
        if config.observer.vision.provider != self.config.observer.vision.provider
            || config.observer.vision.model != self.config.observer.vision.model
            || config.observer.vision.executable != self.config.observer.vision.executable
            || config.observer.hearing.provider != self.config.observer.hearing.provider
            || config.observer.hearing.model != self.config.observer.hearing.model
            || config.observer.hearing.executable != self.config.observer.hearing.executable
            || config.companion.provider != self.config.companion.provider
            || config.companion.model != self.config.companion.model
            || config.companion.executable != self.config.companion.executable
        {
            return Err(RuntimeError::Factory(
                text(
                    TextKey::RuntimeFactoryRebuildUnavailable,
                    Locale::from_config(&self.config.ui.language),
                )
                .to_owned(),
            ));
        }
        Ok(())
    }

    pub(super) fn update_config_without_factory(
        &mut self,
        config: Config,
        config_tx: &watch::Sender<Config>,
        coo_running: bool,
        observer_running: bool,
    ) -> Result<u64, RuntimeError> {
        let config_revision = config.revision;
        let config = self.merge_config_update(config)?;
        self.validate_reused_providers(&config)?;
        self.apply_reused_config(config, config_tx, coo_running, observer_running)?;
        self.refresh_judge(&self.config.clone(), false);
        self.full_config_revision = config_revision;
        Ok(self.revision)
    }

    pub(super) fn validate_no_factory_config_update(
        &self,
        config: &Config,
    ) -> Result<(), RuntimeError> {
        self.validate_reused_providers(&self.merge_config_update(config.clone())?)
    }

    fn apply_reused_config(
        &mut self,
        config: Config,
        config_tx: &watch::Sender<Config>,
        coo_running: bool,
        observer_running: bool,
    ) -> Result<(), RuntimeError> {
        self.reconcile_work_offers(&config, WorkOfferAgent::Reuse)?;
        let mut updates = self.reused_agent_updates;
        updates.companion |= self.config.companion != config.companion;
        updates.observer |= self.config.observer != config.observer;
        updates.work_offers |=
            self.config.work.proactive_offers_enabled != config.work.proactive_offers_enabled;
        if let Some(companion) = self.companion.as_mut().filter(|_| !coo_running) {
            updates.apply_companion(companion, &config)?;
            self.companion_display_name = companion.display_name().to_owned();
        }
        if let Some(observer) = self.observer.as_mut().filter(|_| !observer_running) {
            updates.apply_observer(observer, &config);
        }
        self.invalidate_watch_context_if_allowlist_changed(&config)?;
        self.reused_agent_updates = updates;
        self.config = config;
        self.revision = self.revision.saturating_add(1);
        self.publish_config(config_tx);
        Ok(())
    }

    pub(super) fn companion_config_pending(&self) -> bool {
        self.companion.is_some()
            && (self.reused_agent_updates.companion || self.reused_agent_updates.work_offers)
    }

    pub(super) fn apply_returned_agent_config(
        &mut self,
        coo_idle: bool,
        observer_idle: bool,
        snapshot_tx: &watch::Sender<RuntimeSnapshot>,
    ) {
        let observer_pending =
            observer_idle && self.observer.is_some() && self.reused_agent_updates.observer;
        if let Some(observer) = self.observer.as_mut().filter(|_| observer_pending) {
            self.reused_agent_updates
                .apply_observer(observer, &self.config);
        }

        let companion_pending = coo_idle
            && self.companion_config_pending()
            && self
                .reused_agent_retry_at
                .is_none_or(|deadline| deadline <= Instant::now());
        if let Some(companion) = self.companion.as_mut().filter(|_| companion_pending) {
            let result = self
                .reused_agent_updates
                .apply_companion(companion, &self.config);
            self.companion_display_name = companion.display_name().to_owned();
            self.reused_agent_retry_at = result.err().map(|error| {
                if let Some(logger) = &self.logger {
                    let _ = logger.write(
                        "WARN",
                        &format!("エージェントへの設定反映を再試行します: {error}"),
                    );
                }
                Instant::now() + Duration::from_secs(1)
            });
        }
        if observer_pending || companion_pending {
            self.revision = self.revision.saturating_add(1);
            self.publish(snapshot_tx);
        }
    }

    pub(super) fn enter_degraded(&mut self, error: RuntimeLastError) -> u64 {
        self.operation_cancellation.cancel_current();
        self.observer = None;
        self.companion = None;
        self.reused_agent_updates = ReusedAgentUpdates::default();
        self.reused_agent_retry_at = None;
        self.refresh_user_preparer();
        self.memory = None;
        self.initialization_retry_at = None;
        self.memory_run_at = None;
        self.last_error = Some(error);
        self.phase = RuntimePhase::Idle;
        self.revision = self.revision.saturating_add(1);
        self.revision
    }

    pub(super) fn quiesce_runtime(&mut self, clear_user_state: bool) -> u64 {
        self.operation_cancellation.cancel_current();
        self.observer = None;
        self.companion = None;
        self.reused_agent_updates = ReusedAgentUpdates::default();
        self.reused_agent_retry_at = None;
        self.refresh_user_preparer();
        self.memory = None;
        self.initialization_retry_at = None;
        self.memory_run_at = None;
        self.phase = RuntimePhase::Idle;
        self.active_user_message_id = None;
        self.companion_draft = None;
        self.latest_companion_thought = None;
        self.latest_companion_thought_generation = None;
        if clear_user_state {
            // 会話切り替え時は、永続 cursor から選択世代の観察を再付与する。
            // 揮発キューを残すと、切り替え先の recovery に旧世代の観察が混ざる。
            self.pending_observations.clear();
            self.cancelled_user_message_ids.clear();
            self.carried_cancelled_user_message_ids.clear();
            self.user_retry_at = None;
            self.user_retry_delay = Duration::from_secs(1);
            self.companion_recovery_pending = false;
            self.companion_recovery_at = None;
            self.suppressed_terminal_user_failure_ids.clear();
            self.last_error = self
                .last_error
                .take()
                .filter(|error| !error.is_conversation_user_error());
        }
        self.revision = self.revision.saturating_add(1);
        self.revision
    }

    pub(super) fn replace_config(
        &mut self,
        config: Config,
        mut agents: RuntimeAgents,
        cancel_running: bool,
        coo_running: bool,
    ) -> Result<u64, RuntimeError> {
        let config_revision = config.revision;
        let config = self.merge_config_update(config)?;
        let mut next_companion = agents.companion.take().map(|companion| {
            companion.with_proactive_work_offers_enabled(config.work.proactive_offers_enabled)
        });
        self.reconcile_work_offers(&config, WorkOfferAgent::Replace(next_companion.as_ref()))?;
        if let Some(companion) = &mut next_companion {
            if coo_running {
                // An active turn can hold the cursor lock across a provider call.
                let previous = self
                    .user_preparer
                    .read()
                    .unwrap_or_else(|error| error.into_inner());
                if let Some(previous) = previous.as_ref() {
                    companion.retain_emotion_state(previous);
                }
            } else {
                companion.synchronize_emotions()?;
            }
            self.companion_display_name = companion.display_name().to_owned();
        }
        self.observer = agents.observer.take();
        self.observation_delivery = agents.observation_delivery;
        self.companion = next_companion;
        self.reused_agent_updates = ReusedAgentUpdates::default();
        self.reused_agent_retry_at = None;
        self.refresh_user_preparer();
        self.memory = agents.memory.take();
        self.memory_run_at = self.memory.as_ref().map(|_| Instant::now());
        self.invalidate_watch_context_if_allowlist_changed(&config)?;
        self.refresh_judge(&config, cancel_running);
        self.full_config_revision = config_revision;
        self.config = config;
        self.user_commands_blocked = false;
        self.initialization_retry_delay = Duration::from_secs(1);
        self.initialization_retry_at = self.companion.as_ref().map(|_| Instant::now());
        if cancel_running {
            self.operation_cancellation.renew();
        }
        self.revision = self.revision.saturating_add(1);
        if self.companion.is_some() {
            self.record_provider_build_recovery();
        }
        Ok(self.revision)
    }

    pub(super) fn merge_config_update(&self, mut config: Config) -> Result<Config, RuntimeError> {
        if config.revision < self.full_config_revision
            || (config.revision == self.config.revision && config.audio != self.config.audio)
        {
            return Err(crate::config::ConfigError::RevisionConflict {
                expected: config.revision,
                actual: self.config.revision,
            }
            .into());
        }
        // provider 候補の構築中に確定した音声 intent は、古い full config で戻さない。
        if config.revision < self.config.revision {
            config.audio = self.config.audio.clone();
            config.revision = self.config.revision;
        }
        validate_config(&config)?;
        Ok(config)
    }

    fn invalidate_watch_context_if_allowlist_changed(
        &mut self,
        next: &Config,
    ) -> Result<(), RuntimeError> {
        if !self.allowlist_scope_changed(next) {
            return Ok(());
        }
        let since = chrono::Utc::now();
        if let Some(companion) = self.companion.as_mut() {
            companion.invalidate_watch_context(since)?;
        }
        if let Some(observer) = self.observer.as_mut() {
            observer.persist_watch_context_cutoff(since)?;
            observer.invalidate_previous_watch_context();
        }
        self.pending_observations
            .retain(ObservationRecord::is_audio);
        Ok(())
    }

    pub(super) fn allowlist_scope_changed(&self, next: &Config) -> bool {
        self.config
            .capture
            .allowlist
            .effective_scope_changed(&next.capture.allowlist)
    }

    pub(super) fn refresh_judge(&mut self, config: &Config, cancel_running: bool) {
        let judge_config = self.factory.as_ref().map_or_else(
            || config.judge.clone(),
            |factory| factory.resolve_judge_config(config),
        );
        let feedback_store = match self.companion.as_ref() {
            Some(companion) => companion.judge_feedback_store_path(),
            None => self
                .user_preparer
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .and_then(crate::companion::user::UserMessagePreparer::judge_feedback_store_path),
        };
        if self.judge.config() == &judge_config
            && self.judge.feedback_store_path() == feedback_store.as_deref()
        {
            return;
        }
        let start_gate = self.judge.begin_shutdown(cancel_running);
        self.judge_generation = self.judge_generation.saturating_add(1);
        self.judge = std::sync::Arc::new(
            crate::judge::JudgeAgent::new_with_start_gate(judge_config, start_gate)
                .with_feedback_store_if_present(feedback_store)
                .with_trace_store(self.judge_trace_store.clone())
                .with_logger(self.logger.clone()),
        );
        self.latest_judge_decision = None;
    }
}

pub(super) fn linked_cancellation(
    operation: CancellationToken,
    request: CancellationToken,
    cause: OperationCancellationCause,
) -> (CancellationToken, CancellationToken) {
    let effective = CancellationToken::new();
    if operation.is_cancelled() || request.is_cancelled() {
        cause.mark(OperationCancellationReason::Other);
        effective.cancel();
    }
    let output = effective.clone();
    let stop = CancellationToken::new();
    let relay_stop = stop.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = operation.cancelled() => {
                cause.mark(OperationCancellationReason::Other);
                output.cancel();
            }
            _ = request.cancelled() => {
                cause.mark(OperationCancellationReason::Other);
                output.cancel();
            }
            _ = relay_stop.cancelled() => {}
        }
    });
    (effective, stop)
}

pub(super) fn initialization_error_kind(error: &CompanionError) -> RuntimeErrorKind {
    match error {
        CompanionError::Provider(error) if error.kind == ProviderErrorKind::Timeout => {
            RuntimeErrorKind::ProviderTimeout
        }
        CompanionError::Cancelled
        | CompanionError::DispatchSuperseded
        | CompanionError::Provider(_)
        | CompanionError::Output
        | CompanionError::OutputMessage(_)
        | CompanionError::ObservationPrompt
        | CompanionError::LimitReached
        | CompanionError::AttachmentOcr(_) => RuntimeErrorKind::Provider,
        CompanionError::Usage(_)
        | CompanionError::Persistence(_)
        | CompanionError::Memory(_)
        | CompanionError::AudioPendingOverflow => RuntimeErrorKind::Persistence,
        CompanionError::Mailbox(_) => RuntimeErrorKind::Mailbox,
        CompanionError::Outbox(_) => RuntimeErrorKind::Outbox,
        CompanionError::Log(_) => RuntimeErrorKind::Logging,
        CompanionError::Json(_) => RuntimeErrorKind::Serialization,
    }
}

pub(super) fn config_update_last_error(error: &RuntimeError, locale: Locale) -> RuntimeLastError {
    let issues = match error {
        RuntimeError::Config(crate::config::ConfigError::Validation(issues)) => {
            issues.iter().map(|issue| issue.localized(locale)).collect()
        }
        _ => Vec::new(),
    };
    RuntimeLastError {
        kind: RuntimeErrorKind::Config,
        source: RuntimeErrorSource::Config,
        occurred_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        message: Some(
            text(TextKey::ConfigUpdateFailed, locale)
                .replace("{error}", &error.format_for_locale(locale)),
        ),
        issues,
        attachment_ocr: None,
        user_response: None,
        user_input_id: None,
    }
}
