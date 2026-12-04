use crate::companion::{
    AttachmentOcrFailureKind, CompanionAgent, CompanionError, CompanionResponse,
};
use crate::config::{Config, ConfigError, ConfigValidationIssue};
use crate::locale::{text, Locale, TextKey};
use crate::mailbox::MailboxError;
use crate::memory::{MemoryService, MemoryStatus};
use crate::observer::{ObserverAgent, ObserverError};
use crate::outbox::OutboxError;
use crate::provider::ProviderUsage;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSnapshot {
    #[serde(default)]
    pub companion_emotions: crate::emotion::EmotionState,
    pub revision: u64,
    pub phase: RuntimePhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observer_execution: Option<ObserverExecution>,
    pub pending_observations: usize,
    pub last_error: Option<RuntimeLastError>,
    pub companion_retry_in_seconds: Option<u64>,
    pub pending_deliveries: usize,
    pub delivery_outbox_blocked: bool,
    pub memory_status: MemoryStatus,
    pub companion_display_name: String,
    #[serde(default)]
    pub proactive_limit_reached: bool,
    pub active_user_message_id: Option<String>,
    pub user_work_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_offer: Option<crate::work::WorkOffer>,
    pub cancelled_user_message_ids: Vec<String>,
    pub carried_cancelled_user_message_ids: Vec<String>,
    pub companion_draft: Option<String>,
    pub conversation_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_companion_thought: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_companion_decision: Option<CompanionDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_judge_decision: Option<crate::judge::JudgeDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_user_interruption: Option<UserInterruption>,
    pub latest_companion_thought_generation: Option<u64>,
    pub provider_usage: ProviderUsage,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ObserverExecution {
    pub id: String,
    pub started_at: String,
    pub role: ObserverExecutionRole,
    pub effort: String,
    pub attempt: u8,
    pub max_attempts: u8,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ObserverExecutionRole {
    Vision,
    Hearing,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UserInterruption {
    pub sequence: u64,
    pub occurred_at: String,
    pub observer: bool,
    pub proactive: bool,
}

// companion の emit 判断を details のデータフロー表示へ流すための眺め。永続はしない。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CompanionDecision {
    pub sequence: u64,
    pub occurred_at: String,
    pub emit: bool,
    pub message_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observation_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// 発話を実際に生成した観測の ID。消費済み観測を示す observation_ids とは別に保持し、
    /// 発言評価が発言と LLM 判断を対応付けるときの正本とする。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub utterance_observation_ids: Vec<String>,
}

/// 観測 Wake の結果。通常の `CompanionResponse` に加えて、モデル呼び出しの有無を
/// caller が判定できるようにする。`call_id` がある場合は実際の provider 呼び出しを表す。
#[derive(Debug)]
pub struct CompanionObservationResult {
    pub response: CompanionResponse,
    pub call_id: Option<String>,
    pub deferred: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeLastError {
    pub kind: RuntimeErrorKind,
    #[serde(default)]
    pub source: RuntimeErrorSource,
    pub occurred_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<ConfigValidationIssue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_ocr: Option<RuntimeAttachmentOcrFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_response: Option<RuntimeUserResponseFailure>,
    /// 応答失敗を所有する、まだ terminal ではない利用者入力。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_input_id: Option<String>,
}

impl RuntimeLastError {
    pub fn is_user_response_error(&self) -> bool {
        self.attachment_ocr.is_none()
            && (self.source == RuntimeErrorSource::UserResponse
                || self.user_response.is_some()
                || self.user_input_id.is_some())
    }

    pub fn is_conversation_user_error(&self) -> bool {
        self.is_user_response_error()
            && matches!(
                self.kind,
                RuntimeErrorKind::Provider | RuntimeErrorKind::ProviderTimeout
            )
    }

    pub fn is_attachment_error(&self) -> bool {
        self.attachment_ocr.is_some() || self.source == RuntimeErrorSource::AttachmentOcr
    }

    pub fn belongs_to_user_input(&self, input_id: &str) -> bool {
        self.user_input_id.as_deref() == Some(input_id)
            || self
                .user_response
                .as_ref()
                .is_some_and(|failure| failure.input_id == input_id)
            || self
                .attachment_ocr
                .as_ref()
                .is_some_and(|failure| failure.input_id == input_id)
    }

    pub fn terminal_user_input_id(&self) -> Option<&str> {
        self.attachment_ocr
            .as_ref()
            .filter(|failure| !failure.retryable)
            .map(|failure| failure.input_id.as_str())
            .or_else(|| {
                self.user_response
                    .as_ref()
                    .map(|failure| failure.input_id.as_str())
            })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeErrorSource {
    #[default]
    Runtime,
    UserResponse,
    AttachmentOcr,
    Observer,
    Companion,
    Config,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeUserResponseFailure {
    pub input_id: String,
    pub attempts: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<crate::provider::ProviderFailureSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeAttachmentOcrFailure {
    pub input_id: String,
    pub reason: AttachmentOcrFailureKind,
    pub attempts: u8,
    pub retryable: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeErrorKind {
    Config,
    Provider,
    ProviderTimeout,
    Persistence,
    Mailbox,
    Outbox,
    Logging,
    Serialization,
}

impl RuntimeErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Provider => "provider",
            Self::ProviderTimeout => "provider-timeout",
            Self::Persistence => "persistence",
            Self::Mailbox => "mailbox",
            Self::Outbox => "outbox",
            Self::Logging => "logging",
            Self::Serialization => "serialization",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimePhase {
    Idle,
    Observing,
    Companion,
    Stopping,
}

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("runtime が停止しています")]
    Closed,
    #[error("設定反映に伴い provider の呼び出しをキャンセルしました")]
    ConfigUpdateCancelled,
    #[error("利用者入力で観察を中断しました")]
    ObservationCancelled,
    #[error("observer が設定されていません")]
    ObserverUnavailable,
    #[error("Coo の応答処理を利用できません")]
    CompanionUnavailable,
    #[error("observer エラー: {0}")]
    Observer(#[from] ObserverError),
    #[error("companion エラー: {0}")]
    Companion(#[from] CompanionError),
    #[error("runtime 応答を受け取れませんでした")]
    ResponseDropped,
    #[error("設定更新中のため provider 操作を開始できません")]
    ProviderStartsBlocked,
    #[error("見守り対象の変更前に取得した frame です")]
    StaleWatchScope,
    #[error("runtime の設定が不正です: {0}")]
    Config(#[from] ConfigError),
    #[error("runtime の構成を作成できません: {0}")]
    Factory(String),
}

impl RuntimeError {
    pub fn mailbox_error(&self) -> Option<&MailboxError> {
        match self {
            Self::Observer(
                ObserverError::Mailbox(error) | ObserverError::Outbox(OutboxError::Mailbox(error)),
            )
            | Self::Companion(
                CompanionError::Mailbox(error)
                | CompanionError::Outbox(OutboxError::Mailbox(error)),
            ) => Some(error),
            _ => None,
        }
    }

    pub fn format_for_user(&self) -> String {
        self.format_for_locale(Locale::Ja)
    }

    pub fn format_for_locale(&self, locale: Locale) -> String {
        if locale == Locale::Ja {
            return self.to_string();
        }
        match self {
            Self::Closed => text(TextKey::RuntimeClosed, locale).to_owned(),
            Self::ConfigUpdateCancelled => {
                text(TextKey::RuntimeConfigUpdateCancelled, locale).to_owned()
            }
            Self::ObservationCancelled => {
                text(TextKey::RuntimeObservationCancelled, locale).to_owned()
            }
            Self::ObserverUnavailable => {
                text(TextKey::RuntimeObserverUnavailable, locale).to_owned()
            }
            Self::CompanionUnavailable => {
                text(TextKey::RuntimeCompanionUnavailable, locale).to_owned()
            }
            Self::ResponseDropped => text(TextKey::RuntimeResponseDropped, locale).to_owned(),
            Self::ProviderStartsBlocked => {
                text(TextKey::RuntimeProviderStartsBlocked, locale).to_owned()
            }
            Self::StaleWatchScope => text(TextKey::RuntimeStaleWatchScope, locale).to_owned(),
            Self::Observer(error) => {
                text(TextKey::RuntimeObserverError, locale).replace("{error}", &error.to_string())
            }
            Self::Companion(error) => {
                text(TextKey::RuntimeCompanionError, locale).replace("{error}", &error.to_string())
            }
            Self::Config(error) => text(TextKey::RuntimeConfigInvalid, locale)
                .replace("{error}", &error.format_for_locale(locale)),
            Self::Factory(error) => {
                let factory_detail = crate::locale::localize_factory_message(error, locale);
                let detail = if factory_detail.as_str() == error.as_str() {
                    crate::locale::localize_onboarding_message(error, locale)
                } else {
                    factory_detail
                };
                text(TextKey::RuntimeFactoryError, locale).replace("{error}", &detail)
            }
        }
    }
}

pub struct RuntimeAgents {
    pub observer: Option<ObserverAgent>,
    pub companion: Option<CompanionAgent>,
    pub memory: Option<MemoryService>,
    pub observation_delivery: ObservationDelivery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationDelivery {
    Companion,
    CallerOnly,
}

#[async_trait]
pub trait RuntimeFactory: Send + Sync {
    /// エラーは運用ログに記録するため、認証情報・環境変数の値・外部プロセスの生出力を含めない。
    async fn build(&self, config: &Config) -> Result<RuntimeAgents, String>;

    async fn build_preserving_operations(&self, config: &Config) -> Result<RuntimeAgents, String> {
        self.build(config).await
    }

    fn resolve_judge_config(&self, config: &Config) -> crate::config::JudgeConfig {
        config.judge.clone()
    }

    async fn shutdown(&self) {}
}
