use super::user::UserMessagePreparer;
use super::user_prompt::format_appended_user_message;
use super::*;
use crate::attachments::bound_text_attachment;
use crate::companion_cursor::OWNED_USER_ID_PREFIX;
use crate::companion_storage::{
    PendingAttachmentFailure, PendingFrameContextChange, PendingInput, PendingUserMessage,
};
use crate::provider::ProviderMidTurnInput;
use std::path::PathBuf;
use uuid::Uuid;

pub(crate) fn persist_accepted_work_offer_input(
    storage: &CompanionStorage,
    store: &crate::work::WorkOfferStore,
    offer: &crate::work::WorkOffer,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<PendingUserMessage, CompanionError> {
    let input_id = offer
        .accepted_input_id
        .clone()
        .unwrap_or_else(|| crate::work::accepted_input_id(&offer.id));
    let existing = storage
        .load_all_conversation()?
        .into_iter()
        .find(|entry| entry.id == input_id);
    let created_at = existing.as_ref().map_or_else(
        || now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        |entry| entry.created_at.clone(),
    );
    let input = PendingUserMessage::for_work_offer_acceptance(offer, created_at);
    let expected_entry = input.conversation_entry();
    if existing.is_some_and(|entry| entry != expected_entry) {
        return Err(PersistenceError::Invalid(
            "受諾ユーザー入力の ID が別の内容に使われています".into(),
        )
        .into());
    }
    if storage.append_conversation_once_at(&expected_entry, now)? {
        storage.record_stagnation_reaction_at(now);
    }
    let enqueued = storage.enqueue_user_input(input)?;
    if enqueued.message != expected_entry.message
        || enqueued.work_offer_id.as_deref() != Some(offer.id.as_str())
        || enqueued.conversation_generation != offer.conversation_generation
    {
        return Err(
            PersistenceError::Invalid("受諾ユーザー入力の永続内容が一致しません".into()).into(),
        );
    }
    store.reconcile_user_epoch(
        offer.conversation_generation,
        storage.load_cursor()?.user_epoch,
    )?;
    store.complete_acceptance_enqueue(&offer.id, &enqueued.id)?;
    Ok(enqueued)
}

impl UserMessagePreparer {
    pub(crate) fn cancelled_message_status(
        &self,
    ) -> Result<(Vec<String>, Vec<String>), CompanionError> {
        let Some(storage) = &self.storage else {
            return Ok((Vec::new(), Vec::new()));
        };
        let cursor = storage.load_cursor()?;
        Ok((
            cursor.cancelled_input_ids,
            cursor.dispatched_interrupted_input_ids,
        ))
    }

    pub(crate) fn record_interrupted_dispatch(&self, ids: &[String]) -> Result<(), CompanionError> {
        if let Some(storage) = &self.storage {
            storage.record_interrupted_dispatch(ids)?;
        }
        Ok(())
    }

    pub(crate) fn uses_persistent_queue(&self) -> bool {
        self.storage.is_some() && self.delivery_ownership == DeliveryOwnership::Owner
    }

    pub(crate) fn owns_user_queue(&self) -> bool {
        self.delivery_ownership == DeliveryOwnership::Owner
    }

    fn work_offer_action_parts(
        &self,
    ) -> Result<(&CompanionStorage, &crate::work::WorkOfferStore), CompanionError> {
        if !self.work_executor_available || !self.uses_persistent_queue() {
            return Err(PersistenceError::Invalid(
                "現在の設定では作業の申し出へ応答できません".into(),
            )
            .into());
        }
        let storage = self.storage.as_ref().ok_or_else(|| {
            PersistenceError::Invalid("作業の申し出の storage がありません".into())
        })?;
        let store = self
            .work_offer_store
            .as_ref()
            .ok_or_else(|| PersistenceError::Invalid("作業の申し出の store がありません".into()))?;
        let onboarding =
            crate::onboarding::OnboardingStore::new(storage.config_paths()?.onboarding)
                .load()
                .map_err(|error| PersistenceError::Invalid(error.to_string()))?;
        if onboarding.tutorial_active() {
            return Err(PersistenceError::Invalid(
                "チュートリアル中は作業の申し出へ応答できません".into(),
            )
            .into());
        }
        Ok((storage, store))
    }

    pub(crate) fn invalidate_work_offers(&self, all: bool) -> Result<(), CompanionError> {
        if let (Some(storage), Some(store)) = (&self.storage, &self.work_offer_store) {
            if all {
                store.invalidate_all()?;
            } else {
                store.invalidate_current(storage.conversation_generation()?)?;
            }
        }
        Ok(())
    }

    pub(crate) fn judge_feedback_store_path(&self) -> Option<PathBuf> {
        self.storage
            .as_ref()
            .map(CompanionStorage::judge_feedback_store_path)
    }

    pub(crate) fn accept_work_offer(
        &self,
        offer_id: &str,
        conversation_generation: u64,
    ) -> Result<PendingUserMessage, CompanionError> {
        let (storage, store) = self.work_offer_action_parts()?;
        let _generation_guard =
            crate::conversation_archive::acquire_conversation_reset_lock(&storage.config_paths()?)?;
        let offer = store.accept(offer_id, conversation_generation)?;
        persist_accepted_work_offer_input(storage, store, &offer, self.clock.now())
    }

    pub(crate) fn decline_work_offer(
        &self,
        offer_id: &str,
        conversation_generation: u64,
    ) -> Result<(), CompanionError> {
        let (storage, store) = self.work_offer_action_parts()?;
        let _generation_guard =
            crate::conversation_archive::acquire_conversation_reset_lock(&storage.config_paths()?)?;
        store.decline(offer_id, conversation_generation)?;
        Ok(())
    }

    fn enqueue_runtime_input(&self, input: PendingUserMessage) {
        if let Ok(mut queue) = self.runtime_queue.lock() {
            queue.push_back(input);
        }
    }

    pub(crate) fn take_runtime_input(
        &self,
        input_id: &str,
    ) -> Result<Option<PendingUserMessage>, CompanionError> {
        let mut queue = self.runtime_queue.lock().map_err(|_| {
            PersistenceError::Invalid("runtime user queue が壊れています".to_owned())
        })?;
        Ok(queue
            .iter()
            .position(|input| input.id == input_id)
            .and_then(|position| queue.remove(position)))
    }

    pub(crate) fn extend_user_dispatch(
        &self,
        dispatch_seq: u64,
        input_ids: &[String],
    ) -> Result<(), CompanionError> {
        let Some(storage) = &self.storage else {
            return Err(PersistenceError::Invalid(
                "user dispatch の storage がありません".to_owned(),
            )
            .into());
        };
        storage.extend_user_dispatch(dispatch_seq, input_ids)?;
        Ok(())
    }

    pub(crate) fn register_pending_frame_context(
        &self,
        context: crate::state::PendingFrameContext,
        publication: Option<&crate::persistence::PublicationGate>,
    ) -> Result<(), CompanionError> {
        self.register_pending_frame_contexts(vec![context], publication)
            .map(|_| ())
    }

    pub(crate) fn register_pending_frame_contexts(
        &self,
        contexts: Vec<crate::state::PendingFrameContext>,
        publication: Option<&crate::persistence::PublicationGate>,
    ) -> Result<Vec<String>, CompanionError> {
        let Some(storage) = &self.storage else {
            return Ok(Vec::new());
        };
        Ok(storage.register_pending_frame_contexts_cancellable(contexts, publication)?)
    }

    pub(crate) fn prepare_pending_frame_contexts(
        &self,
        contexts: Vec<crate::state::PendingFrameContext>,
    ) -> Result<Option<PendingFrameContextChange>, CompanionError> {
        let Some(storage) = &self.storage else {
            return Ok(None);
        };
        Ok(storage.prepare_pending_frame_contexts(contexts)?)
    }

    pub(crate) fn remove_pending_frame_contexts(
        &self,
        ids: &[String],
        publication: Option<&crate::persistence::PublicationGate>,
    ) -> Result<(), CompanionError> {
        let Some(storage) = &self.storage else {
            return Ok(());
        };
        storage.remove_pending_frame_contexts(ids, publication)?;
        Ok(())
    }

    pub(crate) fn prepare(
        &self,
        message: String,
        observations: Vec<ObservationRecord>,
        attachment_source: Option<PathBuf>,
    ) -> Result<PendingUserMessage, CompanionError> {
        self.prepare_parts(
            message,
            observations,
            attachment_source,
            None,
            false,
            None,
            false,
        )
    }

    pub(crate) fn prepare_for_runtime(
        &self,
        message: String,
        observations: Vec<ObservationRecord>,
        attachment_source: Option<PathBuf>,
        observation_in_progress: bool,
        tutorial_response_key: Option<String>,
    ) -> Result<PendingUserMessage, CompanionError> {
        self.prepare_parts(
            message,
            observations,
            attachment_source,
            None,
            observation_in_progress,
            tutorial_response_key,
            true,
        )
    }

    pub(crate) fn prepare_text(
        &self,
        message: String,
        observations: Vec<ObservationRecord>,
        attachment_text: String,
    ) -> Result<PendingUserMessage, CompanionError> {
        let attachment = bound_text_attachment(&attachment_text)
            .ok_or_else(|| PersistenceError::Invalid("テキスト添付が空です".into()))?;
        self.prepare_parts(
            message,
            observations,
            None,
            Some(attachment.text),
            false,
            None,
            false,
        )
    }

    pub(crate) fn prepare_text_for_runtime(
        &self,
        message: String,
        observations: Vec<ObservationRecord>,
        attachment_text: String,
        observation_in_progress: bool,
        tutorial_response_key: Option<String>,
    ) -> Result<PendingUserMessage, CompanionError> {
        let attachment = bound_text_attachment(&attachment_text)
            .ok_or_else(|| PersistenceError::Invalid("テキスト添付が空です".into()))?;
        self.prepare_parts(
            message,
            observations,
            None,
            Some(attachment.text),
            observation_in_progress,
            tutorial_response_key,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_parts(
        &self,
        message: String,
        observations: Vec<ObservationRecord>,
        attachment_source: Option<PathBuf>,
        attachment_text: Option<String>,
        observation_in_progress: bool,
        tutorial_response_key: Option<String>,
        persist_runtime_queue: bool,
    ) -> Result<PendingUserMessage, CompanionError> {
        let id = if self.delivery_ownership == DeliveryOwnership::Owner {
            format!("{OWNED_USER_ID_PREFIX}{}", Uuid::new_v4())
        } else {
            Uuid::new_v4().to_string()
        };
        let now = self.clock.now();
        let conversation_generation = self
            .storage
            .as_ref()
            .map(crate::companion_storage::CompanionStorage::conversation_generation)
            .transpose()?
            .unwrap_or(0);
        let created_at = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let attachment_path = match (attachment_source.as_deref(), self.storage.as_ref()) {
            (Some(source), Some(storage)) => {
                Some(storage.persist_attachment(source, &id, &created_at)?)
            }
            (Some(_), None) => {
                return Err(CompanionError::Persistence(PersistenceError::Invalid(
                    "添付画像を保存する storage がありません".to_owned(),
                )))
            }
            (None, _) => None,
        };
        let (observations, pending_frames) = if let Some(storage) = &self.storage {
            let observations = crate::recent_observations::merge_recent_observations(
                observations,
                storage.load_recent_observations(now)?,
            );
            let observation_frame_paths = storage.observation_frame_paths(&observations, now)?;
            let pending_frames =
                if persist_runtime_queue && self.delivery_ownership == DeliveryOwnership::Owner {
                    storage
                        .load_cursor()
                        .map(|cursor| cursor.pending_frame_contexts)?
                } else {
                    Vec::new()
                };
            super::user_prompt::bound_user_screen_context_with_frame_paths(
                observations,
                pending_frames,
                &observation_frame_paths,
            )
        } else {
            (observations, Vec::new())
        };
        let mut input = PendingUserMessage {
            id,
            conversation_generation,
            user_seq: 0,
            interrupted_input_ids: Vec::new(),
            created_at,
            message,
            attachment_path,
            attachment_text,
            observations,
            // 旧cursorのjudge_feedback_targetsは読み取り互換だけを維持し、新規生成しない。
            judge_feedback_targets: Vec::new(),
            pending_frames,
            hearing_context: Vec::new(),
            pending_audio: Vec::new(),
            pending_audio_ids: Vec::new(),
            observation_in_progress,
            prepared_response: None,
            response_commit_started: false,
            attachment_failure: None,
            response_attempts: 0,
            response_terminal: false,
            response_failure: None,
            tutorial_response_key,
            work_offer_id: None,
        };
        if let Some(storage) = &self.storage {
            let appended = storage.append_conversation_once_at(&input.conversation_entry(), now)?;
            if appended {
                storage.record_stagnation_reaction_at(now);
            }
            if self.delivery_ownership == DeliveryOwnership::Owner {
                input = storage.enqueue_user_input(input.clone())?;
            }
            if let Some(store) = &self.work_offer_store {
                if input.tutorial_response_key.is_some() {
                    store.invalidate_current(input.conversation_generation)?;
                }
                if self.delivery_ownership == DeliveryOwnership::Owner {
                    store.reconcile_user_epoch(
                        input.conversation_generation,
                        storage.load_cursor()?.user_epoch,
                    )?;
                } else {
                    store.note_user_input(input.conversation_generation)?;
                }
            }
        } else if persist_runtime_queue {
            self.enqueue_runtime_input(input.clone());
        }
        Ok(input)
    }

    pub(crate) fn cancel(&self, input_id: &str) -> Result<(), CompanionError> {
        if let Some(storage) = &self.storage {
            let commit_started = storage.update_cursor(|cursor| {
                let commit_started = cursor.pending_inputs.iter().any(|input| {
                    matches!(input, PendingInput::UserMessage(message)
                        if message.id == input_id && message.response_commit_started)
                });
                if commit_started {
                    return Ok(true);
                }
                cursor.pending_inputs.retain(|input| input.id() != input_id);
                if !cursor.cancelled_input_ids.iter().any(|id| id == input_id) {
                    cursor.cancelled_input_ids.push(input_id.to_owned());
                }
                if let Some(lease) = cursor.user_dispatch.as_mut() {
                    lease.input_ids.retain(|id| id != input_id);
                    if lease.input_ids.is_empty() {
                        cursor.user_dispatch = None;
                    }
                }
                if let Some(next) = cursor
                    .pending_inputs
                    .iter_mut()
                    .filter_map(|pending| match pending {
                        PendingInput::UserMessage(message)
                            if !message.is_terminal()
                                && message.tutorial_response_key.is_none() =>
                        {
                            Some(message)
                        }
                        _ => None,
                    })
                    .min_by_key(|message| message.user_seq)
                {
                    let conversation = storage.load_all_conversation()?;
                    next.attach_interrupted_inputs(&conversation, &cursor.cancelled_input_ids);
                }
                Ok(false)
            })?;
            if commit_started {
                return Err(CompanionError::Persistence(PersistenceError::Invalid(
                    "応答の保存を開始したため取り消せません".to_owned(),
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn cancel_after_termination(&self, input_id: &str) -> Result<(), CompanionError> {
        if let Some(storage) = &self.storage {
            storage.cancel_user_input_after_termination(input_id)?;
            return Ok(());
        }
        self.cancel(input_id)
    }

    pub(crate) fn pending_messages(&self) -> Result<Vec<PendingUserMessage>, CompanionError> {
        let Some(storage) = &self.storage else {
            return Ok(self
                .runtime_queue
                .lock()
                .map_err(|_| {
                    PersistenceError::Invalid("runtime user queue が壊れています".to_owned())
                })?
                .iter()
                .filter(|message| !message.is_terminal())
                .cloned()
                .collect());
        };
        Ok(storage
            .reconcile_pending_user_inputs(self.clock.now())?
            .pending_inputs
            .into_iter()
            .map(|pending| match pending {
                PendingInput::UserMessage(message) => message,
            })
            .filter(|message| !message.is_terminal())
            .collect())
    }

    pub(crate) fn pending_message(
        &self,
        input_id: &str,
    ) -> Result<Option<PendingUserMessage>, CompanionError> {
        if let Some(input) = self
            .pending_messages()?
            .into_iter()
            .find(|input| input.id == input_id)
        {
            return Ok(Some(input));
        }
        Ok(self
            .runtime_queue
            .lock()
            .map_err(|_| PersistenceError::Invalid("runtime user queue が壊れています".to_owned()))?
            .iter()
            .find(|input| input.id == input_id)
            .cloned())
    }

    pub(crate) fn has_pending_tutorial_response(
        &self,
        response_key: &str,
    ) -> Result<bool, CompanionError> {
        let Some(storage) = &self.storage else {
            return Ok(false);
        };
        Ok(storage
            .reconcile_pending_user_inputs(self.clock.now())?
            .pending_inputs
            .iter()
            .any(|pending| match pending {
                PendingInput::UserMessage(message) => {
                    message.tutorial_response_key.as_deref() == Some(response_key)
                }
            }))
    }

    pub(crate) fn record_attachment_failure(
        &self,
        input_id: &str,
        reason: AttachmentOcrFailureKind,
    ) -> Result<PendingAttachmentFailure, CompanionError> {
        let storage = self.storage.as_ref().ok_or_else(|| {
            PersistenceError::Invalid("添付失敗を保存する storage がありません".to_owned())
        })?;
        storage
            .update_cursor(|cursor| {
                let message = cursor
                    .pending_inputs
                    .iter_mut()
                    .find_map(|pending| match pending {
                        PendingInput::UserMessage(message) if message.id == input_id => {
                            Some(message)
                        }
                        _ => None,
                    })
                    .ok_or_else(|| {
                        PersistenceError::Invalid("添付失敗の入力が cursor にありません".to_owned())
                    })?;
                let attempts = message
                    .attachment_failure
                    .as_ref()
                    .filter(|failure| failure.reason == reason)
                    .map_or(1, |failure| failure.attempts.saturating_add(1));
                let terminal = matches!(
                    reason,
                    AttachmentOcrFailureKind::HelperUnavailable | AttachmentOcrFailureKind::NoText
                ) || (reason == AttachmentOcrFailureKind::Recognition
                    && attempts >= 3);
                let failure = PendingAttachmentFailure {
                    reason,
                    attempts,
                    terminal,
                };
                // この失敗は provider 呼び出し前の添付準備で起きるため、今回の
                // 応答予算予約を戻す。OCR の上限は attachment_failure で別管理する。
                message.response_attempts = message.response_attempts.saturating_sub(1);
                message.attachment_failure = Some(failure.clone());
                if terminal {
                    if let Some(lease) = cursor.user_dispatch.as_mut() {
                        lease.input_ids.retain(|id| id != input_id);
                        if lease.input_ids.is_empty() {
                            cursor.user_dispatch = None;
                        }
                    }
                }
                Ok(failure)
            })
            .map_err(CompanionError::from)
    }

    pub(crate) fn complete_attachment_preparation(
        &self,
        input_ids: &[String],
    ) -> Result<(), CompanionError> {
        let Some(storage) = &self.storage else {
            return Ok(());
        };
        storage
            .update_cursor(|cursor| {
                for input_id in input_ids {
                    let Some(PendingInput::UserMessage(input)) = cursor
                        .pending_inputs
                        .iter_mut()
                        .find(|pending| pending.id() == input_id)
                    else {
                        return Err(PersistenceError::Invalid(
                            "添付準備を完了する入力が cursor にありません".to_owned(),
                        ));
                    };
                    let retrying_attachment = input
                        .attachment_failure
                        .as_ref()
                        .is_some_and(|failure| !failure.terminal);
                    if retrying_attachment {
                        input.attachment_failure = None;
                        super::user_retry::begin_response_attempt(input)?;
                    }
                }
                Ok(())
            })
            .map_err(CompanionError::from)
    }

    pub(crate) fn mid_turn_input(
        &self,
        input: &PendingUserMessage,
        dispatch_seq: u64,
        operation_generation: Option<u64>,
    ) -> Result<super::user::PreparedMidTurnInput, CompanionError> {
        let images = match (&input.attachment_path, &self.storage) {
            (Some(relative), Some(storage)) => {
                vec![storage.resolve_attachment(relative)?.into()]
            }
            (Some(_), None) => {
                return Err(CompanionError::Persistence(PersistenceError::Invalid(
                    "添付画像を読み込む storage がありません".to_owned(),
                )))
            }
            (None, _) => Vec::new(),
        };
        let inputs = match &self.storage {
            Some(storage) if !input.interrupted_input_ids.is_empty() => storage
                .refresh_interrupted_dispatch(
                    std::slice::from_ref(&input.id),
                    Some(dispatch_seq),
                    operation_generation,
                )?
                .ok_or(CompanionError::DispatchSuperseded)?,
            _ => vec![input.clone()],
        };
        let batch = super::user_prompt::UserPromptBatch::new(&inputs, self.storage.as_ref())?;
        let (message, interrupted_input_ids) = if batch.interrupted_ids.is_empty() {
            (
                format_appended_user_message(input, self.locale)?,
                Vec::new(),
            )
        } else {
            super::user_prompt::format_appended_user_messages(
                &batch.inputs,
                &batch.interrupted_ids,
                self.locale,
            )?
        };
        Ok(super::user::PreparedMidTurnInput {
            provider_input: ProviderMidTurnInput {
                source_id: input.id.clone(),
                message,
                images,
            },
            interrupted_input_ids,
        })
    }
}
