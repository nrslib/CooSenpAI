pub use crate::companion_cursor::{
    ActiveTurnCommit, CursorSnapshot, JudgeFeedbackTarget, ObservationAttempt,
    ObservationConsumption, PendingAttachmentFailure, PendingDelivery, PendingInput,
    PendingObservation, PendingUserMessage, PreparedUserResponse, TurnCommitKind, TurnCommitPhase,
    TurnCommitRecoveryAttempt, UserDispatchLease, MAX_USER_RESPONSE_ATTEMPTS,
};
use crate::config::ConfigPaths;
use crate::frame_buffer::FrameBuffer;
use crate::logging::FileLogger;
use crate::mailbox::{Mailbox, MailboxDeletionReceipt, MailboxError};
use crate::outbox::{DurableOutbox, OutboxDeletionReceipt, OutboxError};
use crate::persistence::{
    atomic_write_json, DirectoryLocks, FileSnapshot, PersistenceError, SiblingLock, StagedFile,
};
use crate::ports::RuntimeLogger;
use crate::provider::ProviderSession;
use crate::state::{
    parse_observation, ConversationEntry, ConversationMessageKind, ObservationRecord,
    PendingFrameContext, DEFAULT_OBSERVATION_LIMITS,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub(crate) const MAX_CURSOR_IDS: usize = 500;
const MAX_CONVERSATION_ENTRIES: usize = 200;
const CURSOR_SCHEMA_VERSION: u64 = 2;
pub(super) const OVERSIZED_DELIVERY_REASON: &str = "pending-delivery-payload-too-large";

#[derive(Debug, Error)]
pub(crate) enum CompanionStorageDeletionError {
    #[error("companion storage の永続化に失敗しました: {0}")]
    Persistence(#[from] PersistenceError),
    #[error("companion storage mailbox に失敗しました: {0}")]
    Mailbox(#[from] MailboxError),
    #[error("companion storage outbox に失敗しました: {0}")]
    Outbox(#[from] OutboxError),
}

#[path = "companion_storage_quarantine.rs"]
mod quarantine;
use quarantine::delivery_quarantine_record;
#[path = "companion_storage_attachments.rs"]
mod attachments;
#[path = "companion_storage_audio.rs"]
mod audio_migration;
#[path = "companion_transcript_index.rs"]
mod transcript_index;
#[path = "companion_storage_usage.rs"]
mod usage_recovery;

fn log_provider_retention(
    log_path: &Path,
    report: &crate::provider_storage::ProviderRetentionReport,
) {
    let providers = report.by_provider();
    if providers.iter().all(|(_, stats)| stats.deleted_files == 0) {
        return;
    }
    let Ok(logger) = FileLogger::new(log_path.to_owned()) else {
        return;
    };
    for (provider, stats) in providers {
        if stats.deleted_files == 0 {
            continue;
        }
        let _ = logger.write(
            "INFO",
            &format!(
                "provider 内部記録を削除しました: provider={provider} files={} bytes={}",
                stats.deleted_files, stats.deleted_bytes
            ),
        );
    }
}

#[derive(Debug, Clone)]
pub struct CompanionStorage {
    pub state_directory: PathBuf,
    pub observation_directory: PathBuf,
    transcript_directory: PathBuf,
    pub mailbox_directory: PathBuf,
    pub outbox_directory: PathBuf,
    pub usage_path: PathBuf,
    pub watch_stagnation_path: PathBuf,
    pub cursor_path: PathBuf,
    pub pending_quarantine_path: PathBuf,
    pub pending_delivery_quarantine_path: PathBuf,
    pub turn_commit_quarantine_path: PathBuf,
    pub log_path: PathBuf,
    pub conversation_directory: PathBuf,
    pub archive_directory: PathBuf,
    pub provider_directory: PathBuf,
    pub attachments_directory: PathBuf,
    frame_buffer: FrameBuffer,
    pub retention_days: u64,
    pinned_conversation_generation: Option<u64>,
}

pub(crate) struct CompanionStorageDeletionReceipt {
    cursor_snapshot: FileSnapshot,
    mailbox_receipts: Vec<MailboxDeletionReceipt>,
    outbox_receipt: Option<OutboxDeletionReceipt>,
}

impl CompanionStorageDeletionReceipt {
    pub(crate) fn rollback(&self) -> Result<(), PersistenceError> {
        let mut errors = Vec::new();
        if let Err(error) = self.cursor_snapshot.restore() {
            errors.push(error.to_string());
        }
        for receipt in self.mailbox_receipts.iter().rev() {
            if let Err(error) = receipt.rollback() {
                errors.push(error.to_string());
            }
        }
        if let Some(receipt) = &self.outbox_receipt {
            if let Err(error) = receipt.rollback() {
                errors.push(error.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(PersistenceError::Invalid(format!(
                "companion storage の日次削除変更の復元に失敗しました: {}",
                errors.join(", ")
            )))
        }
    }
}

#[derive(Debug)]
pub struct PendingFrameContextChange {
    staged: StagedFile,
    lock: Option<SiblingLock>,
    committed: bool,
    rolled_back: bool,
    rollback_attempted: bool,
}

impl PendingFrameContextChange {
    pub fn publish(&mut self, directories: &DirectoryLocks) -> Result<(), PersistenceError> {
        self.staged.publish(directories)?;
        Ok(())
    }

    pub fn directories(&self) -> Vec<PathBuf> {
        vec![self.staged.parent().to_owned()]
    }

    pub fn commit(&mut self) -> Result<(), PersistenceError> {
        if self.rolled_back {
            return Err(PersistenceError::Invalid(
                "rollback 後の pending context は commit できません".to_owned(),
            ));
        }
        if self.rollback_attempted {
            return Err(PersistenceError::Invalid(
                "復元試行後の pending context は commit できません".to_owned(),
            ));
        }
        self.staged.commit()?;
        self.committed = true;
        self.lock.take();
        Ok(())
    }

    pub fn validate_commit(&self) -> Result<(), PersistenceError> {
        if self.committed {
            return Err(PersistenceError::Invalid(
                "commit 済みの pending context は再度 commit できません".to_owned(),
            ));
        }
        if self.rolled_back {
            return Err(PersistenceError::Invalid(
                "rollback 後の pending context は commit できません".to_owned(),
            ));
        }
        if self.rollback_attempted {
            return Err(PersistenceError::Invalid(
                "復元試行後の pending context は commit できません".to_owned(),
            ));
        }
        self.staged.validate_commit().map_err(Into::into)
    }

    pub fn rollback(&mut self) -> Result<(), PersistenceError> {
        self.rollback_with(|staged| staged.restore())
    }

    pub fn rollback_with_directories(
        &mut self,
        directories: &DirectoryLocks,
    ) -> Result<(), PersistenceError> {
        self.rollback_with(|staged| staged.restore_locked(directories))
    }

    fn rollback_with<F>(&mut self, restore: F) -> Result<(), PersistenceError>
    where
        F: FnOnce(&mut StagedFile) -> std::io::Result<()>,
    {
        if self.committed {
            return Err(PersistenceError::Invalid(
                "commit 後の rollback はできません".to_owned(),
            ));
        }
        if self.rolled_back {
            return Ok(());
        }
        if self.rollback_attempted {
            return Err(PersistenceError::Invalid(
                "復元試行済みの pending context は再度 rollback できません".to_owned(),
            ));
        }
        self.rollback_attempted = true;
        if let Err(error) = restore(&mut self.staged) {
            eprintln!("pending context のロールバックに失敗しました: {error}");
            return Err(error.into());
        }
        self.rolled_back = true;
        self.lock.take();
        Ok(())
    }
}

impl Drop for PendingFrameContextChange {
    fn drop(&mut self) {
        if self.committed || self.rolled_back || self.rollback_attempted {
            return;
        }
        if let Err(error) = self.rollback() {
            eprintln!("pending context の自動ロールバックに失敗しました: {error}");
        }
    }
}

impl CompanionStorage {
    pub(crate) fn judge_feedback_store_path(&self) -> PathBuf {
        self.state_directory.join("judge-feedback.json")
    }
    pub fn from_paths(paths: &ConfigPaths, retention_days: u64) -> Self {
        Self {
            state_directory: paths.state.clone(),
            observation_directory: paths.observations.clone(),
            transcript_directory: paths.transcripts.clone(),
            mailbox_directory: paths.mailbox.clone(),
            outbox_directory: paths.outbox.clone(),
            usage_path: paths.companion_usage.clone(),
            watch_stagnation_path: paths.watch_stagnation.clone(),
            cursor_path: paths.observation_cursor.clone(),
            pending_quarantine_path: paths
                .state
                .join("failed/companion-pending-observations.jsonl"),
            pending_delivery_quarantine_path: paths
                .state
                .join("failed/companion-pending-deliveries.jsonl"),
            turn_commit_quarantine_path: paths
                .state
                .join("failed/companion-active-turn-commits.jsonl"),
            log_path: paths.log.clone(),
            conversation_directory: paths.conversation.clone(),
            archive_directory: paths.archive.clone(),
            provider_directory: paths.provider.clone(),
            attachments_directory: paths.attachments.clone(),
            frame_buffer: FrameBuffer::new(paths.frame_buffer.clone()),
            retention_days,
            pinned_conversation_generation: None,
        }
    }

    pub fn for_conversation_generation(
        paths: &ConfigPaths,
        retention_days: u64,
        generation: u64,
    ) -> Self {
        let mut storage = Self::from_paths(paths, retention_days);
        storage.pinned_conversation_generation = Some(generation);
        storage
    }

    pub(crate) fn pin_conversation_generation(&mut self) -> Result<u64, PersistenceError> {
        let generation = self.conversation_generation()?;
        self.pinned_conversation_generation = Some(generation);
        Ok(generation)
    }

    pub fn outbox(&self) -> DurableOutbox {
        DurableOutbox::new(self.outbox_directory.clone()).with_log_path(self.log_path.clone())
    }

    /// Agent の有無に依存せず、削除対象の音声観察を永続配達経路から取り除く。
    ///
    /// outbox、既存 recipient の mailbox、cursor を一つの receipt で扱う。
    /// mailbox は `open` のみを使い、processing を recover してから削除することはない。
    pub(crate) fn discard_conversation_log_day(
        &self,
        scope: &crate::conversation_log::ConversationLogDeletionScope,
    ) -> Result<CompanionStorageDeletionReceipt, CompanionStorageDeletionError> {
        let cursor_snapshot = FileSnapshot::capture(&self.cursor_path)?;
        let staged_cursor = sanitize_deletion_cursor(self.load_cursor()?, scope)?;
        let mailboxes = self.existing_mailboxes()?;
        let mut receipt = CompanionStorageDeletionReceipt {
            cursor_snapshot,
            mailbox_receipts: Vec::new(),
            outbox_receipt: None,
        };

        let result = (|| -> Result<(), CompanionStorageDeletionError> {
            receipt.outbox_receipt = Some(self.outbox().discard_observations(scope)?);
            for mailbox in mailboxes {
                receipt
                    .mailbox_receipts
                    .push(mailbox.discard_observations(scope)?);
            }
            self.update_cursor(|cursor| {
                *cursor = staged_cursor.clone();
                Ok(())
            })?;
            Ok(())
        })();
        match result {
            Ok(()) => Ok(receipt),
            Err(error) => match receipt.rollback() {
                Ok(()) => Err(error),
                Err(rollback) => Err(CompanionStorageDeletionError::Persistence(
                    PersistenceError::Invalid(format!(
                        "companion storage の日次削除に失敗し、変更の復元にも失敗しました: error={error}; rollback={rollback}"
                    )),
                )),
            },
        }
    }

    fn existing_mailboxes(&self) -> Result<Vec<Mailbox>, CompanionStorageDeletionError> {
        let entries = match fs::read_dir(&self.mailbox_directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(PersistenceError::Io(error).into()),
        };
        let mut recipients = Vec::new();
        for entry in entries {
            let entry = entry.map_err(PersistenceError::Io)?;
            if !entry.file_type().map_err(PersistenceError::Io)?.is_dir() {
                continue;
            }
            let recipient = entry
                .file_name()
                .into_string()
                .map_err(|_| MailboxError::InvalidRecipient)?;
            recipients.push(recipient);
        }
        recipients.sort();
        recipients
            .into_iter()
            .map(|recipient| {
                Mailbox::open(self.mailbox_directory.clone(), recipient).map_err(Into::into)
            })
            .collect()
    }

    pub(crate) fn record_stagnation_reaction_at(&self, reacted_at: chrono::DateTime<chrono::Utc>) {
        let result =
            crate::watch_coordinator::WatchStagnationStore::new(self.watch_stagnation_path.clone())
                .record_reaction(reacted_at);
        if let Err(error) = result {
            if let Ok(logger) = FileLogger::new(self.log_path.clone()) {
                let _ = logger.write(
                    "WARN",
                    &format!(
                        "停滞エピソードの反応を保存できませんでした: error-type=persistence ({error})"
                    ),
                );
            }
        }
    }

    pub fn conversation_generation(&self) -> Result<u64, PersistenceError> {
        if let Some(generation) = self.pinned_conversation_generation {
            return Ok(generation);
        }
        let paths = ConfigPaths::from_root(
            self.state_directory
                .parent()
                .ok_or_else(|| PersistenceError::Invalid("state directory が不正です".to_owned()))?
                .to_path_buf(),
        );
        crate::conversation_archive::current_conversation_generation(&paths)
    }

    pub fn load_conversation(&self) -> Result<Vec<ConversationEntry>, PersistenceError> {
        let directories = self.conversation_directories()?;
        load_recent_conversation(
            &directories,
            MAX_CONVERSATION_ENTRIES,
            self.conversation_generation()?,
        )
    }

    pub fn existing_conversation_entry_ids(
        &self,
        expected_ids: &HashSet<String>,
    ) -> Result<HashSet<String>, PersistenceError> {
        Ok(self
            .existing_conversation_entry_generations(expected_ids)?
            .into_keys()
            .collect())
    }

    pub fn existing_conversation_entry_generations(
        &self,
        expected_ids: &HashSet<String>,
    ) -> Result<HashMap<String, (u64, String)>, PersistenceError> {
        if expected_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let directories = self.conversation_directories()?;
        let mut existing_ids = HashMap::new();
        for (generation, entry) in load_conversation_entries_with_generations(&directories)? {
            if expected_ids.contains(&entry.id) {
                existing_ids.insert(entry.id, (generation, entry.created_at));
                if existing_ids.len() == expected_ids.len() {
                    break;
                }
            }
        }
        Ok(existing_ids)
    }

    pub fn load_recent_observations(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<ObservationRecord>, PersistenceError> {
        crate::recent_observations::read_recent_observations(&self.observation_directory, now)
    }

    pub(crate) fn consume_audio_ids(&self, ids: &[String]) -> Result<(), PersistenceError> {
        crate::observer::mark_audio_consumed(
            &ConfigPaths::from_root(
                self.state_directory
                    .parent()
                    .ok_or_else(|| {
                        PersistenceError::Invalid("state directory が不正です".to_owned())
                    })?
                    .to_path_buf(),
            ),
            ids,
        )
    }

    pub(crate) fn observation_frame_paths(
        &self,
        observations: &[ObservationRecord],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<HashMap<String, Vec<PathBuf>>, PersistenceError> {
        let frame_paths = self.frame_buffer.paths_for_ids(
            observations
                .iter()
                .flat_map(ObservationRecord::source_frame_ids)
                .map(String::as_str),
            now,
        )?;
        Ok(observations
            .iter()
            .filter_map(|observation| {
                let paths = observation
                    .source_frame_ids()
                    .iter()
                    .filter_map(|frame_id| frame_paths.get(frame_id).cloned())
                    .collect::<Vec<_>>();
                (!paths.is_empty()).then(|| (observation.id().to_owned(), paths))
            })
            .collect())
    }

    pub(crate) fn load_all_conversation(&self) -> Result<Vec<ConversationEntry>, PersistenceError> {
        let directories = self.conversation_directories()?;
        load_recent_conversation(&directories, usize::MAX, self.conversation_generation()?)
    }

    pub(crate) fn completed_user_response(
        &self,
        input_id: &str,
    ) -> Result<Option<ConversationEntry>, PersistenceError> {
        Ok(self
            .load_all_conversation()?
            .into_iter()
            .rev()
            .find(|entry| {
                entry.completes_user_response()
                    && entry.caused_by_ids.iter().any(|cause| cause == input_id)
            }))
    }

    pub fn append_conversation(&self, entry: &ConversationEntry) -> Result<(), PersistenceError> {
        self.append_conversation_at(entry, chrono::Utc::now())
    }

    pub fn append_conversation_at(
        &self,
        entry: &ConversationEntry,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), PersistenceError> {
        validate_conversation_entry(entry)?;
        let date = conversation_local_date(entry)?;
        let path = self.conversation_directory.join(format!("{date}.jsonl"));
        let value = conversation_storage_value(entry, self.conversation_generation()?)?;
        crate::persistence::JsonlStore::new(path).append(&value)?;
        self.prune_retention_at(now)?;
        Ok(())
    }

    fn conversation_directories(&self) -> Result<Vec<PathBuf>, PersistenceError> {
        conversation_log_directories(&self.conversation_directory, &self.archive_directory)
    }

    pub fn append_conversation_once_at(
        &self,
        entry: &ConversationEntry,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, PersistenceError> {
        self.append_conversation_once_at_with_pruning(entry, now, true)
    }

    pub fn append_conversation_once_at_generation(
        &self,
        entry: &ConversationEntry,
        generation: u64,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, PersistenceError> {
        self.append_conversation_once_at_with_generation(entry, generation, now, true)
    }

    pub(crate) fn append_conversation_once_at_without_pruning(
        &self,
        entry: &ConversationEntry,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, PersistenceError> {
        self.append_conversation_once_at_with_pruning(entry, now, false)
    }

    fn append_conversation_once_at_with_pruning(
        &self,
        entry: &ConversationEntry,
        now: chrono::DateTime<chrono::Utc>,
        prune_conversation: bool,
    ) -> Result<bool, PersistenceError> {
        self.append_conversation_once_at_with_generation(
            entry,
            self.conversation_generation()?,
            now,
            prune_conversation,
        )
    }

    fn append_conversation_once_at_with_generation(
        &self,
        entry: &ConversationEntry,
        generation: u64,
        now: chrono::DateTime<chrono::Utc>,
        prune_conversation: bool,
    ) -> Result<bool, PersistenceError> {
        validate_conversation_entry(entry)?;
        let date = conversation_local_date(entry)?;
        let path = self.conversation_directory.join(format!("{date}.jsonl"));
        let value = conversation_storage_value(entry, generation)?;
        let appended = crate::persistence::JsonlStore::new(path).append_unique(
            &value,
            |existing: &Value| {
                existing.get("id").and_then(Value::as_str) == Some(entry.id.as_str())
            },
        )?;
        if prune_conversation {
            self.prune_retention_at(now)?;
        }
        Ok(appended)
    }

    pub(crate) fn prune_retention_at(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), PersistenceError> {
        crate::persistence::prune_daily_jsonl_at(
            &self.conversation_directory,
            self.retention_days,
            u64::MAX,
            now,
        )?;
        let report = crate::provider_storage::prune_provider_storage(
            &self.provider_directory,
            self.retention_days,
            now,
        )?;
        log_provider_retention(&self.log_path, &report);
        Ok(())
    }

    pub fn load_summary(&self) -> Result<Option<String>, PersistenceError> {
        let paths = self.config_paths()?;
        crate::conversation_archive::load_conversation_summary(
            &paths,
            self.conversation_generation()?,
        )
    }

    pub fn save_summary(&self, summary: &str) -> Result<(), PersistenceError> {
        if summary.trim().is_empty() {
            return Err(PersistenceError::Invalid(
                "conversation summary が空です".to_owned(),
            ));
        }
        let paths = self.config_paths()?;
        crate::conversation_archive::save_conversation_summary(
            &paths,
            self.conversation_generation()?,
            summary,
        )
    }

    pub(crate) fn load_session(&self) -> Result<Option<ProviderSession>, PersistenceError> {
        let paths = self.config_paths()?;
        crate::conversation_archive::load_conversation_session(
            &paths,
            self.conversation_generation()?,
        )
    }

    pub(crate) fn save_session(
        &self,
        session: Option<&ProviderSession>,
    ) -> Result<(), PersistenceError> {
        let paths = self.config_paths()?;
        crate::conversation_archive::save_conversation_session(
            &paths,
            self.conversation_generation()?,
            session,
        )
    }

    pub(crate) fn config_paths(&self) -> Result<ConfigPaths, PersistenceError> {
        let root = self
            .state_directory
            .parent()
            .ok_or_else(|| PersistenceError::Invalid("state directory が不正です".to_owned()))?
            .to_path_buf();
        Ok(ConfigPaths::from_root(root))
    }

    pub(crate) fn record_interrupted_dispatch(
        &self,
        source_ids: &[String],
    ) -> Result<(), PersistenceError> {
        if source_ids.is_empty() {
            return Ok(());
        }
        self.update_cursor(|cursor| {
            for id in source_ids {
                if cursor.cancelled_input_ids.contains(id)
                    && !cursor.dispatched_interrupted_input_ids.contains(id)
                {
                    cursor.dispatched_interrupted_input_ids.push(id.clone());
                }
            }
            Ok(())
        })
    }

    pub fn load_cursor(&self) -> Result<CursorSnapshot, PersistenceError> {
        let cursor = read_cursor(
            &self.cursor_path,
            &self.pending_quarantine_path,
            &self.pending_delivery_quarantine_path,
            &self.turn_commit_quarantine_path,
            &self.log_path,
        )?;
        Ok(self.scope_cursor_to_generation(cursor))
    }

    pub(crate) fn scope_cursor_to_generation(&self, mut cursor: CursorSnapshot) -> CursorSnapshot {
        let Some(generation) = self.pinned_conversation_generation else {
            return cursor;
        };
        cursor.user_dispatch = cursor
            .user_dispatch
            .filter(|lease| lease.conversation_generation == generation);
        cursor.active_turn_commit = cursor
            .active_turn_commit
            .filter(|commit| commit.conversation_generation == generation);
        cursor.pending_inputs.retain(|input| match input {
            PendingInput::UserMessage(input) => input.conversation_generation == generation,
        });
        cursor
            .pending
            .retain(|observation| observation.conversation_generation == generation);
        cursor
            .pending_deliveries
            .retain(|delivery| delivery.conversation_generation == generation);

        cursor
    }

    fn merge_cursor_generation(
        &self,
        cursor: &mut CursorSnapshot,
        mut scoped_cursor: CursorSnapshot,
        generation: u64,
    ) -> Result<(), PersistenceError> {
        if cursor
            .user_dispatch
            .as_ref()
            .is_some_and(|lease| lease.conversation_generation != generation)
            && scoped_cursor.user_dispatch.is_some()
        {
            return Err(PersistenceError::Invalid(
                "別世代の user dispatch lease が実行中です".to_owned(),
            ));
        }
        if cursor
            .active_turn_commit
            .as_ref()
            .is_some_and(|commit| commit.conversation_generation != generation)
            && scoped_cursor.active_turn_commit.is_some()
        {
            return Err(PersistenceError::Invalid(
                "別世代の active turn commit が実行中です".to_owned(),
            ));
        }
        // 感情状態は会話世代ではなく Coo 全体に属する cursor root state。
        cursor.emotion_updates_enabled = scoped_cursor.emotion_updates_enabled;
        cursor.companion_emotions = scoped_cursor.companion_emotions;
        cursor.emotion_epoch = scoped_cursor.emotion_epoch;
        cursor.user_operation_generation = scoped_cursor.user_operation_generation;
        cursor.user_epoch = scoped_cursor.user_epoch;
        cursor.next_user_seq = scoped_cursor.next_user_seq;
        cursor.next_dispatch_seq = scoped_cursor.next_dispatch_seq;
        cursor.ids = scoped_cursor.ids.clone();
        cursor.failed = scoped_cursor.failed.clone();
        cursor.observation_attempts = scoped_cursor.observation_attempts.clone();
        cursor.cancelled_input_ids = scoped_cursor.cancelled_input_ids.clone();
        cursor.dispatched_interrupted_input_ids =
            scoped_cursor.dispatched_interrupted_input_ids.clone();
        cursor.pending_frame_contexts = scoped_cursor.pending_frame_contexts.clone();
        cursor.watch_context_since = scoped_cursor.watch_context_since;
        cursor.consumed_frame_context_ids = scoped_cursor.consumed_frame_context_ids.clone();
        cursor.observation_consumptions = scoped_cursor.observation_consumptions.clone();
        cursor.turn_commit_recovery_attempts = scoped_cursor.turn_commit_recovery_attempts.clone();
        cursor.pending_inputs.retain(|input| match input {
            PendingInput::UserMessage(input) => input.conversation_generation != generation,
        });
        cursor
            .pending_inputs
            .append(&mut scoped_cursor.pending_inputs);
        cursor
            .pending
            .retain(|observation| observation.conversation_generation != generation);
        cursor.pending.append(&mut scoped_cursor.pending);
        cursor
            .pending_deliveries
            .retain(|delivery| delivery.conversation_generation != generation);
        cursor
            .pending_deliveries
            .append(&mut scoped_cursor.pending_deliveries);
        cursor.pending_inputs.sort_by_key(|input| match input {
            PendingInput::UserMessage(input) => input.user_seq,
        });

        if cursor
            .user_dispatch
            .as_ref()
            .is_some_and(|lease| lease.conversation_generation == generation)
            || scoped_cursor.user_dispatch.is_some()
        {
            cursor.user_dispatch = scoped_cursor.user_dispatch;
        }
        if cursor
            .active_turn_commit
            .as_ref()
            .is_some_and(|commit| commit.conversation_generation == generation)
            || scoped_cursor.active_turn_commit.is_some()
        {
            cursor.active_turn_commit = scoped_cursor.active_turn_commit;
        }
        Ok(())
    }

    pub fn update_cursor<R>(
        &self,
        update: impl FnOnce(&mut CursorSnapshot) -> Result<R, PersistenceError>,
    ) -> Result<R, PersistenceError> {
        self.update_cursor_cancellable(update, None)
    }

    fn update_cursor_cancellable<R>(
        &self,
        update: impl FnOnce(&mut CursorSnapshot) -> Result<R, PersistenceError>,
        publication: Option<&crate::persistence::PublicationGate>,
    ) -> Result<R, PersistenceError> {
        let lock = cursor_lock_path(&self.cursor_path);
        let _guard = SiblingLock::acquire(&lock)?;
        self.update_cursor_locked(update, publication)
    }

    fn update_cursor_locked<R>(
        &self,
        update: impl FnOnce(&mut CursorSnapshot) -> Result<R, PersistenceError>,
        publication: Option<&crate::persistence::PublicationGate>,
    ) -> Result<R, PersistenceError> {
        let mut cursor = read_cursor_locked(
            &self.cursor_path,
            &self.pending_quarantine_path,
            &self.pending_delivery_quarantine_path,
            &self.turn_commit_quarantine_path,
            &self.log_path,
        )?;
        let mut scoped_cursor = self.scope_cursor_to_generation(cursor.clone());
        let result = update(&mut scoped_cursor)?;
        if let Some(generation) = self.pinned_conversation_generation {
            self.merge_cursor_generation(&mut cursor, scoped_cursor, generation)?;
        } else {
            cursor = scoped_cursor;
        }
        write_cursor_locked_cancellable(&self.cursor_path, &cursor, publication)?;
        Ok(result)
    }

    /// 永続ユーザーキューへ入力を一度だけ受理し、採番と横取り世代更新を同じ
    /// cursor トランザクションで行う。
    pub(crate) fn enqueue_user_input(
        &self,
        mut input: PendingUserMessage,
    ) -> Result<PendingUserMessage, PersistenceError> {
        let conversation_generation = self.conversation_generation()?;
        if input.conversation_generation != conversation_generation {
            return Err(PersistenceError::Invalid(
                "user input の会話世代が現在の runtime と一致しません".to_owned(),
            ));
        }
        let conversation = self.load_all_conversation()?;
        self.update_cursor(|cursor| {
            if let Some(existing) = cursor
                .pending_inputs
                .iter()
                .find(|pending| pending.id() == input.id)
            {
                let PendingInput::UserMessage(existing) = existing;
                return Ok(existing.clone());
            }
            if cursor.cancelled_input_ids.iter().any(|id| id == &input.id) {
                return Err(PersistenceError::Invalid(
                    "取り消された user input を再受理できません".to_owned(),
                ));
            }
            let next = cursor.next_user_seq.checked_add(1).ok_or_else(|| {
                PersistenceError::Invalid("user seq が上限に達しました".to_owned())
            })?;
            cursor.next_user_seq = next;
            cursor.user_epoch = cursor.user_epoch.checked_add(1).ok_or_else(|| {
                PersistenceError::Invalid("user epoch が上限に達しました".to_owned())
            })?;
            input.user_seq = next;
            input.attach_interrupted_inputs(&conversation, &cursor.cancelled_input_ids);
            cursor
                .pending_inputs
                .push(PendingInput::UserMessage(input.clone()));
            Ok(input)
        })
    }

    pub(crate) fn lease_user_inputs(
        &self,
        max_inputs: usize,
    ) -> Result<(UserDispatchLease, Vec<PendingUserMessage>), PersistenceError> {
        let conversation_generation = self.conversation_generation()?;
        self.update_cursor(|cursor| {
            if let Some(lease) = cursor.user_dispatch.clone() {
                if lease.conversation_generation != conversation_generation {
                    return Ok((
                        UserDispatchLease {
                            conversation_generation,
                            dispatch_seq: 0,
                            input_ids: Vec::new(),
                        },
                        Vec::new(),
                    ));
                }
                let inputs = lease_inputs(cursor, &lease)?;
                return Ok((lease, inputs));
            }
            let mut inputs = cursor
                .pending_inputs
                .iter()
                .filter_map(|pending| match pending {
                    PendingInput::UserMessage(input)
                        if input.conversation_generation == conversation_generation
                            && !input.is_terminal() =>
                    {
                        Some(input.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            inputs.sort_by_key(|input| input.user_seq);
            inputs.truncate(max_inputs.max(1));
            if inputs.is_empty() {
                return Ok((
                    UserDispatchLease {
                        conversation_generation,
                        dispatch_seq: 0,
                        input_ids: Vec::new(),
                    },
                    inputs,
                ));
            }
            let dispatch_seq = cursor.next_dispatch_seq.checked_add(1).ok_or_else(|| {
                PersistenceError::Invalid("dispatch seq が上限に達しました".to_owned())
            })?;
            cursor.next_dispatch_seq = dispatch_seq;
            let lease = UserDispatchLease {
                conversation_generation,
                dispatch_seq,
                input_ids: inputs.iter().map(|input| input.id.clone()).collect(),
            };
            cursor.user_dispatch = Some(lease.clone());
            Ok((lease, inputs))
        })
    }

    /// dispatch の世代を CAS で照合し、返答完了後の中断参照を送信直前に落とす。
    pub(crate) fn refresh_interrupted_dispatch(
        &self,
        input_ids: &[String],
        dispatch_seq: Option<u64>,
        operation_generation: Option<u64>,
    ) -> Result<Option<Vec<PendingUserMessage>>, PersistenceError> {
        Ok(self
            .refresh_interrupted_dispatch_locked(input_ids, dispatch_seq, operation_generation)?
            .map(|(inputs, _guard)| inputs))
    }

    /// 照合と rollover の間に cursor の更新が割り込まないよう、呼び出し元へ lock を渡す。
    pub(crate) fn refresh_interrupted_dispatch_locked(
        &self,
        input_ids: &[String],
        dispatch_seq: Option<u64>,
        operation_generation: Option<u64>,
    ) -> Result<Option<(Vec<PendingUserMessage>, SiblingLock)>, PersistenceError> {
        let guard = SiblingLock::acquire(&cursor_lock_path(&self.cursor_path))?;
        let inputs = self.update_cursor_locked(
            |cursor| {
                if operation_generation
                    .is_some_and(|generation| cursor.user_operation_generation != generation)
                    || dispatch_seq.is_some_and(|seq| {
                        !cursor.user_dispatch.as_ref().is_some_and(|lease| {
                            lease.dispatch_seq == seq
                                && input_ids.iter().all(|id| lease.input_ids.contains(id))
                        })
                    })
                {
                    return Ok(None);
                }
                if input_ids.iter().any(|id| {
                    cursor.cancelled_input_ids.contains(id)
                        || !cursor
                            .pending_inputs
                            .iter()
                            .any(|pending| pending.id() == id)
                }) {
                    return Ok(None);
                }
                let conversation = self.load_all_conversation()?;
                let eligible = crate::companion_cursor::interrupted_entries(
                    &conversation,
                    &cursor.cancelled_input_ids,
                )
                .into_iter()
                .map(|entry| entry.id.as_str())
                .collect::<std::collections::HashSet<_>>();
                let mut inputs = Vec::new();
                for id in input_ids {
                    let Some(PendingInput::UserMessage(input)) = cursor
                        .pending_inputs
                        .iter_mut()
                        .find(|pending| pending.id() == id)
                    else {
                        unreachable!("pending inputs were checked under the cursor lock");
                    };
                    input
                        .interrupted_input_ids
                        .retain(|id| eligible.contains(id.as_str()));
                    inputs.push(input.clone());
                }
                Ok(Some(inputs))
            },
            None,
        )?;
        Ok(inputs.map(|inputs| (inputs, guard)))
    }

    pub(crate) fn extend_user_dispatch(
        &self,
        dispatch_seq: u64,
        input_ids: &[String],
    ) -> Result<(), PersistenceError> {
        self.update_cursor(|cursor| {
            let Some(lease) = cursor.user_dispatch.as_mut() else {
                return Err(PersistenceError::Invalid(
                    "user dispatch lease がありません".to_owned(),
                ));
            };
            if lease.dispatch_seq != dispatch_seq {
                return Err(PersistenceError::Invalid(
                    "user dispatch lease が一致しません".to_owned(),
                ));
            }
            for id in input_ids {
                if !lease.input_ids.contains(id) {
                    if !cursor.pending_inputs.iter().any(|input| input.id() == id) {
                        return Err(PersistenceError::Invalid(
                            "追加する user input が cursor にありません".to_owned(),
                        ));
                    }
                    lease.input_ids.push(id.clone());
                }
            }
            Ok(())
        })
    }

    pub fn pending_observations(&self) -> Result<Vec<ObservationRecord>, PersistenceError> {
        Ok(self
            .load_cursor()?
            .pending
            .into_iter()
            .map(|pending| pending.observation)
            .collect())
    }

    pub fn prepare_pending_frame_contexts(
        &self,
        contexts: Vec<PendingFrameContext>,
    ) -> Result<Option<PendingFrameContextChange>, PersistenceError> {
        if contexts.is_empty() {
            return Ok(None);
        }
        let lock_path = cursor_lock_path(&self.cursor_path);
        let lock = SiblingLock::acquire(&lock_path)?;
        let mut cursor = read_cursor_locked(
            &self.cursor_path,
            &self.pending_quarantine_path,
            &self.pending_delivery_quarantine_path,
            &self.turn_commit_quarantine_path,
            &self.log_path,
        )?;
        let mut scoped_cursor = self.scope_cursor_to_generation(cursor.clone());
        add_pending_frame_contexts(&mut scoped_cursor, &contexts)?;
        if let Some(generation) = self.pinned_conversation_generation {
            self.merge_cursor_generation(&mut cursor, scoped_cursor, generation)?;
        } else {
            cursor = scoped_cursor;
        }
        let bytes = cursor_document_bytes(&cursor)?;
        let staged = StagedFile::prepare(&self.cursor_path, &bytes, None)?;
        Ok(Some(PendingFrameContextChange {
            staged,
            lock: Some(lock),
            committed: false,
            rolled_back: false,
            rollback_attempted: false,
        }))
    }

    pub fn register_pending_frame_context(
        &self,
        context: PendingFrameContext,
    ) -> Result<(), PersistenceError> {
        self.register_pending_frame_contexts_cancellable(vec![context], None)
            .map(|_| ())
    }

    pub fn register_pending_frame_context_cancellable(
        &self,
        context: PendingFrameContext,
        publication: Option<&crate::persistence::PublicationGate>,
    ) -> Result<(), PersistenceError> {
        self.register_pending_frame_contexts_cancellable(vec![context], publication)
            .map(|_| ())
    }

    pub fn register_pending_frame_contexts_cancellable(
        &self,
        contexts: Vec<PendingFrameContext>,
        publication: Option<&crate::persistence::PublicationGate>,
    ) -> Result<Vec<String>, PersistenceError> {
        if contexts.is_empty() {
            return Ok(Vec::new());
        }
        let mut registered_ids = Vec::new();
        self.update_cursor_cancellable(
            |cursor| {
                registered_ids = add_pending_frame_contexts(cursor, &contexts)?;
                Ok(())
            },
            publication,
        )?;
        Ok(registered_ids)
    }

    pub fn remove_pending_frame_contexts(
        &self,
        ids: &[String],
        publication: Option<&crate::persistence::PublicationGate>,
    ) -> Result<(), PersistenceError> {
        if ids.is_empty() {
            return Ok(());
        }
        self.update_cursor_cancellable(
            |cursor| {
                cursor
                    .pending_frame_contexts
                    .retain(|context| !ids.iter().any(|id| id == &context.id));
                Ok(())
            },
            publication,
        )
    }

    pub fn invalidate_watch_context(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), PersistenceError> {
        self.update_cursor(|cursor| {
            cursor.watch_context_since = Some(since);
            cursor.pending_frame_contexts.clear();
            cursor
                .pending
                .retain(|pending| pending.observation.is_audio());
            for input in &mut cursor.pending_inputs {
                let PendingInput::UserMessage(input) = input;
                input.observations.retain(ObservationRecord::is_audio);
                input.pending_frames.clear();
                input.observation_in_progress = false;
            }
            Ok(())
        })
    }

    pub(crate) fn observation_claimed_by_user(
        &self,
        observation: &ObservationRecord,
    ) -> Result<bool, PersistenceError> {
        self.update_cursor(|cursor| {
            let source_frame_ids = observation.source_frame_ids();
            let consumed = cursor.ids.iter().any(|id| id == observation.id())
                || all_source_frames_claimed(source_frame_ids, |source_id| {
                    cursor
                        .consumed_frame_context_ids
                        .iter()
                        .any(|id| id == source_id)
                });
            cursor
                .pending_frame_contexts
                .retain(|context| !source_frame_ids.iter().any(|id| id == &context.id));
            Ok(consumed)
        })
    }

    pub(crate) fn consume_user_observation_context(
        &self,
        input_ids: &[String],
        turn_id: &str,
    ) -> Result<Vec<String>, PersistenceError> {
        self.update_cursor(|cursor| {
            let before = cursor
                .pending
                .iter()
                .map(|observation| observation.id().to_owned())
                .collect::<HashSet<_>>();
            let inputs = cursor
                .pending_inputs
                .iter()
                .filter(|input| input_ids.iter().any(|id| id == input.id()))
                .cloned()
                .collect::<Vec<_>>();
            for input in inputs {
                let PendingInput::UserMessage(input) = input;
                claim_input_context_for_turn(cursor, &input, turn_id, "user-context");
            }
            let after = cursor
                .pending
                .iter()
                .map(|observation| observation.id().to_owned())
                .collect::<HashSet<_>>();
            Ok(before.difference(&after).cloned().collect())
        })
    }

    pub(crate) fn reserve_proactive_commit(
        &self,
        expected_user_epoch: u64,
        turn_id: &str,
        target_ids: &[String],
    ) -> Result<bool, PersistenceError> {
        let conversation_generation = self.conversation_generation()?;
        self.update_cursor(|cursor| {
            if cursor.user_epoch != expected_user_epoch
                || !runnable_inputs_for_generation(&cursor.pending_inputs, conversation_generation)
                    .is_empty()
            {
                return Ok(false);
            }
            if cursor.user_dispatch.is_some() {
                return Ok(false);
            }
            if cursor.active_turn_commit.is_some() {
                return Ok(false);
            }
            cursor.active_turn_commit = Some(ActiveTurnCommit {
                conversation_generation,
                turn_id: turn_id.to_owned(),
                kind: TurnCommitKind::Proactive,
                phase: TurnCommitPhase::Reserved,
                target_ids: target_ids.to_vec(),
                dispatch_seq: None,
                expected_user_epoch: Some(expected_user_epoch),
                work_offer: None,
            });
            Ok(true)
        })
    }

    pub(crate) fn mark_turn_commit_persisting(
        &self,
        turn_id: &str,
        work_offer: Option<crate::work::WorkProposal>,
    ) -> Result<(), PersistenceError> {
        self.update_cursor(|cursor| {
            let Some(commit) = cursor.active_turn_commit.as_mut() else {
                return Err(PersistenceError::Invalid(
                    "active turn commit がありません".to_owned(),
                ));
            };
            if commit.turn_id != turn_id {
                return Err(PersistenceError::Invalid(
                    "active turn commit が一致しません".to_owned(),
                ));
            }
            commit.phase = TurnCommitPhase::Persisting;
            commit.work_offer = work_offer;
            Ok(())
        })
    }

    pub(crate) fn finalize_proactive_commit(
        &self,
        expected_user_epoch: u64,
        turn_id: &str,
    ) -> Result<bool, PersistenceError> {
        let conversation_generation = self.conversation_generation()?;
        self.update_cursor(|cursor| {
            if cursor.user_epoch != expected_user_epoch
                || cursor.active_turn_commit.as_ref().is_none_or(|commit| {
                    commit.turn_id != turn_id || commit.kind != TurnCommitKind::Proactive
                })
                || !runnable_inputs_for_generation(&cursor.pending_inputs, conversation_generation)
                    .is_empty()
            {
                return Ok(false);
            }
            cursor.active_turn_commit = None;
            Ok(true)
        })
    }

    pub(crate) fn clear_active_turn_commit(&self, turn_id: &str) -> Result<(), PersistenceError> {
        self.update_cursor(|cursor| {
            if cursor
                .active_turn_commit
                .as_ref()
                .is_some_and(|commit| commit.turn_id == turn_id)
            {
                cursor.active_turn_commit = None;
            }
            Ok(())
        })
    }

    pub(crate) fn finalize_user_turn_commit(
        &self,
        turn_id: &str,
        dispatch_seq: u64,
        input_ids: &[String],
    ) -> Result<(), PersistenceError> {
        self.update_cursor(|cursor| {
            let Some(commit) = cursor.active_turn_commit.as_ref() else {
                return Err(PersistenceError::Invalid(
                    "active user turn commit がありません".to_owned(),
                ));
            };
            if commit.turn_id != turn_id
                || commit.kind != TurnCommitKind::User
                || commit.dispatch_seq != Some(dispatch_seq)
                || commit.target_ids != input_ids
            {
                return Err(PersistenceError::Invalid(
                    "active user turn commit が一致しません".to_owned(),
                ));
            }
            if let Some(lease) = cursor.user_dispatch.as_ref() {
                if lease.dispatch_seq != dispatch_seq || lease.input_ids != input_ids {
                    return Err(PersistenceError::Invalid(
                        "user dispatch lease が active user turn commit と一致しません".to_owned(),
                    ));
                }
            }
            cursor
                .pending_inputs
                .retain(|input| !input_ids.iter().any(|id| input.id() == id));
            cursor.user_dispatch = None;
            cursor.active_turn_commit = None;
            Ok(())
        })
    }

    pub(crate) fn prepare_turn_commit_recovery(
        &self,
    ) -> Result<Option<ActiveTurnCommit>, PersistenceError> {
        self.update_cursor(|cursor| {
            let Some(commit) = cursor.active_turn_commit.clone() else {
                return Ok(None);
            };
            if self
                .pinned_conversation_generation
                .is_some_and(|generation| commit.conversation_generation != generation)
            {
                return Ok(None);
            }
            if commit.phase == TurnCommitPhase::Reserved {
                if commit.kind == TurnCommitKind::User {
                    if let Some(lease) = cursor.user_dispatch.as_ref() {
                        if Some(lease.dispatch_seq) == commit.dispatch_seq {
                            cursor.user_dispatch = None;
                        }
                    }
                }
                cursor.active_turn_commit = None;
                return Ok(None);
            }
            Ok(Some(commit))
        })
    }

    pub(crate) fn release_turn_commit_recovery(
        &self,
        commit: &ActiveTurnCommit,
        reason: &str,
    ) -> Result<(), PersistenceError> {
        self.update_cursor(|cursor| {
            if cursor.active_turn_commit.as_ref() != Some(commit) {
                return Ok(());
            }
            if commit.kind == TurnCommitKind::User {
                if let Some(lease) = cursor.user_dispatch.as_ref() {
                    if Some(lease.dispatch_seq) == commit.dispatch_seq {
                        cursor.user_dispatch = None;
                    }
                }
                discard_incomplete_user_preparation(&mut cursor.pending_inputs, &commit.target_ids);
            }
            cursor
                .turn_commit_recovery_attempts
                .push(TurnCommitRecoveryAttempt {
                    turn_id: commit.turn_id.clone(),
                    kind: commit.kind.clone(),
                    target_ids: commit.target_ids.clone(),
                    reason: reason.to_owned(),
                    recorded_at: chrono::Utc::now()
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                });
            if cursor.turn_commit_recovery_attempts.len() > MAX_CURSOR_IDS {
                cursor
                    .turn_commit_recovery_attempts
                    .drain(..cursor.turn_commit_recovery_attempts.len() - MAX_CURSOR_IDS);
            }
            cursor.active_turn_commit = None;
            Ok(())
        })
    }

    pub(crate) fn quarantine_turn_commit_recovery(
        &self,
        commit: &ActiveTurnCommit,
        reason: &str,
    ) -> Result<(), PersistenceError> {
        let marker = serde_json::to_value(commit)?;
        let (quarantine_id, record) = turn_commit_quarantine_record(&marker, reason)?;
        crate::persistence::JsonlStore::new(self.turn_commit_quarantine_path.clone())
            .append_idempotent(&record, |existing: &Value| {
                existing.get("quarantineId").and_then(Value::as_str) == Some(quarantine_id.as_str())
            })?;
        self.release_turn_commit_recovery(commit, reason)
    }

    pub(crate) fn reserve_user_commit(
        &self,
        dispatch_seq: u64,
        input_ids: &[String],
        operation_generation: Option<u64>,
        turn_id: &str,
    ) -> Result<bool, PersistenceError> {
        let conversation_generation = self.conversation_generation()?;
        self.update_cursor(|cursor| {
            if operation_generation
                .is_some_and(|generation| cursor.user_operation_generation != generation)
            {
                return Ok(false);
            }
            let Some(lease) = cursor.user_dispatch.as_ref() else {
                return Ok(false);
            };
            if lease.dispatch_seq != dispatch_seq || lease.input_ids != input_ids {
                return Ok(false);
            }
            if cursor.active_turn_commit.is_some() {
                return Ok(false);
            }
            cursor.active_turn_commit = Some(ActiveTurnCommit {
                conversation_generation,
                turn_id: turn_id.to_owned(),
                kind: TurnCommitKind::User,
                phase: TurnCommitPhase::Reserved,
                target_ids: input_ids.to_vec(),
                dispatch_seq: Some(dispatch_seq),
                expected_user_epoch: None,
                work_offer: None,
            });
            Ok(true)
        })
    }

    pub(crate) fn cancel_user_input_after_termination(
        &self,
        input_id: &str,
    ) -> Result<(), PersistenceError> {
        self.update_cursor(|cursor| {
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
            if cursor.active_turn_commit.as_ref().is_some_and(|commit| {
                commit.kind == TurnCommitKind::User
                    && commit.target_ids.iter().any(|id| id == input_id)
            }) {
                cursor.active_turn_commit = None;
            }
            Ok(())
        })
    }
}

fn lease_inputs(
    cursor: &CursorSnapshot,
    lease: &UserDispatchLease,
) -> Result<Vec<PendingUserMessage>, PersistenceError> {
    let mut inputs = Vec::with_capacity(lease.input_ids.len());
    for id in &lease.input_ids {
        let Some(PendingInput::UserMessage(input)) =
            cursor.pending_inputs.iter().find(|input| input.id() == id)
        else {
            return Err(PersistenceError::Invalid(
                "user dispatch lease の入力がありません".to_owned(),
            ));
        };
        if input.conversation_generation != lease.conversation_generation {
            return Err(PersistenceError::Invalid(
                "user dispatch lease の会話世代が一致しません".to_owned(),
            ));
        }
        if input.is_terminal() {
            return Err(PersistenceError::Invalid(
                "terminal input が dispatch lease にあります".to_owned(),
            ));
        }
        inputs.push(input.clone());
    }
    Ok(inputs)
}

fn runnable_inputs_for_generation(
    inputs: &[PendingInput],
    conversation_generation: u64,
) -> Vec<&PendingInput> {
    inputs
        .iter()
        .filter(|input| match input {
            PendingInput::UserMessage(input) => {
                input.conversation_generation == conversation_generation && !input.is_terminal()
            }
        })
        .collect()
}

fn claim_input_context_for_turn(
    cursor: &mut CursorSnapshot,
    input: &PendingUserMessage,
    turn_id: &str,
    reason: &str,
) {
    let mut observation_ids = input
        .observations
        .iter()
        .map(|observation| observation.id().to_owned())
        .collect::<Vec<_>>();
    let frame_ids = input
        .pending_frames
        .iter()
        .map(|frame| frame.id.clone())
        .collect::<Vec<_>>();
    let consumed_frame_ids = &cursor.consumed_frame_context_ids;
    for observation in &cursor.pending {
        if all_source_frames_claimed(observation.source_frame_ids(), |source_id| {
            frame_ids.iter().any(|id| id == source_id)
                || consumed_frame_ids.iter().any(|id| id == source_id)
        }) {
            observation_ids.push(observation.id().to_owned());
        }
    }
    observation_ids.sort();
    observation_ids.dedup();
    cursor
        .pending
        .retain(|observation| !observation_ids.iter().any(|id| id == observation.id()));
    for id in observation_ids {
        complete_cursor_observation(cursor, &id, turn_id, reason);
    }
    cursor
        .pending_frame_contexts
        .retain(|context| !frame_ids.contains(&context.id));
    for id in frame_ids {
        if !cursor.consumed_frame_context_ids.contains(&id) {
            cursor.consumed_frame_context_ids.push(id);
        }
    }
    if cursor.consumed_frame_context_ids.len() > MAX_CURSOR_IDS {
        cursor
            .consumed_frame_context_ids
            .drain(..cursor.consumed_frame_context_ids.len() - MAX_CURSOR_IDS);
    }
}

fn all_source_frames_claimed(
    source_frame_ids: &[String],
    mut is_claimed: impl FnMut(&str) -> bool,
) -> bool {
    !source_frame_ids.is_empty()
        && source_frame_ids
            .iter()
            .all(|source_id| is_claimed(source_id))
}

fn complete_cursor_observation(
    cursor: &mut CursorSnapshot,
    observation_id: &str,
    turn_id: &str,
    reason: &str,
) {
    cursor
        .pending
        .retain(|observation| observation.id() != observation_id);
    if !cursor.ids.iter().any(|id| id == observation_id) {
        cursor.ids.push(observation_id.to_owned());
    }
    if cursor.ids.len() > MAX_CURSOR_IDS {
        cursor.ids.drain(..cursor.ids.len() - MAX_CURSOR_IDS);
    }
    cursor
        .observation_attempts
        .retain(|attempt| attempt.observation_id != observation_id);
    if !cursor
        .observation_consumptions
        .iter()
        .any(|consumption| consumption.observation_id == observation_id)
    {
        cursor
            .observation_consumptions
            .push(ObservationConsumption {
                observation_id: observation_id.to_owned(),
                turn_id: turn_id.to_owned(),
                reason: reason.to_owned(),
            });
        if cursor.observation_consumptions.len() > MAX_CURSOR_IDS {
            cursor
                .observation_consumptions
                .drain(..cursor.observation_consumptions.len() - MAX_CURSOR_IDS);
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CursorDocument<'a> {
    emotion_updates_enabled: bool,
    companion_emotions: crate::emotion::EmotionState,
    emotion_epoch: u64,
    schema_version: u64,
    user_operation_generation: u64,
    user_epoch: u64,
    next_user_seq: u64,
    next_dispatch_seq: u64,
    user_dispatch: &'a Option<UserDispatchLease>,
    active_turn_commit: &'a Option<ActiveTurnCommit>,
    ids: &'a [String],
    pending: &'a [PendingObservation],
    failed: &'a [String],
    observation_attempts: &'a [ObservationAttempt],
    cancelled_input_ids: &'a [String],
    dispatched_interrupted_input_ids: &'a [String],
    pending_inputs: &'a [PendingInput],
    pending_deliveries: &'a [PendingDelivery],
    pending_frame_contexts: &'a [PendingFrameContext],
    watch_context_since: Option<chrono::DateTime<chrono::Utc>>,
    consumed_frame_context_ids: &'a [String],
    observation_consumptions: &'a [ObservationConsumption],
    turn_commit_recovery_attempts: &'a [TurnCommitRecoveryAttempt],
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawCursorDocument {
    #[serde(default = "emotion_updates_enabled_default")]
    emotion_updates_enabled: bool,
    #[serde(default)]
    companion_emotions: crate::emotion::EmotionState,
    #[serde(default)]
    emotion_epoch: u64,
    #[serde(default)]
    schema_version: Option<u64>,
    user_operation_generation: u64,
    #[serde(default)]
    user_epoch: u64,
    #[serde(default)]
    next_user_seq: u64,
    #[serde(default)]
    next_dispatch_seq: u64,
    #[serde(default)]
    user_dispatch: Option<UserDispatchLease>,
    #[serde(default)]
    active_turn_commit: Option<Value>,
    ids: Vec<String>,
    pending: Vec<Value>,
    failed: Vec<String>,
    #[serde(default)]
    observation_attempts: Vec<ObservationAttempt>,
    cancelled_input_ids: Vec<String>,
    #[serde(default)]
    dispatched_interrupted_input_ids: Vec<String>,
    pending_inputs: Vec<PendingInput>,
    pending_deliveries: Vec<PendingDelivery>,
    #[serde(default)]
    pending_frame_contexts: Vec<PendingFrameContext>,
    #[serde(default)]
    watch_context_since: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    consumed_frame_context_ids: Vec<String>,
    #[serde(default)]
    observation_consumptions: Vec<ObservationConsumption>,
    #[serde(default)]
    turn_commit_recovery_attempts: Vec<TurnCommitRecoveryAttempt>,
}

fn emotion_updates_enabled_default() -> bool {
    true
}

fn read_cursor(
    path: &Path,
    quarantine_path: &Path,
    delivery_quarantine_path: &Path,
    turn_commit_quarantine_path: &Path,
    log_path: &Path,
) -> Result<CursorSnapshot, PersistenceError> {
    let lock = cursor_lock_path(path);
    let _guard = SiblingLock::acquire(&lock)?;
    read_cursor_locked(
        path,
        quarantine_path,
        delivery_quarantine_path,
        turn_commit_quarantine_path,
        log_path,
    )
}

fn sanitize_deletion_cursor(
    mut cursor: CursorSnapshot,
    scope: &crate::conversation_log::ConversationLogDeletionScope,
) -> Result<CursorSnapshot, PersistenceError> {
    cursor.pending = cursor
        .pending
        .into_iter()
        .map(|pending| {
            crate::conversation_log::sanitize_observation_record(&pending.observation, scope).map(
                |observation| {
                    observation.map(|observation| {
                        PendingObservation::new(pending.conversation_generation, observation)
                    })
                },
            )
        })
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();
    cursor.pending_inputs = cursor
        .pending_inputs
        .into_iter()
        .map(|pending| match pending {
            PendingInput::UserMessage(input) => Ok(PendingInput::UserMessage(
                crate::conversation_log::sanitize_pending_user_message(&input, scope)?,
            )),
        })
        .collect::<Result<Vec<_>, PersistenceError>>()?;
    Ok(cursor)
}

fn read_cursor_locked(
    path: &Path,
    quarantine_path: &Path,
    delivery_quarantine_path: &Path,
    turn_commit_quarantine_path: &Path,
    log_path: &Path,
) -> Result<CursorSnapshot, PersistenceError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(CursorSnapshot::default())
        }
        Err(error) => return Err(error.into()),
    };
    let mut value: Value = serde_json::from_slice(&bytes)?;
    let mut migrated_audio_context = false;
    if let Some(inputs) = value.get_mut("pendingInputs").and_then(Value::as_array_mut) {
        for input in inputs {
            migrated_audio_context |= audio_migration::migrate_stripped_audio_context(input);
        }
    }
    let raw: RawCursorDocument = serde_json::from_value(value)?;
    let RawCursorDocument {
        emotion_updates_enabled,
        companion_emotions,
        emotion_epoch,
        schema_version,
        user_operation_generation,
        mut user_epoch,
        next_user_seq: raw_next_user_seq,
        next_dispatch_seq,
        user_dispatch,
        active_turn_commit: raw_active_turn_commit,
        ids: raw_ids,
        pending: raw_pending,
        failed: raw_failed,
        observation_attempts,
        cancelled_input_ids,
        dispatched_interrupted_input_ids,
        pending_inputs,
        pending_deliveries: raw_pending_deliveries,
        pending_frame_contexts,
        watch_context_since,
        consumed_frame_context_ids: raw_consumed_frame_context_ids,
        observation_consumptions,
        mut turn_commit_recovery_attempts,
    } = raw;
    let legacy_cursor = schema_version.unwrap_or(0) < CURSOR_SCHEMA_VERSION;
    let mut user_dispatch = user_dispatch;
    let mut invalid_active_turn_commit: Option<(Value, Option<ActiveTurnCommit>, String)> = None;
    let mut pending_inputs = pending_inputs;
    let mut next_user_seq = raw_next_user_seq;
    let migrated_user_sequences = if legacy_cursor {
        migrate_legacy_user_sequences(&mut pending_inputs, &mut next_user_seq, &mut user_epoch)?
    } else {
        false
    };
    let mut active_turn_commit = raw_active_turn_commit.as_ref().and_then(|value| {
        match serde_json::from_value::<ActiveTurnCommit>(value.clone()) {
            Ok(commit) if validate_active_turn_commit_shape(&commit).is_ok() => Some(commit),
            Ok(commit) => {
                if commit.kind == TurnCommitKind::User {
                    let target_ids = related_user_input_ids(value, &user_dispatch);
                    discard_incomplete_user_preparation(&mut pending_inputs, &target_ids);
                    user_dispatch = None;
                }
                invalid_active_turn_commit = Some((
                    value.clone(),
                    Some(commit),
                    "invalid-active-turn-commit".to_owned(),
                ));
                None
            }
            Err(_) => {
                if raw_marker_requires_user_cleanup(value, &user_dispatch) {
                    let target_ids = related_user_input_ids(value, &user_dispatch);
                    discard_incomplete_user_preparation(&mut pending_inputs, &target_ids);
                    user_dispatch = None;
                }
                invalid_active_turn_commit =
                    Some((value.clone(), None, "invalid-active-turn-commit".to_owned()));
                None
            }
        }
    });
    let mut pending = Vec::new();
    let mut quarantined = Vec::new();
    for value in raw_pending {
        match parse_pending_observation(value.clone()) {
            Ok(observation) => pending.push(observation),
            Err(_) => quarantined.push(value),
        }
    }
    let mut pending_deliveries = Vec::new();
    let mut quarantined_deliveries = Vec::new();
    for delivery in raw_pending_deliveries {
        if delivery.validate_payload_size().is_err() {
            quarantined_deliveries.push(delivery);
        } else {
            pending_deliveries.push(delivery);
        }
    }
    let ids = retain_ids(raw_ids);
    let failed = retain_ids(raw_failed);
    let consumed_frame_context_ids = retain_ids(raw_consumed_frame_context_ids);
    validate_pending_inputs(&pending_inputs, next_user_seq)?;
    validate_user_dispatch(&user_dispatch, next_dispatch_seq, &pending_inputs)?;
    if let Some(commit) = active_turn_commit.as_ref() {
        if let Err(error) =
            validate_active_turn_commit(Some(commit), &user_dispatch, &pending_inputs)
        {
            invalid_active_turn_commit = Some((
                raw_active_turn_commit
                    .clone()
                    .expect("valid active turn commit has a raw marker"),
                active_turn_commit.clone(),
                error.to_string(),
            ));
            if commit.kind == TurnCommitKind::User {
                let target_ids = related_user_input_ids(
                    raw_active_turn_commit
                        .as_ref()
                        .expect("valid active turn commit has a raw marker"),
                    &user_dispatch,
                );
                discard_incomplete_user_preparation(&mut pending_inputs, &target_ids);
                user_dispatch = None;
            }
            active_turn_commit = None;
        }
    }
    validate_observation_consumptions(&observation_consumptions)?;
    validate_observation_attempts(&observation_attempts)?;
    validate_pending_deliveries(&pending_deliveries)?;
    let has_quarantined_observations = !quarantined.is_empty();
    let has_quarantined_deliveries = !quarantined_deliveries.is_empty();
    let has_invalid_active_turn_commit = invalid_active_turn_commit.is_some();
    let needs_cursor_rewrite = legacy_cursor
        || migrated_user_sequences
        || migrated_audio_context
        || has_invalid_active_turn_commit;
    if has_quarantined_observations || has_quarantined_deliveries || needs_cursor_rewrite {
        for record in quarantined {
            crate::persistence::JsonlStore::new(quarantine_path.to_owned()).append(&serde_json::json!({
                "schemaVersion": 1,
                "quarantinedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "reason": "invalid-pending-observation",
                "record": record,
            }))?;
        }
        for delivery in quarantined_deliveries {
            let (quarantine_id, record) = delivery_quarantine_record(&delivery)?;
            crate::persistence::JsonlStore::new(delivery_quarantine_path.to_owned())
                .append_idempotent(&record, |existing: &Value| {
                    existing.get("quarantineId").and_then(Value::as_str)
                        == Some(quarantine_id.as_str())
                })?;
        }
        if let Some((marker, commit, reason)) = invalid_active_turn_commit {
            let (quarantine_id, record) = turn_commit_quarantine_record(&marker, &reason)?;
            crate::persistence::JsonlStore::new(turn_commit_quarantine_path.to_owned())
                .append_idempotent(&record, |existing: &Value| {
                    existing.get("quarantineId").and_then(Value::as_str)
                        == Some(quarantine_id.as_str())
                })?;
            if let Some(commit) = commit {
                record_turn_commit_recovery_attempt(
                    &mut turn_commit_recovery_attempts,
                    &commit,
                    &reason,
                );
            }
        }
        // cursor を先に書き戻すと隔離先の書き込み失敗時に payload を失うため、
        // 隔離が durable になった後で有効な record だけを正本へ残す。
        atomic_write_json(
            path,
            &CursorDocument {
                emotion_updates_enabled,
                companion_emotions,
                emotion_epoch,
                schema_version: CURSOR_SCHEMA_VERSION,
                user_operation_generation,
                user_epoch,
                next_user_seq,
                next_dispatch_seq,
                user_dispatch: &user_dispatch,
                active_turn_commit: &active_turn_commit,
                ids: &ids,
                pending: &pending,
                failed: &failed,
                observation_attempts: &observation_attempts,
                cancelled_input_ids: &cancelled_input_ids,
                dispatched_interrupted_input_ids: &dispatched_interrupted_input_ids,
                pending_inputs: &pending_inputs,
                pending_deliveries: &pending_deliveries,
                pending_frame_contexts: &pending_frame_contexts,
                watch_context_since,
                consumed_frame_context_ids: &consumed_frame_context_ids,
                observation_consumptions: &observation_consumptions,
                turn_commit_recovery_attempts: &turn_commit_recovery_attempts,
            },
        )?;
        if has_invalid_active_turn_commit {
            if let Ok(logger) = FileLogger::new(log_path.to_owned()) {
                let _ = logger.write(
                    "WARN",
                    "active TurnCommit markerをquarantineしました: error-type=invalid-marker",
                );
            }
        }
        if let Ok(logger) = FileLogger::new(log_path.to_owned()) {
            if has_quarantined_observations {
                let _ = logger.write("WARN", "pending observationをquarantineしました。");
            }
            if has_quarantined_deliveries {
                let _ = logger.write(
                    "WARN",
                    "pending deliveryをquarantineしました。 event=pending-delivery-quarantined error-type=payload-too-large",
                );
            }
        }
    }
    Ok(CursorSnapshot {
        emotion_updates_enabled,
        companion_emotions,
        emotion_epoch,
        user_operation_generation,
        user_epoch,
        next_user_seq,
        next_dispatch_seq,
        user_dispatch,
        active_turn_commit,
        ids,
        pending,
        failed,
        observation_attempts,
        cancelled_input_ids,
        dispatched_interrupted_input_ids,
        pending_inputs,
        pending_deliveries,
        pending_frame_contexts,
        watch_context_since,
        consumed_frame_context_ids,
        observation_consumptions,
        turn_commit_recovery_attempts,
    })
}

fn parse_pending_observation(value: Value) -> Result<PendingObservation, PersistenceError> {
    let mut value = value;
    let object = value.as_object_mut().ok_or_else(|| {
        PersistenceError::Invalid(
            "pending observation は JSON object でなければなりません".to_owned(),
        )
    })?;
    let conversation_generation = match object.remove("conversationGeneration") {
        Some(value) => value.as_u64().ok_or_else(|| {
            PersistenceError::Invalid("pending observation の世代が不正です".to_owned())
        })?,
        None => 0,
    };
    let observation = parse_observation(value, DEFAULT_OBSERVATION_LIMITS)
        .map_err(|error| PersistenceError::Invalid(error.to_string()))?;
    Ok(PendingObservation::new(
        conversation_generation,
        observation,
    ))
}

fn add_pending_frame_contexts(
    cursor: &mut CursorSnapshot,
    contexts: &[PendingFrameContext],
) -> Result<Vec<String>, PersistenceError> {
    let mut registered_ids = Vec::new();
    for context in contexts {
        if cursor
            .consumed_frame_context_ids
            .iter()
            .any(|id| id == &context.id)
        {
            continue;
        }
        if let Some(existing) = cursor
            .pending_frame_contexts
            .iter()
            .find(|existing| existing.id == context.id)
        {
            if existing != context {
                return Err(PersistenceError::Invalid(
                    "処理待ち画面の ID が重複しています".to_owned(),
                ));
            }
            continue;
        }
        cursor.pending_frame_contexts.push(context.clone());
        registered_ids.push(context.id.clone());
    }
    if cursor.pending_frame_contexts.len() > 100 {
        cursor
            .pending_frame_contexts
            .drain(..cursor.pending_frame_contexts.len() - 100);
    }
    Ok(registered_ids)
}

fn write_cursor_locked_cancellable(
    path: &Path,
    cursor: &CursorSnapshot,
    publication: Option<&crate::persistence::PublicationGate>,
) -> Result<(), PersistenceError> {
    let bytes = cursor_document_bytes(cursor)?;
    crate::persistence::atomic_write_bytes_cancellable(path, &bytes, publication)?;
    Ok(())
}

fn cursor_document_bytes(cursor: &CursorSnapshot) -> Result<Vec<u8>, PersistenceError> {
    let ids = retain_ids(cursor.ids.clone());
    let failed = retain_ids(cursor.failed.clone());
    let observation_attempts = cursor.observation_attempts.clone();
    let consumed_frame_context_ids = retain_ids(cursor.consumed_frame_context_ids.clone());
    validate_pending_inputs(&cursor.pending_inputs, cursor.next_user_seq)?;
    validate_user_dispatch(
        &cursor.user_dispatch,
        cursor.next_dispatch_seq,
        &cursor.pending_inputs,
    )?;
    validate_active_turn_commit(
        cursor.active_turn_commit.as_ref(),
        &cursor.user_dispatch,
        &cursor.pending_inputs,
    )?;
    validate_observation_consumptions(&cursor.observation_consumptions)?;
    validate_observation_attempts(&observation_attempts)?;
    validate_pending_deliveries(&cursor.pending_deliveries)?;
    Ok(serde_json::to_vec_pretty(&CursorDocument {
        emotion_updates_enabled: cursor.emotion_updates_enabled,
        companion_emotions: cursor.companion_emotions,
        emotion_epoch: cursor.emotion_epoch,
        schema_version: CURSOR_SCHEMA_VERSION,
        user_operation_generation: cursor.user_operation_generation,
        user_epoch: cursor.user_epoch,
        next_user_seq: cursor.next_user_seq.max(
            cursor
                .pending_inputs
                .iter()
                .map(|pending| match pending {
                    PendingInput::UserMessage(input) => input.user_seq,
                })
                .max()
                .unwrap_or(0),
        ),
        next_dispatch_seq: cursor.next_dispatch_seq,
        user_dispatch: &cursor.user_dispatch,
        active_turn_commit: &cursor.active_turn_commit,
        ids: &ids,
        pending: &cursor.pending,
        failed: &failed,
        observation_attempts: &observation_attempts,
        cancelled_input_ids: &cursor.cancelled_input_ids,
        dispatched_interrupted_input_ids: &cursor.dispatched_interrupted_input_ids,
        pending_inputs: &cursor.pending_inputs,
        pending_deliveries: &cursor.pending_deliveries,
        pending_frame_contexts: &cursor.pending_frame_contexts,
        watch_context_since: cursor.watch_context_since,
        consumed_frame_context_ids: &consumed_frame_context_ids,
        observation_consumptions: &cursor.observation_consumptions,
        turn_commit_recovery_attempts: &cursor.turn_commit_recovery_attempts,
    })?)
}

fn load_recent_conversation(
    directories: &[PathBuf],
    limit: usize,
    generation: u64,
) -> Result<Vec<ConversationEntry>, PersistenceError> {
    let mut entries = Vec::new();
    for (stored_generation, entry) in load_conversation_entries_with_generations(directories)? {
        if stored_generation == generation {
            entries.push(entry);
        }
    }
    if entries.len() > limit {
        Ok(entries.split_off(entries.len() - limit))
    } else {
        Ok(entries)
    }
}

pub(crate) fn load_all_conversation_with_generations(
    paths: &ConfigPaths,
) -> Result<Vec<(u64, ConversationEntry)>, PersistenceError> {
    let directories = conversation_log_directories(&paths.conversation, &paths.archive)?;
    load_conversation_entries_with_generations(&directories)
}

fn load_conversation_entries_with_generations(
    directories: &[PathBuf],
) -> Result<Vec<(u64, ConversationEntry)>, PersistenceError> {
    let mut entries = Vec::new();
    for directory in directories {
        for path in daily_conversation_paths(directory)? {
            let lock_path = path.with_file_name(format!(
                ".{}.lock",
                path.file_name()
                    .and_then(|value| value.to_str())
                    .ok_or_else(|| {
                        PersistenceError::Invalid("conversation のファイル名が不正です".to_owned())
                    })?
            ));
            let _guard = SiblingLock::acquire(&lock_path)?;
            let file = File::open(path)?;
            for line in BufReader::new(file).lines() {
                let line = line?;
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(entry) = conversation_entry_with_generation_from_storage_value(value) {
                    entries.push(entry);
                }
            }
        }
    }
    Ok(entries)
}

pub(crate) fn conversation_entry_from_storage_value(
    value: Value,
    generation: u64,
) -> Option<ConversationEntry> {
    let (stored_generation, entry) = conversation_entry_with_generation_from_storage_value(value)?;
    (stored_generation == generation).then_some(entry)
}

pub(crate) fn conversation_entry_with_generation_from_storage_value(
    mut value: Value,
) -> Option<(u64, ConversationEntry)> {
    let stored_generation = value
        .get("conversationGeneration")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    value.as_object_mut()?.remove("conversationGeneration");
    normalize_conversation_audio_context(&mut value);
    let entry = serde_json::from_value::<ConversationEntry>(value).ok()?;
    validate_conversation_entry(&entry).ok()?;
    Some((stored_generation, entry))
}

pub(crate) fn normalize_conversation_audio_context(value: &mut Value) {
    if let Some(context) = value.get_mut("screenContext") {
        audio_migration::migrate_stripped_audio_context(context);
    }
}

fn conversation_storage_value(
    entry: &ConversationEntry,
    generation: u64,
) -> Result<Value, PersistenceError> {
    let mut value = serde_json::to_value(entry)?;
    if generation != 0 {
        value
            .as_object_mut()
            .ok_or_else(|| {
                PersistenceError::Invalid("conversation entry が object ではありません".to_owned())
            })?
            .insert("conversationGeneration".to_owned(), Value::from(generation));
    }
    Ok(value)
}

fn daily_conversation_paths(directory: &Path) -> Result<Vec<PathBuf>, PersistenceError> {
    if !directory.exists() {
        return Ok(Vec::new());
    }
    let mut paths = fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
                && entry
                    .path()
                    .file_name()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| {
                        value.len() == 16
                            && value.ends_with(".jsonl")
                            && value[..10]
                                .chars()
                                .all(|character| character.is_ascii_digit() || character == '-')
                    })
        })
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    paths.sort();
    Ok(paths)
}

pub(crate) fn conversation_log_directories(
    conversation_directory: &Path,
    archive_directory: &Path,
) -> Result<Vec<PathBuf>, PersistenceError> {
    let mut directories = if archive_directory.exists() {
        fs::read_dir(archive_directory)?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
            .map(|entry| entry.path().join("conversation"))
            .filter(|directory| directory.is_dir())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    directories.sort();
    directories.push(conversation_directory.to_owned());
    Ok(directories)
}

fn validate_pending_inputs(
    inputs: &[PendingInput],
    next_user_seq: u64,
) -> Result<(), PersistenceError> {
    let mut ids = std::collections::HashSet::new();
    let mut seqs = std::collections::HashSet::new();
    let mut previous_seq = 0;
    for input in inputs {
        let PendingInput::UserMessage(input) = input;
        crate::hearing_context::validate_contexts(&input.hearing_context)
            .map_err(|error| PersistenceError::Invalid(error.to_owned()))?;
        if input.id.is_empty()
            || !ids.insert(input.id.as_str())
            || input.user_seq == 0
            || input.user_seq > next_user_seq
            || !seqs.insert(input.user_seq)
            || chrono::DateTime::parse_from_rfc3339(&input.created_at).is_err()
            || (input.message.is_empty()
                && input.attachment_path.is_none()
                && input.attachment_text.is_none())
            || input
                .attachment_failure
                .as_ref()
                .is_some_and(|failure| failure.attempts == 0)
            || input.prepared_response.as_ref().is_some_and(|response| {
                response.id.is_empty()
                    || response.message.is_empty()
                    || response
                        .session_summary
                        .as_deref()
                        .is_some_and(|summary| summary.trim().is_empty())
                    || chrono::DateTime::parse_from_rfc3339(&response.created_at).is_err()
            })
        {
            return Err(PersistenceError::Invalid(
                "cursor の pendingInputs が不正です".to_owned(),
            ));
        }
        if input.user_seq <= previous_seq {
            return Err(PersistenceError::Invalid(
                "cursor の pendingInputs の順序が不正です".to_owned(),
            ));
        }
        previous_seq = input.user_seq;
    }
    Ok(())
}

fn migrate_legacy_user_sequences(
    inputs: &mut [PendingInput],
    next_user_seq: &mut u64,
    user_epoch: &mut u64,
) -> Result<bool, PersistenceError> {
    if inputs.is_empty() {
        return Ok(false);
    }
    for input in inputs {
        let PendingInput::UserMessage(input) = input;
        *next_user_seq = next_user_seq.checked_add(1).ok_or_else(|| {
            PersistenceError::Invalid("旧 cursor の user seq を移行できません".to_owned())
        })?;
        input.user_seq = *next_user_seq;
        *user_epoch = user_epoch.checked_add(1).ok_or_else(|| {
            PersistenceError::Invalid("旧 cursor の user epoch を移行できません".to_owned())
        })?;
    }
    Ok(true)
}

fn validate_observation_attempts(attempts: &[ObservationAttempt]) -> Result<(), PersistenceError> {
    let mut ids = HashSet::new();
    if attempts.iter().any(|attempt| {
        attempt.observation_id.is_empty()
            || attempt.attempts == 0
            || !ids.insert(attempt.observation_id.as_str())
    }) {
        return Err(PersistenceError::Invalid(
            "cursor の observationAttempts が不正です".to_owned(),
        ));
    }
    Ok(())
}

fn validate_user_dispatch(
    lease: &Option<UserDispatchLease>,
    next_dispatch_seq: u64,
    pending_inputs: &[PendingInput],
) -> Result<(), PersistenceError> {
    let Some(lease) = lease else {
        return Ok(());
    };
    if lease.dispatch_seq == 0
        || lease.dispatch_seq > next_dispatch_seq
        || lease.input_ids.is_empty()
    {
        return Err(PersistenceError::Invalid(
            "cursor の user dispatch lease が不正です".to_owned(),
        ));
    }
    let mut ids = HashSet::new();
    let mut last_seq = 0;
    for id in &lease.input_ids {
        if !ids.insert(id.as_str()) {
            return Err(PersistenceError::Invalid(
                "user dispatch lease の ID が重複しています".to_owned(),
            ));
        }
        let Some(PendingInput::UserMessage(input)) =
            pending_inputs.iter().find(|pending| pending.id() == id)
        else {
            return Err(PersistenceError::Invalid(
                "user dispatch lease の入力がありません".to_owned(),
            ));
        };
        if input.conversation_generation != lease.conversation_generation {
            return Err(PersistenceError::Invalid(
                "user dispatch lease の会話世代が一致しません".to_owned(),
            ));
        }
        if input.is_terminal() || input.user_seq <= last_seq {
            return Err(PersistenceError::Invalid(
                "user dispatch lease の順序が不正です".to_owned(),
            ));
        }
        last_seq = input.user_seq;
    }
    let runnable_prefix = pending_inputs
        .iter()
        .filter_map(|pending| match pending {
            PendingInput::UserMessage(input)
                if input.conversation_generation == lease.conversation_generation
                    && !input.is_terminal() =>
            {
                Some(input.id.as_str())
            }
            _ => None,
        })
        .take(lease.input_ids.len())
        .collect::<Vec<_>>();
    if runnable_prefix
        != lease
            .input_ids
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    {
        return Err(PersistenceError::Invalid(
            "user dispatch lease が user queue の先頭 prefix ではありません".to_owned(),
        ));
    }
    Ok(())
}

fn validate_active_turn_commit(
    commit: Option<&ActiveTurnCommit>,
    user_dispatch: &Option<UserDispatchLease>,
    pending_inputs: &[PendingInput],
) -> Result<(), PersistenceError> {
    let Some(commit) = commit else {
        return Ok(());
    };
    validate_active_turn_commit_shape(commit)?;
    if commit.kind != TurnCommitKind::User {
        return Ok(());
    }
    let target_inputs = commit
        .target_ids
        .iter()
        .map(|id| {
            pending_inputs.iter().find_map(|pending| match pending {
                PendingInput::UserMessage(input) if &input.id == id => Some(input),
                _ => None,
            })
        })
        .collect::<Vec<_>>();
    let missing_inputs = target_inputs.iter().any(Option::is_none);
    if missing_inputs {
        if commit.phase == TurnCommitPhase::Persisting && user_dispatch.is_none() {
            return Ok(());
        }
        return Err(PersistenceError::Invalid(
            "active TurnCommit の対象 user input がありません".to_owned(),
        ));
    }
    let target_inputs = target_inputs.into_iter().flatten().collect::<Vec<_>>();
    if target_inputs
        .iter()
        .any(|input| input.conversation_generation != commit.conversation_generation)
    {
        return Err(PersistenceError::Invalid(
            "active TurnCommit の会話世代が一致しません".to_owned(),
        ));
    }
    let has_prepared = target_inputs
        .iter()
        .any(|input| input.prepared_response.is_some());
    if target_inputs
        .iter()
        .any(|input| input.response_commit_started && input.prepared_response.is_none())
    {
        return Err(PersistenceError::Invalid(
            "active TurnCommit の response commit 状態が不正です".to_owned(),
        ));
    }
    if has_prepared && !has_complete_prepared_response(pending_inputs, commit) {
        return Err(PersistenceError::Invalid(
            "active TurnCommit の prepared response が不一致です".to_owned(),
        ));
    }
    let lease_matches = user_dispatch.as_ref().is_some_and(|lease| {
        lease.conversation_generation == commit.conversation_generation
            && Some(lease.dispatch_seq) == commit.dispatch_seq
            && lease.input_ids == commit.target_ids
    });
    if user_dispatch.is_some() && !lease_matches {
        return Err(PersistenceError::Invalid(
            "active TurnCommit と user dispatch lease が一致しません".to_owned(),
        ));
    }
    if user_dispatch.is_none()
        && (commit.phase != TurnCommitPhase::Persisting
            || target_inputs
                .iter()
                .any(|input| !input.response_commit_started))
    {
        return Err(PersistenceError::Invalid(
            "active TurnCommit の user dispatch lease がありません".to_owned(),
        ));
    }
    Ok(())
}

fn validate_active_turn_commit_shape(commit: &ActiveTurnCommit) -> Result<(), PersistenceError> {
    let mut target_ids = HashSet::new();
    if commit.turn_id.is_empty()
        || commit.target_ids.is_empty()
        || commit
            .target_ids
            .iter()
            .any(|id| id.is_empty() || !target_ids.insert(id.as_str()))
        || matches!(commit.kind, TurnCommitKind::User)
            && (commit.dispatch_seq.is_none_or(|seq| seq == 0)
                || commit.expected_user_epoch.is_some()
                || commit.work_offer.is_some())
        || matches!(commit.kind, TurnCommitKind::Proactive)
            && (commit.expected_user_epoch.is_none() || commit.dispatch_seq.is_some())
    {
        return Err(PersistenceError::Invalid(
            "cursor の active turn commit が不正です".to_owned(),
        ));
    }
    Ok(())
}

fn discard_incomplete_user_preparation(pending_inputs: &mut [PendingInput], target_ids: &[String]) {
    for pending in pending_inputs {
        if target_ids.iter().any(|id| id == pending.id()) {
            let PendingInput::UserMessage(input) = pending;
            input.prepared_response = None;
            input.response_commit_started = false;
        }
    }
}

fn has_complete_prepared_response(
    pending_inputs: &[PendingInput],
    commit: &ActiveTurnCommit,
) -> bool {
    let target_inputs = commit
        .target_ids
        .iter()
        .filter_map(|id| {
            pending_inputs.iter().find_map(|pending| match pending {
                PendingInput::UserMessage(input) if &input.id == id => Some(input),
                _ => None,
            })
        })
        .collect::<Vec<_>>();
    if target_inputs.len() != commit.target_ids.len() {
        return false;
    }
    let Some(expected) = target_inputs
        .first()
        .and_then(|input| input.prepared_response.as_ref())
    else {
        return false;
    };
    target_inputs
        .iter()
        .all(|input| input.prepared_response.as_ref() == Some(expected))
}

fn raw_marker_requires_user_cleanup(
    marker: &Value,
    user_dispatch: &Option<UserDispatchLease>,
) -> bool {
    match marker.get("kind").and_then(Value::as_str) {
        Some("user") => true,
        Some("proactive") => false,
        Some(_) | None => user_dispatch.is_some(),
    }
}

fn related_user_input_ids(
    marker: &Value,
    user_dispatch: &Option<UserDispatchLease>,
) -> Vec<String> {
    let mut ids = marker
        .get("targetIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if raw_marker_requires_user_cleanup(marker, user_dispatch) {
        if let Some(lease) = user_dispatch {
            ids.extend(lease.input_ids.iter().cloned());
        }
    }
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    ids
}

fn record_turn_commit_recovery_attempt(
    attempts: &mut Vec<TurnCommitRecoveryAttempt>,
    commit: &ActiveTurnCommit,
    reason: &str,
) {
    attempts.push(TurnCommitRecoveryAttempt {
        turn_id: commit.turn_id.clone(),
        kind: commit.kind.clone(),
        target_ids: commit.target_ids.clone(),
        reason: reason.to_owned(),
        recorded_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    if attempts.len() > MAX_CURSOR_IDS {
        attempts.drain(..attempts.len() - MAX_CURSOR_IDS);
    }
}

fn turn_commit_quarantine_record(
    marker: &Value,
    reason: &str,
) -> Result<(String, Value), PersistenceError> {
    let digest = Sha256::digest(serde_json::to_vec(marker)?);
    let quarantine_id = format!("{:x}", digest);
    Ok((
        quarantine_id.clone(),
        serde_json::json!({
            "schemaVersion": 1,
            "quarantineId": quarantine_id,
            "quarantinedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "reason": reason,
            "record": marker,
        }),
    ))
}

fn validate_observation_consumptions(
    consumptions: &[ObservationConsumption],
) -> Result<(), PersistenceError> {
    let mut ids = HashSet::new();
    if consumptions.iter().any(|consumption| {
        consumption.observation_id.is_empty()
            || consumption.turn_id.is_empty()
            || consumption.reason.is_empty()
            || !ids.insert(consumption.observation_id.as_str())
    }) {
        return Err(PersistenceError::Invalid(
            "cursor の observationConsumptions が不正です".to_owned(),
        ));
    }
    Ok(())
}

fn validate_pending_deliveries(deliveries: &[PendingDelivery]) -> Result<(), PersistenceError> {
    let mut remark_ids = std::collections::HashSet::new();
    for delivery in deliveries {
        delivery.validate_payload_size()?;
        let mut observation_ids = std::collections::HashSet::new();
        if delivery.remark_id.is_empty()
            || chrono::DateTime::parse_from_rfc3339(&delivery.created_at).is_err()
            || delivery.message.is_empty()
            || ConversationMessageKind::from_wire(&delivery.message_kind)
                .is_none_or(|kind| !kind.is_normal_speech())
            || !matches!(
                delivery.notification_priority.as_str(),
                "none" | "info" | "warning" | "critical"
            )
            || delivery.observation_ids.is_empty()
            || !remark_ids.insert(delivery.remark_id.as_str())
            || delivery
                .observation_ids
                .iter()
                .any(|id| id.is_empty() || !observation_ids.insert(id.as_str()))
        {
            return Err(PersistenceError::Invalid(
                "cursor の pendingDeliveries が不正です".to_owned(),
            ));
        }
    }
    Ok(())
}

fn conversation_local_date(entry: &ConversationEntry) -> Result<String, PersistenceError> {
    Ok(chrono::DateTime::parse_from_rfc3339(&entry.created_at)
        .map_err(|_| {
            PersistenceError::Invalid("conversation entry の createdAt が不正です".to_owned())
        })?
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string())
}

fn validate_conversation_entry(entry: &ConversationEntry) -> Result<(), PersistenceError> {
    if entry.schema_version != 1
        || entry.id.is_empty()
        || entry.created_at.is_empty()
        || !matches!(
            entry.notification_priority.as_str(),
            "none" | "info" | "warning" | "critical"
        )
    {
        return Err(PersistenceError::Invalid(
            "conversation entry の形式が不正です".to_owned(),
        ));
    }
    Ok(())
}

fn cursor_lock_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        ".{}.lock",
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("cursor")
    ))
}

fn retain_ids(mut ids: Vec<String>) -> Vec<String> {
    if ids.len() > MAX_CURSOR_IDS {
        ids.drain(..ids.len() - MAX_CURSOR_IDS);
    }
    ids
}
