use super::user_operation::UserCallCheckpoint;
use super::user_prompt::{
    format_pending_frame_contexts, format_user_messages, keep_latest_observations,
    turn_observations,
};
use super::*;
use crate::companion_storage::{PendingInput, PendingUserMessage, PreparedUserResponse};
use crate::provider::ProviderMidTurnInput;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use tokio::sync::mpsc;
use uuid::Uuid;

const MAX_BATCHED_USER_PROMPT_BYTES: usize = 512 * 1024;

fn candidate_matches_accepted_proposal(
    candidate: &crate::speaker_name_proposals::SpeakerNameProposalCandidate,
    proposal: &crate::speaker_name_proposals::StoredSpeakerNameProposal,
) -> bool {
    crate::speaker_name_proposals::candidate_matches_stored_proposal(candidate, proposal)
}

fn proposal_guidance(
    candidates: &[crate::speaker_name_proposals::SpeakerNameProposalCandidate],
    accepted: &[crate::speaker_name_proposals::StoredSpeakerNameProposal],
    locale: Locale,
) -> Option<String> {
    let unique_candidates = candidates
        .iter()
        .enumerate()
        .filter(|(index, candidate)| {
            !candidates[..*index].iter().any(|earlier| {
                crate::speaker_name_proposals::same_proposal_candidate(earlier, candidate)
            })
        })
        .map(|(_, candidate)| candidate)
        .collect::<Vec<_>>();
    let mut accepted_ids = HashSet::new();
    let mut accepted_count = 0;
    for candidate in &unique_candidates {
        if let Some(proposal) = accepted.iter().find(|proposal| {
            candidate_matches_accepted_proposal(candidate, proposal)
                && !accepted_ids.contains(proposal.id.as_str())
        }) {
            accepted_count += usize::from(accepted_ids.insert(proposal.id.as_str()));
        }
    }
    let candidate_count = unique_candidates.len();
    let rejected_count = candidate_count.saturating_sub(accepted_count);
    let inferred_count = accepted
        .iter()
        .filter(|proposal| {
            proposal.source == crate::speaker_name_proposals::SpeakerNameProposalSource::Inferred
        })
        .count();
    if candidate_count == 0 && accepted_count == 0 && accepted.is_empty() {
        return None;
    }
    if candidate_count == 0 && !accepted.is_empty() {
        return Some(match locale {
            Locale::Ja => "利用者が選んだ名前候補の確認カードを表示します。".to_owned(),
            Locale::En => {
                "I will show a confirmation card for the name candidate you selected.".to_owned()
            }
        });
    }
    Some(match (locale, accepted_count, rejected_count) {
        (Locale::Ja, 0, _) => {
            "話者名を登録する根拠を検証できなかったため、確認カードを作成できません。"
                .to_owned()
        }
        (Locale::Ja, _, 0) if inferred_count > 0 => {
            "根拠を確認できた名前候補の確認カードを表示します。".to_owned()
        }
        (Locale::Ja, _, 0) => "根拠を確認できた話者名の確認カードを表示します。".to_owned(),
        (Locale::Ja, _, _) => {
            "根拠を確認できた候補だけ確認カードを表示します。ほかの候補は根拠を確認できませんでした。"
                .to_owned()
        }
        (Locale::En, 0, _) => {
            "I could not verify the evidence for this speaker-name change, so I cannot show a confirmation card."
                .to_owned()
        }
        (Locale::En, _, 0) if inferred_count > 0 => {
            "I will show a confirmation card for the name candidate whose evidence I verified."
                .to_owned()
        }
        (Locale::En, _, 0) => {
            "I will show a confirmation card for the speaker name whose evidence I verified."
                .to_owned()
        }
        (Locale::En, _, _) => {
            "I will show cards only for proposals whose evidence I verified; I could not verify the other candidates."
                .to_owned()
        }
    })
}

fn append_speaker_name_proposal_guidance(
    response: &mut CompanionResponse,
    candidates: &[crate::speaker_name_proposals::SpeakerNameProposalCandidate],
    accepted: &[crate::speaker_name_proposals::StoredSpeakerNameProposal],
    conflicts: &[crate::speaker_name_proposals::SpeakerNameProposalConflict],
    locale: Locale,
) {
    if !conflicts.is_empty() {
        append_host_guidance(
            response,
            format_speaker_name_conflicts(conflicts, locale),
            locale,
        );
        return;
    }
    let guidance = proposal_guidance(candidates, accepted, locale);
    let Some(guidance) = guidance else {
        return;
    };

    append_host_guidance(response, guidance, locale);
}

fn append_host_guidance(response: &mut CompanionResponse, guidance: String, locale: Locale) {
    let message = response.message.get_or_insert_with(String::new);
    if !message.is_empty() {
        message.push_str(match locale {
            Locale::Ja => "\n",
            Locale::En => " ",
        });
    }
    message.push_str(&guidance);
}

fn format_speaker_name_conflicts(
    conflicts: &[crate::speaker_name_proposals::SpeakerNameProposalConflict],
    locale: Locale,
) -> String {
    conflicts
        .iter()
        .map(|conflict| {
            let options = conflict
                .options
                .iter()
                .map(|option| {
                    let quotes = option
                        .evidence
                        .iter()
                        .map(|evidence| format!("「{}」", evidence.quote))
                        .collect::<Vec<_>>()
                        .join(match locale {
                            Locale::Ja => "、",
                            Locale::En => "; ",
                        });
                    match locale {
                        Locale::Ja => format!("・「{}」: {}", option.name, quotes),
                        Locale::En => format!("- “{}”: {}", option.name, quotes),
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            let question = match (locale, conflict.options.len()) {
                (Locale::Ja, 2) => "どちらを候補として確認しますか？",
                (Locale::Ja, _) => "どの候補を確認しますか？",
                (Locale::En, _) => "Which candidate should I check?",
            };
            match locale {
                Locale::Ja => format!(
                    "同じ話者に複数の名前候補がありました。根拠の引用を示します。\n{}\n{}",
                    options, question
                ),
                Locale::En => format!(
                    "There are conflicting name candidates for one speaker. Here are the supporting quotes:\n{}\n{}",
                    options, question
                ),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tutorial_response_key(inputs: &[PendingUserMessage]) -> Result<Option<String>, CompanionError> {
    let key = inputs
        .iter()
        .find_map(|input| input.tutorial_response_key.clone());
    if inputs
        .iter()
        .all(|input| input.tutorial_response_key == key)
    {
        Ok(key)
    } else {
        Err(PersistenceError::Invalid(
            "異なる tutorial step の入力を同じ turn にまとめられません".to_owned(),
        )
        .into())
    }
}

pub(crate) struct UserOperationResult {
    pub(crate) response: CompanionResponse,
    pub(crate) input_ids: Vec<String>,
    pub(crate) prepared_response: PreparedUserResponse,
    pub(crate) data: crate::prompts::CompanionPromptData,
    pub(crate) observations: Vec<ObservationRecord>,
    pub(crate) source_ids: Vec<String>,
    pub(crate) dispatch_seq: u64,
    pub(crate) call_id: Option<String>,
}

pub(crate) struct PreparedMidTurnInput {
    pub provider_input: ProviderMidTurnInput,
    pub interrupted_input_ids: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct UserMessagePreparer {
    pub(super) locale: Locale,
    pub(super) emotions: super::emotions::CompanionEmotions,
    pub(super) storage: Option<CompanionStorage>,
    pub(super) work_offer_store: Option<crate::work::WorkOfferStore>,
    pub(super) work_executor_available: bool,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) delivery_ownership: DeliveryOwnership,
    pub(super) runtime_queue: Arc<std::sync::Mutex<VecDeque<PendingUserMessage>>>,
    pub(super) hearing_context: Arc<Mutex<crate::hearing_context::HearingContextBuffer>>,
}

impl CompanionAgent {
    pub async fn user_message(
        &mut self,
        message: String,
        recent_observations: Vec<ObservationRecord>,
        cancellation: CancellationToken,
    ) -> Result<CompanionResponse, CompanionError> {
        let input = self.prepare_user_message(message, recent_observations)?;
        let input_id = input.id.clone();
        let response = self.process_user_message(input, cancellation).await?;
        self.finalize_user_response(&input_id)?;
        Ok(response)
    }

    pub fn prepare_user_message(
        &mut self,
        message: String,
        recent_observations: Vec<ObservationRecord>,
    ) -> Result<PendingUserMessage, CompanionError> {
        self.prepare_user_message_with_attachment(message, recent_observations, None)
    }

    pub fn prepare_user_message_with_attachment(
        &mut self,
        message: String,
        recent_observations: Vec<ObservationRecord>,
        attachment_source: Option<PathBuf>,
    ) -> Result<PendingUserMessage, CompanionError> {
        self.initialize_storage()?;
        let input = self.user_message_preparer().prepare(
            message,
            recent_observations,
            attachment_source,
        )?;
        if self.delivery_ownership == DeliveryOwnership::Owner {
            self.pending_user_messages.push_back(input.clone());
        }
        Ok(input)
    }

    pub fn prepare_user_message_with_text_attachment(
        &mut self,
        message: String,
        recent_observations: Vec<ObservationRecord>,
        attachment_text: String,
    ) -> Result<PendingUserMessage, CompanionError> {
        self.initialize_storage()?;
        let input = self.user_message_preparer().prepare_text(
            message,
            recent_observations,
            attachment_text,
        )?;
        if self.delivery_ownership == DeliveryOwnership::Owner {
            self.pending_user_messages.push_back(input.clone());
        }
        Ok(input)
    }

    pub(crate) fn user_message_preparer(&self) -> UserMessagePreparer {
        self.user_message_preparer_with_runtime_queue(self.runtime_user_queue.clone())
    }

    pub(crate) fn user_message_preparer_with_runtime_queue(
        &self,
        runtime_queue: Arc<std::sync::Mutex<VecDeque<PendingUserMessage>>>,
    ) -> UserMessagePreparer {
        UserMessagePreparer {
            locale: self.locale,
            emotions: self.emotions.clone(),
            storage: self.storage.clone(),
            work_offer_store: self.work_offer_store.clone(),
            work_executor_available: self.work_executor.is_some(),
            clock: self.clock.clone(),
            delivery_ownership: self.delivery_ownership,
            runtime_queue,
            hearing_context: self.hearing_context.clone(),
        }
    }

    pub(crate) fn persist_prepared_user_input(
        &mut self,
        mut input: PendingUserMessage,
    ) -> Result<PendingUserMessage, CompanionError> {
        if self.delivery_ownership != DeliveryOwnership::Owner || input.user_seq != 0 {
            return Ok(input);
        }
        let storage = self.storage.clone().ok_or_else(|| {
            PersistenceError::Invalid("user input を保存する storage がありません".to_owned())
        })?;
        let now = self.clock.now();
        if storage.append_conversation_once_at(&input.conversation_entry(), now)? {
            storage.record_stagnation_reaction_at(now);
        }
        input = storage.enqueue_user_input(input)?;
        self.pending_user_messages.push_back(input.clone());
        Ok(input)
    }

    pub(crate) fn cancel_user_message(&mut self, input_id: &str) -> Result<(), CompanionError> {
        self.user_message_preparer().cancel(input_id)?;
        self.pending_user_messages
            .retain(|input| input.id != input_id);
        Ok(())
    }

    pub(crate) fn cancel_user_message_after_termination(
        &mut self,
        input_id: &str,
    ) -> Result<(), CompanionError> {
        self.user_message_preparer()
            .cancel_after_termination(input_id)?;
        self.pending_user_messages
            .retain(|input| input.id != input_id);
        Ok(())
    }

    pub(crate) fn record_attachment_failure(
        &self,
        input_id: &str,
        reason: AttachmentOcrFailureKind,
    ) -> Result<crate::companion_storage::PendingAttachmentFailure, CompanionError> {
        self.user_message_preparer()
            .record_attachment_failure(input_id, reason)
    }

    pub(crate) fn first_terminal_attachment_failure(
        &self,
    ) -> Result<Option<(String, crate::companion_storage::PendingAttachmentFailure)>, CompanionError>
    {
        let Some(storage) = &self.storage else {
            return Ok(None);
        };
        Ok(storage
            .load_cursor()?
            .pending_inputs
            .into_iter()
            .find_map(|pending| match pending {
                PendingInput::UserMessage(message) => message
                    .attachment_failure
                    .filter(|failure| failure.terminal)
                    .map(|failure| (message.id, failure)),
            }))
    }

    pub async fn process_user_message(
        &mut self,
        input: PendingUserMessage,
        cancellation: CancellationToken,
    ) -> Result<CompanionResponse, CompanionError> {
        self.process_user_message_streaming(input, cancellation, None)
            .await
    }

    pub async fn process_user_message_streaming(
        &mut self,
        input: PendingUserMessage,
        cancellation: CancellationToken,
        events: Option<Arc<dyn crate::provider::ProviderEventSink>>,
    ) -> Result<CompanionResponse, CompanionError> {
        let accepted = Arc::new(Mutex::new(HashSet::new()));
        let generation = self
            .user_message_preparer()
            .begin_operation(std::slice::from_ref(&input.id))?;
        let candidate = self
            .process_user_messages_streaming(
                vec![input],
                cancellation,
                events,
                None,
                accepted,
                generation,
            )
            .await?;
        self.commit_user_candidate(&candidate, generation)?;
        if candidate.dispatch_seq == 0 {
            self.finalize_user_responses(&candidate.input_ids)?;
        }
        Ok(candidate.response)
    }

    pub(crate) async fn process_user_messages_streaming(
        &mut self,
        mut inputs: Vec<PendingUserMessage>,
        cancellation: CancellationToken,
        events: Option<Arc<dyn crate::provider::ProviderEventSink>>,
        additional_inputs: Option<mpsc::UnboundedReceiver<ProviderMidTurnInput>>,
        accepted_mid_turn_ids: Arc<Mutex<HashSet<String>>>,
        operation_generation: Option<u64>,
    ) -> Result<UserOperationResult, CompanionError> {
        for input in &inputs {
            self.ensure_user_input_pending(input)?;
        }
        let input_ids = inputs
            .iter()
            .map(|input| input.id.clone())
            .collect::<Vec<_>>();
        let tutorial_response_key = tutorial_response_key(&inputs)?;
        if tutorial_response_key.is_none() {
            self.latest_user_activity_at = inputs
                .iter()
                .filter_map(|input| chrono::DateTime::parse_from_rfc3339(&input.created_at).ok())
                .map(|created_at| created_at.with_timezone(&chrono::Utc))
                .chain(self.latest_user_activity_at)
                .max();
        }
        if let Some(prepared) = common_prepared_response(&inputs)? {
            let mut prepared = prepared;
            if tutorial_response_key.is_some() {
                prepared.message_kind = crate::state::ConversationMessageKind::Tutorial;
            }
            return Ok(UserOperationResult {
                response: prepared_response(&prepared),
                input_ids,
                prepared_response: prepared,
                data: crate::prompts::CompanionPromptData::default(),
                observations: Vec::new(),
                source_ids: Vec::new(),
                dispatch_seq: self
                    .active_user_dispatch
                    .as_ref()
                    .map_or(0, |lease| lease.dispatch_seq),
                call_id: None,
            });
        }
        self.refresh_runtime_observation_context(&mut inputs)?;
        if let Some(logger) = &self.logger {
            let observations = turn_observations(&inputs);
            let frames = super::user_prompt::turn_pending_frames(&inputs);
            logger.write("INFO", &format!(
                "利用者応答の文脈を再収集: observation-ids={} frame-ids={} audio-count={} ocr-count={}",
                observations.iter().map(ObservationRecord::id).collect::<Vec<_>>().join(","),
                frames.iter().map(|frame| frame.id.as_str()).collect::<Vec<_>>().join(","),
                observations.iter().filter(|observation| observation.is_audio()).count(),
                frames.iter().filter(|frame| frame.ocr_text.is_some()).count(),
            ))?;
        }
        let observations = turn_observations(&inputs);
        let observation_frame_paths = self.observation_frame_paths(&observations)?;
        let batch = super::user_prompt::UserPromptBatch::new(&inputs, self.storage.as_ref())?;
        let mut data = self.user_prompt_data(
            &batch.inputs,
            &batch.interrupted_ids,
            observation_frame_paths,
        )?;
        let image_paths =
            self.bounded_provider_image_paths(self.user_image_paths(&inputs)?, Vec::new());
        let retrying_attachment = inputs.iter().any(|input| {
            input
                .attachment_failure
                .as_ref()
                .is_some_and(|failure| !failure.terminal)
        });
        let (image_paths, attachment_ocr_text) = self
            .prepare_image_attachments(image_paths, cancellation.child_token(), false)
            .await?;
        if retrying_attachment {
            self.user_message_preparer()
                .complete_attachment_preparation(&input_ids)?;
        }
        data.attachment_ocr_text = attachment_ocr_text;
        let checkpoint = UserCallCheckpoint::capture(self);
        let emotions = self
            .emotions
            .configure(self.storage.as_ref(), self.config.emotions_enabled)?;
        data.companion_emotions = self.config.emotions_enabled.then_some(emotions.state);
        let mut outcome = match self
            .call(
                CompanionTurn {
                    data,
                    user: true,
                    observations,
                    image_paths,
                    events: events.clone(),
                    requested_source_ids: input_ids.clone(),
                    user_operation_generation: operation_generation,
                    user_prompt_batch: (!batch.interrupted_ids.is_empty()).then_some(batch),
                    additional_inputs,
                    accepted_mid_turn_ids: Some(accepted_mid_turn_ids.clone()),
                    tutorial_response_key: tutorial_response_key.clone(),
                },
                cancellation.clone(),
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                if matches!(error, CompanionError::DispatchSuperseded) {
                    checkpoint.restore(self);
                    self.user_message_preparer()
                        .release_undispatched_attempts(&inputs)?;
                } else if cancellation.is_cancelled() {
                    checkpoint.restore_after_cancellation(self);
                }
                return Err(error);
            }
        };
        if cancellation.is_cancelled() {
            checkpoint.restore_after_cancellation(self);
            return Err(CompanionError::Cancelled);
        }
        let input_ids = self.complete_turn_input_ids(input_ids, &accepted_mid_turn_ids)?;
        if cancellation.is_cancelled() {
            checkpoint.restore_after_cancellation(self);
            return Err(CompanionError::Cancelled);
        }
        if let (Some(expected), Some(storage)) = (operation_generation, self.storage.as_ref()) {
            if storage.load_cursor()?.user_operation_generation != expected {
                checkpoint.restore_after_cancellation(self);
                return Err(CompanionError::Cancelled);
            }
        }
        if outcome.response.work_request.is_some() {
            if tutorial_response_key.is_some() {
                return Err(CompanionError::Output);
            }
            let mut work_inputs = inputs.clone();
            if input_ids.len() != work_inputs.len() {
                let storage = self.storage.as_ref().ok_or(CompanionError::Output)?;
                for pending in storage
                    .reconcile_pending_user_inputs(self.clock.now())?
                    .pending_inputs
                {
                    let PendingInput::UserMessage(input) = pending;
                    if input_ids.contains(&input.id)
                        && !work_inputs.iter().any(|known| known.id == input.id)
                    {
                        work_inputs.push(input);
                    }
                }
                if work_inputs.len() != input_ids.len() {
                    return Err(CompanionError::Output);
                }
            }
            self.complete_chat_work(
                &mut outcome,
                &work_inputs,
                &input_ids,
                events,
                cancellation.clone(),
            )
            .await?;
        }
        let proposal_candidates = std::mem::take(&mut outcome.response.speaker_name_proposals);
        let mut guidance_candidates = proposal_candidates.clone();
        let mut accepted_proposals = Vec::new();
        let mut proposal_conflicts = Vec::new();
        if outcome.response.work_request.is_none() {
            if let (Some(storage), Some(resolver)) = (
                self.storage.as_ref(),
                outcome.data.speaker_id_resolver.as_ref(),
            ) {
                let paths = storage.config_paths()?;
                let aliases = crate::observer::load_speaker_aliases(&paths).map_err(|error| {
                    PersistenceError::Invalid(format!(
                        "話者名提案の話者台帳を確認できません: {error}"
                    ))
                })?;
                if !aliases.registry_id.is_empty() {
                    let mut source_messages = inputs
                        .iter()
                        .map(|input| (input.id.clone(), input.message.clone()))
                        .collect::<Vec<_>>();
                    for pending in storage
                        .reconcile_pending_user_inputs(self.clock.now())?
                        .pending_inputs
                    {
                        let PendingInput::UserMessage(input) = pending;
                        if input_ids.contains(&input.id)
                            && !source_messages.iter().any(|(id, _)| id == &input.id)
                        {
                            source_messages.push((input.id, input.message));
                        }
                    }
                    accepted_proposals =
                        crate::speaker_name_proposals::resolve_pending_speaker_name_conflict(
                            &paths,
                            &source_messages,
                            &aliases.registry_id,
                            self.clock.now(),
                        )?;
                    let resolved_speakers = accepted_proposals
                        .iter()
                        .map(|proposal| proposal.speaker_id.as_str())
                        .collect::<HashSet<_>>();
                    let unresolved_candidates = proposal_candidates
                        .iter()
                        .filter(|candidate| {
                            !resolved_speakers.contains(candidate.speaker_id.as_str())
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    guidance_candidates = unresolved_candidates.clone();
                    if !unresolved_candidates.is_empty() {
                        let acceptance =
                            crate::speaker_name_proposals::accept_speaker_name_proposals_with_conflicts(
                                &paths,
                                &unresolved_candidates,
                                crate::speaker_name_proposals::SpeakerNameProposalAcceptanceContext {
                                    user_messages: &source_messages,
                                    audio_log_index: outcome.data.audio_log_index.as_ref(),
                                    current_observation: outcome.data.last_observation.as_ref(),
                                    resolver,
                                    active_registry_id: &aliases.registry_id,
                                },
                                self.clock.now(),
                            )?;
                        accepted_proposals.extend(acceptance.proposals);
                        proposal_conflicts = acceptance.conflicts;
                    }
                }
            }
        }
        append_speaker_name_proposal_guidance(
            &mut outcome.response,
            &guidance_candidates,
            &accepted_proposals,
            &proposal_conflicts,
            self.locale,
        );
        let prepared = PreparedUserResponse {
            audio_ids: Vec::new(),
            emotion_epoch: emotions.epoch,
            emotion_delta: outcome
                .response
                .emotion_delta
                .filter(|_| self.config.emotions_enabled),
            id: Uuid::new_v4().to_string(),
            created_at: self
                .clock
                .now()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            message: require_user_message(&outcome.response)?,
            message_kind: if tutorial_response_key.is_some() {
                crate::state::ConversationMessageKind::Tutorial
            } else {
                crate::state::ConversationMessageKind::Chat
            },
            session_summary: self.pending_session_summary.clone(),
        };
        Ok(UserOperationResult {
            response: outcome.response,
            input_ids,
            prepared_response: prepared,
            data: outcome.data,
            observations: outcome.observations,
            source_ids: outcome.source_ids,
            dispatch_seq: self
                .active_user_dispatch
                .as_ref()
                .map_or(0, |lease| lease.dispatch_seq),
            call_id: outcome.call_id,
        })
    }

    pub(crate) fn next_pending_user_messages(
        &mut self,
        append: bool,
    ) -> Result<Vec<PendingUserMessage>, CompanionError> {
        if self.delivery_ownership != DeliveryOwnership::Owner {
            return Ok(Vec::new());
        }
        let Some(storage) = self.storage.clone() else {
            return Ok(Vec::new());
        };
        let cursor = storage.reconcile_pending_user_inputs(self.clock.now())?;
        self.pending_user_messages = cursor
            .pending_inputs
            .into_iter()
            .map(|pending| match pending {
                PendingInput::UserMessage(message) => message,
            })
            .collect();
        let (lease, mut inputs) = storage.lease_user_inputs(1)?;
        self.active_user_dispatch = (lease.dispatch_seq != 0).then_some(lease);
        if append
            && inputs
                .first()
                .is_some_and(|input| input.prepared_response.is_none())
        {
            let eligible = self
                .pending_user_messages
                .iter()
                .filter(|input| {
                    !input.is_terminal()
                        && input.prepared_response.is_none()
                        && !inputs.iter().any(|selected| selected.id == input.id)
                })
                .cloned()
                .collect::<Vec<_>>();
            for candidate in eligible {
                let mut proposed = inputs.clone();
                proposed.push(candidate.clone());
                if !self.user_turn_fits_bridge(&proposed)? {
                    break;
                }
                let Some(lease) = self.active_user_dispatch.as_ref() else {
                    break;
                };
                storage.extend_user_dispatch(
                    lease.dispatch_seq,
                    std::slice::from_ref(&candidate.id),
                )?;
                inputs.push(candidate);
            }
        }
        let existing_ids = storage
            .load_conversation()?
            .into_iter()
            .map(|entry| entry.id)
            .collect::<HashSet<_>>();
        let now = self.clock.now();
        for input in &inputs {
            if !existing_ids.contains(&input.id) {
                let entry = input.conversation_entry();
                storage.append_conversation_once_at_without_pruning(&entry, now)?;
                self.remember_conversation_entry(entry);
            }
        }
        Ok(inputs)
    }

    fn user_turn_fits_bridge(&self, inputs: &[PendingUserMessage]) -> Result<bool, CompanionError> {
        let mut inputs = inputs.to_vec();
        self.refresh_runtime_observation_context(&mut inputs)?;
        let observations = turn_observations(&inputs);
        let observation_frame_paths = self.observation_frame_paths(&observations)?;
        let batch = super::user_prompt::UserPromptBatch::new(&inputs, self.storage.as_ref())?;
        let mut data = self.user_prompt_data(
            &batch.inputs,
            &batch.interrupted_ids,
            observation_frame_paths,
        )?;
        let mut source_ids = inputs
            .iter()
            .map(|input| input.id.clone())
            .collect::<Vec<_>>();
        source_ids.extend(batch.interrupted_ids.iter().cloned());
        self.apply_memory_context(&mut data, &observations, &source_ids)?;
        self.apply_session_context(&mut data, true, &source_ids, Some(&batch), None)?;
        let prompt = build_companion_prompt(&data);
        if prompt.len() > MAX_BATCHED_USER_PROMPT_BYTES {
            return Ok(false);
        }
        let images = self.bounded_provider_image_paths(self.user_image_paths(&inputs)?, Vec::new());
        let session = self
            .session
            .clone()
            .map_or(SessionRequest::New, SessionRequest::Resume);
        let tutorial_response_key = tutorial_response_key(&inputs)?;
        let mut call = self.provider_call(
            &prompt,
            true,
            &images,
            session,
            tutorial_response_key.as_deref(),
        );
        call.allowed_transcript_paths = crate::prompts::companion_transcript_read_allowlist(&data);
        Ok(crate::provider::bridge_send_request_fits(&call))
    }

    pub(super) fn user_prompt_data(
        &self,
        inputs: &[PendingUserMessage],
        interrupted_ids: &[String],
        observation_frame_paths: HashMap<String, Vec<PathBuf>>,
    ) -> Result<CompanionPromptData, CompanionError> {
        let input = inputs.first().ok_or_else(|| {
            CompanionError::Persistence(PersistenceError::Invalid("user input が空です".to_owned()))
        })?;
        let input_ids = inputs
            .iter()
            .map(|input| input.id.as_str())
            .collect::<Vec<_>>();
        let observations = turn_observations(inputs);
        let observation_values = observation_values(&observations)?;
        let (audio_log_index, speaker_name_context, speaker_id_resolver) =
            match self.storage.as_ref() {
                Some(storage) => {
                    let context = storage.audio_log_context(&observation_values)?;
                    (
                        Some(context.index),
                        Some(context.speaker_names),
                        Some(context.speaker_id_resolver),
                    )
                }
                None => (None, None, None),
            };
        let user_message = format_user_messages(inputs, interrupted_ids, self.locale)?;
        let pending_speaker_name_conflict_selection = match (
            self.storage.as_ref(),
            speaker_id_resolver.as_ref(),
        ) {
            (Some(storage), Some(resolver)) => {
                let paths = storage.config_paths()?;
                crate::speaker_name_proposals::pending_speaker_name_conflict_selection_may_be_in_progress(
                    &paths,
                    &user_message,
                    resolver.active_registry_id(),
                )?
            }
            _ => false,
        };
        Ok(CompanionPromptData {
            companion_emotions: None,
            companion_name: self.display_name.clone(),
            observations: observation_values,
            observation_frame_paths,
            observation_log_directory: self.observation_log_directory()?,
            audio_log_index,
            speaker_name_context,
            speaker_id_resolver,
            pending_speaker_name_conflict_selection,
            omitted_observations: Some(Vec::new()),
            compact_observations: true,
            omitted_summary: None,
            omitted_ids: Vec::new(),
            last_observation: observations.last().map(observation_value).transpose()?,
            elapsed_ms: None,
            stuck_after_ms: Some(self.config.stuck_after_ms),
            repeated_error_count: 0,
            previous_summary: self.previous_summary.clone(),
            recent_conversation_jsonl: None,
            recent_proactive_utterances: Vec::new(),
            user_message: Some(user_message),
            user_message_id: Some(if input_ids.len() == 1 {
                input.id.clone()
            } else {
                serde_json::to_string(&input_ids)?
            }),
            user_attachment: inputs.iter().any(|input| {
                input.attachment_path.is_some() && !interrupted_ids.contains(&input.id)
            }),
            attachment_ocr_text: None,
            pending_frame_context: format_pending_frame_contexts(inputs),
            memory_block: None,
            context_notice: inputs
                .iter()
                .any(|input| input.observation_in_progress)
                .then(|| "直前の画面はいま確認中".to_owned()),
        })
    }

    fn refresh_runtime_observation_context(
        &self,
        inputs: &mut [PendingUserMessage],
    ) -> Result<(), CompanionError> {
        if self.delivery_ownership != DeliveryOwnership::Owner {
            return Ok(());
        }
        let Some(storage) = self.storage.as_ref() else {
            return Ok(());
        };
        let now = self.clock.now();
        let supplied = inputs
            .iter()
            .flat_map(|input| input.observations.iter().cloned())
            .collect();
        let cursor = storage.load_cursor()?;
        let observations = crate::recent_observations::merge_recent_observations(
            crate::recent_observations::merge_recent_observations(
                supplied,
                storage.load_recent_observations(now)?,
            ),
            cursor
                .pending
                .iter()
                .map(|pending| pending.observation.clone())
                .collect(),
        );
        let since = cursor.watch_context_since;
        let observations = keep_latest_observations(
            observations
                .into_iter()
                .filter(|observation| {
                    crate::recent_observations::observation_is_current(observation, since)
                })
                .collect(),
            self.config.wake_coalesce_max,
        );
        let observation_in_progress = inputs.iter().any(|input| input.observation_in_progress);
        let supplied_frames = inputs
            .iter()
            .flat_map(|input| input.pending_frames.iter().cloned())
            .chain(cursor.pending_frame_contexts)
            .filter(|context| crate::recent_observations::frame_context_is_current(context, since))
            .collect::<Vec<_>>();
        let observation_frame_paths = storage.observation_frame_paths(&observations, now)?;
        let (observations, pending_frames) =
            super::user_prompt::bound_user_screen_context_with_frame_paths(
                observations,
                supplied_frames,
                &observation_frame_paths,
            );
        for input in inputs.iter_mut() {
            input.observations.clear();
            input.pending_frames.clear();
            input.observation_in_progress = observation_in_progress;
        }
        if let Some(input) = inputs.first_mut() {
            input.observations = observations;
            input.pending_frames = pending_frames;
        }
        storage.update_cursor(|cursor| {
            for input in inputs.iter() {
                if let Some(crate::companion_storage::PendingInput::UserMessage(pending)) = cursor
                    .pending_inputs
                    .iter_mut()
                    .find(|pending| pending.id() == input.id)
                {
                    pending.observations = input.observations.clone();
                    pending.pending_frames = input.pending_frames.clone();
                    pending.observation_in_progress = observation_in_progress;
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    pub(super) fn user_image_paths(
        &self,
        inputs: &[PendingUserMessage],
    ) -> Result<Vec<PathBuf>, CompanionError> {
        inputs
            .iter()
            .filter_map(|input| input.attachment_path.as_ref())
            .map(|relative| {
                let storage = self.storage.as_ref().ok_or_else(|| {
                    CompanionError::Persistence(PersistenceError::Invalid(
                        "添付画像を読み込む storage がありません".to_owned(),
                    ))
                })?;
                storage
                    .resolve_attachment(relative)
                    .map_err(CompanionError::from)
            })
            .collect()
    }

    pub(crate) fn commit_user_candidate(
        &mut self,
        candidate: &UserOperationResult,
        operation_generation: Option<u64>,
    ) -> Result<Vec<String>, CompanionError> {
        let turn_id = candidate.prepared_response.id.clone();
        let reservation = self
            .storage
            .as_ref()
            .filter(|_| candidate.dispatch_seq != 0)
            .map(|storage| {
                storage.reserve_user_commit(
                    candidate.dispatch_seq,
                    &candidate.input_ids,
                    operation_generation,
                    &turn_id,
                )
            })
            .transpose()?;
        if reservation == Some(false) {
            return Err(CompanionError::Cancelled);
        }
        if reservation == Some(true) {
            let storage = self.storage.as_ref().expect("reserved user commit storage");
            if let Err(error) = storage.mark_turn_commit_persisting(&turn_id, None) {
                storage.prepare_turn_commit_recovery()?;
                return Err(error.into());
            }
        }
        let result = self.commit_user_candidate_inner(candidate, operation_generation, &turn_id);
        if result.is_ok() && reservation == Some(true) {
            let storage = self.storage.as_ref().expect("reserved user commit storage");
            storage.finalize_user_turn_commit(
                &turn_id,
                candidate.dispatch_seq,
                &candidate.input_ids,
            )?;
        }
        result
    }

    fn commit_user_candidate_inner(
        &mut self,
        candidate: &UserOperationResult,
        operation_generation: Option<u64>,
        turn_id: &str,
    ) -> Result<Vec<String>, CompanionError> {
        self.prepare_user_response(
            &candidate.input_ids,
            &candidate.prepared_response,
            operation_generation,
        )?;
        self.commit_session_summary(candidate.prepared_response.session_summary.clone())?;
        self.commit_call_side_effects(
            &candidate.response,
            &candidate.data,
            &candidate.source_ids,
            &candidate.observations,
        );
        self.commit_user_response(&candidate.input_ids, &candidate.prepared_response)?;
        self.consume_user_audio_context(&candidate.prepared_response.audio_ids)?;
        let consumed = self.consume_user_observation_context(&candidate.input_ids, turn_id)?;
        Ok(consumed)
    }

    pub(super) fn consume_user_audio_context(&self, ids: &[String]) -> Result<(), CompanionError> {
        if ids.is_empty() {
            return Ok(());
        }
        let Some(storage) = &self.storage else {
            return Ok(());
        };
        storage.consume_audio_ids(ids)?;
        let mut buffer = self
            .hearing_context
            .lock()
            .map_err(|_| PersistenceError::Invalid("音声文脈のロックが壊れています".to_owned()))?;
        for id in ids {
            buffer.acknowledge_saved_audio(id);
        }
        Ok(())
    }

    pub(super) fn consume_user_observation_context(
        &mut self,
        input_ids: &[String],
        turn_id: &str,
    ) -> Result<Vec<String>, CompanionError> {
        let Some(storage) = &self.storage else {
            return Ok(Vec::new());
        };
        let consumed = storage.consume_user_observation_context(input_ids, turn_id)?;
        self.completed_observation_ids
            .extend(consumed.iter().cloned());
        self.pending_observations
            .retain(|observation| !consumed.iter().any(|id| id == observation.id()));
        Ok(consumed)
    }

    fn complete_turn_input_ids(
        &self,
        mut input_ids: Vec<String>,
        accepted_mid_turn_ids: &Arc<Mutex<HashSet<String>>>,
    ) -> Result<Vec<String>, CompanionError> {
        let accepted = accepted_mid_turn_ids
            .lock()
            .map(|ids| ids.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        if accepted.is_empty() {
            return Ok(input_ids);
        }
        let Some(storage) = &self.storage else {
            return Err(CompanionError::Persistence(PersistenceError::Invalid(
                "言い足しを復元する storage がありません".to_owned(),
            )));
        };
        for pending in storage
            .reconcile_pending_user_inputs(self.clock.now())?
            .pending_inputs
        {
            let PendingInput::UserMessage(input) = pending;
            if accepted.contains(&input.id) && !input_ids.contains(&input.id) {
                input_ids.push(input.id);
            }
        }
        if accepted.iter().any(|id| !input_ids.contains(id)) {
            return Err(CompanionError::Persistence(PersistenceError::Invalid(
                "言い足しが cursor にありません".to_owned(),
            )));
        }
        Ok(input_ids)
    }

    fn prepare_user_response(
        &mut self,
        input_ids: &[String],
        response: &PreparedUserResponse,
        operation_generation: Option<u64>,
    ) -> Result<(), CompanionError> {
        if self.delivery_ownership == DeliveryOwnership::Owner {
            if let Some(storage) = &self.storage {
                let cancelled = storage.update_cursor(|cursor| {
                    if operation_generation
                        .is_some_and(|generation| cursor.user_operation_generation != generation)
                    {
                        return Ok(true);
                    }
                    if input_ids
                        .iter()
                        .any(|input_id| cursor.cancelled_input_ids.iter().any(|id| id == input_id))
                    {
                        return Ok(true);
                    }
                    for input_id in input_ids {
                        let Some(PendingInput::UserMessage(input)) = cursor
                            .pending_inputs
                            .iter()
                            .find(|input| input.id() == input_id)
                        else {
                            return Err(PersistenceError::Invalid(
                                "user input が cursor にありません".to_owned(),
                            ));
                        };
                        if input
                            .prepared_response
                            .as_ref()
                            .is_some_and(|existing| existing != response)
                        {
                            return Err(PersistenceError::Invalid(
                                "user input の prepared response が一致しません".to_owned(),
                            ));
                        }
                    }
                    for input in &mut cursor.pending_inputs {
                        if input_ids.iter().any(|id| input.id() == id) {
                            let PendingInput::UserMessage(input) = input;
                            input.prepared_response = Some(response.clone());
                        }
                    }
                    Ok(false)
                })?;
                if cancelled {
                    return Err(CompanionError::Cancelled);
                }
            }
            for input in self
                .pending_user_messages
                .iter_mut()
                .filter(|input| input_ids.contains(&input.id))
            {
                input.prepared_response = Some(response.clone());
            }
        }
        Ok(())
    }

    pub(super) fn commit_user_response(
        &mut self,
        input_ids: &[String],
        response: &PreparedUserResponse,
    ) -> Result<(), CompanionError> {
        if self.delivery_ownership == DeliveryOwnership::Owner {
            if let Some(storage) = &self.storage {
                let cancelled = self.emotions.update_cursor(storage, |cursor| {
                    let mut already_started = false;
                    if input_ids
                        .iter()
                        .any(|input_id| cursor.cancelled_input_ids.iter().any(|id| id == input_id))
                    {
                        return Ok(true);
                    }
                    for input_id in input_ids {
                        let Some(PendingInput::UserMessage(input)) = cursor
                            .pending_inputs
                            .iter()
                            .find(|input| input.id() == input_id)
                        else {
                            return Err(PersistenceError::Invalid(
                                "user input が cursor にありません".to_owned(),
                            ));
                        };
                        if input.prepared_response.as_ref() != Some(response) {
                            return Err(PersistenceError::Invalid(
                                "user input の prepared response が一致しません".to_owned(),
                            ));
                        }
                        already_started |= input.response_commit_started;
                    }
                    if self.config.emotions_enabled
                        && cursor.emotion_updates_enabled
                        && !already_started
                        && cursor.emotion_epoch == response.emotion_epoch
                    {
                        if let Some(delta) = response.emotion_delta {
                            cursor.companion_emotions = cursor.companion_emotions.apply(delta);
                        }
                    }
                    for input in &mut cursor.pending_inputs {
                        if input_ids.iter().any(|id| input.id() == id) {
                            let PendingInput::UserMessage(input) = input;
                            input.response_commit_started = true;
                        }
                    }
                    Ok(false)
                })?;
                if cancelled {
                    return Err(CompanionError::Cancelled);
                }
            }
        }
        let already_committed = self
            .conversation
            .iter()
            .any(|entry| entry.id == response.id);
        self.append_conversation_once(response.conversation_entry(input_ids))?;
        if self.storage.is_none() && !already_committed {
            self.emotions
                .apply_volatile(response.emotion_epoch, response.emotion_delta);
        }
        if self.delivery_ownership == DeliveryOwnership::Owner {
            self.publish_user_response(input_ids, response)?;
        }
        Ok(())
    }

    pub(crate) fn finalize_user_response(&mut self, input_id: &str) -> Result<(), CompanionError> {
        self.finalize_user_responses(&[input_id.to_owned()])
    }

    pub(crate) fn finalize_user_responses(
        &mut self,
        input_ids: &[String],
    ) -> Result<(), CompanionError> {
        if self.delivery_ownership == DeliveryOwnership::Owner {
            if let Some(storage) = &self.storage {
                let cursor = storage.load_cursor()?;
                if cursor
                    .pending_inputs
                    .iter()
                    .any(|input| input_ids.iter().any(|id| input.id() == id))
                {
                    storage.update_cursor(|cursor| {
                        cursor
                            .pending_inputs
                            .retain(|input| !input_ids.iter().any(|id| input.id() == id));
                        Ok(())
                    })?;
                }
            }
            self.normalize_pending_user_messages(input_ids)?;
        }
        Ok(())
    }

    pub(crate) fn normalize_pending_user_messages(
        &mut self,
        input_ids: &[String],
    ) -> Result<(), CompanionError> {
        if let Some(storage) = &self.storage {
            self.pending_user_messages = storage
                .reconcile_pending_user_inputs(self.clock.now())?
                .pending_inputs
                .into_iter()
                .map(|pending| match pending {
                    PendingInput::UserMessage(input) => input,
                })
                .collect();
        } else {
            self.pending_user_messages
                .retain(|input| !input_ids.contains(&input.id));
        }
        Ok(())
    }

    fn ensure_user_input_pending(&self, input: &PendingUserMessage) -> Result<(), CompanionError> {
        if self.delivery_ownership != DeliveryOwnership::Owner {
            return Ok(());
        }
        let Some(storage) = &self.storage else {
            return Ok(());
        };
        let cursor = storage.load_cursor()?;
        if cursor.cancelled_input_ids.iter().any(|id| id == &input.id) {
            return Err(CompanionError::Cancelled);
        }
        if !cursor
            .pending_inputs
            .iter()
            .any(|pending| pending.id() == input.id)
        {
            return Err(CompanionError::Persistence(PersistenceError::Invalid(
                "user input が cursor にありません".to_owned(),
            )));
        }
        Ok(())
    }

    fn publish_user_response(
        &self,
        input_ids: &[String],
        response: &PreparedUserResponse,
    ) -> Result<(), CompanionError> {
        let payload = serde_json::to_value(crate::notification::RemarkEnvelope {
            conversation_generation: self
                .storage
                .as_ref()
                .map(CompanionStorage::conversation_generation)
                .transpose()?
                .unwrap_or(0),
            entry_id: response.id.clone(),
            message: response.message.clone(),
            message_kind: "chat".to_owned(),
            notification_priority: "none".to_owned(),
            caused_by: input_ids.last().cloned(),
            caused_by_ids: input_ids.to_vec(),
        })?;
        for mailbox in &self.outgoing_mailboxes {
            mailbox.publish_with_identity(
                "remark".to_owned(),
                response.id.clone(),
                response.created_at.clone(),
                payload.clone(),
            )?;
        }
        Ok(())
    }
}

pub(super) fn common_prepared_response(
    inputs: &[PendingUserMessage],
) -> Result<Option<PreparedUserResponse>, CompanionError> {
    let prepared = inputs
        .iter()
        .find_map(|input| input.prepared_response.clone());
    if let Some(expected) = &prepared {
        if inputs
            .iter()
            .any(|input| input.prepared_response.as_ref() != Some(expected))
        {
            return Err(CompanionError::Persistence(PersistenceError::Invalid(
                "まとめ送りの prepared response が一致しません".to_owned(),
            )));
        }
    }
    Ok(prepared)
}

fn prepared_response(response: &PreparedUserResponse) -> CompanionResponse {
    CompanionResponse {
        work_request: None,
        work_offer: None,
        emotion_delta: response.emotion_delta,
        emit: true,
        message: Some(response.message.clone()),
        message_kind: response.message_kind.as_wire().to_owned(),
        notification_priority: "none".to_owned(),
        thought: None,
        fact_candidates: Vec::new(),
        fact_updates: Vec::new(),
        speaker_name_proposals: Vec::new(),
    }
}
