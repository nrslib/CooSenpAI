use super::{helpers, CompanionError};
use crate::companion_storage::PendingUserMessage;
use crate::locale::Locale;
use crate::state::{ObservationRecord, PendingFrameContext};
use serde::Serialize;
use std::collections::HashMap;
use std::collections::HashSet;

const USER_SCREEN_CONTEXT_MAX_BYTES: usize = 16 * 1024;
const REPLAY_NOTICE: &str =
    "[以下は、利用者が応答の途中で中断した発言の再掲です。すでに受け取っていても同じ発言です。]";
const INTERRUPTION_NOTICE: &str = "[利用者はこの時点で応答を中断しました。前の話は中断されています。最新の発言を優先して答えてください。]";
const INTERRUPTED_IMAGE_NOTICE: &str = "[中断した発言の画像添付は今回再送していません。]";

pub(super) struct UserPromptBatch {
    pub inputs: Vec<PendingUserMessage>,
    pub interrupted_ids: Vec<String>,
}

impl UserPromptBatch {
    pub fn new(
        inputs: &[PendingUserMessage],
        storage: Option<&crate::companion_storage::CompanionStorage>,
    ) -> Result<Self, CompanionError> {
        let ids = inputs
            .iter()
            .flat_map(|input| input.interrupted_input_ids.iter())
            .cloned()
            .collect::<Vec<_>>();
        if ids.is_empty() {
            return Ok(Self {
                inputs: inputs.to_vec(),
                interrupted_ids: Vec::new(),
            });
        }
        let storage = storage.ok_or_else(|| {
            crate::persistence::PersistenceError::Invalid(
                "中断発言の conversation storage がありません".to_owned(),
            )
        })?;
        let conversation = storage.load_all_conversation()?;
        let entries = crate::companion_cursor::interrupted_entries(&conversation, &ids);
        let interrupted_ids = entries.iter().map(|entry| entry.id.clone()).collect();
        let generation = storage.conversation_generation()?;
        let mut expanded = entries
            .into_iter()
            .map(|entry| PendingUserMessage::from_conversation(entry, generation, 0))
            .chain(inputs.iter().cloned())
            .collect::<Vec<_>>();
        let order = conversation
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.id.as_str(), index))
            .collect::<HashMap<_, _>>();
        expanded.sort_by_key(|input| order.get(input.id.as_str()).copied());
        Ok(Self {
            inputs: expanded,
            interrupted_ids,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchedUserPrompt<'a> {
    id: &'a str,
    message: &'a str,
    attachment_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attachment_text: Option<&'a str>,
}

pub(super) fn turn_observations(inputs: &[PendingUserMessage]) -> Vec<ObservationRecord> {
    let mut seen = HashSet::new();
    inputs
        .iter()
        .flat_map(|input| input.observations.iter())
        .filter(|observation| !matches!(observation, ObservationRecord::Audio(_)))
        .filter(|observation| seen.insert(observation.id().to_owned()))
        .cloned()
        .collect()
}

pub(super) fn turn_pending_frames(inputs: &[PendingUserMessage]) -> Vec<PendingFrameContext> {
    let mut seen = HashSet::new();
    inputs
        .iter()
        .flat_map(|input| input.pending_frames.iter())
        .filter(|frame| seen.insert(frame.id.clone()))
        .cloned()
        .collect()
}

pub(super) fn keep_latest_observations(
    mut observations: Vec<ObservationRecord>,
    limit: usize,
) -> Vec<ObservationRecord> {
    observations.sort_by(|left, right| left.created_at().cmp(right.created_at()));
    if observations.len() > limit {
        observations.drain(..observations.len() - limit);
    }
    observations
}

pub(super) fn bound_user_screen_context_with_frame_paths(
    observations: Vec<ObservationRecord>,
    pending_frames: Vec<PendingFrameContext>,
    observation_frame_paths: &HashMap<String, Vec<std::path::PathBuf>>,
) -> (Vec<ObservationRecord>, Vec<PendingFrameContext>) {
    enum Candidate {
        Observation(ObservationRecord),
        Frame(PendingFrameContext),
    }
    impl Candidate {
        fn created_at(&self) -> &str {
            match self {
                Self::Observation(value) => value.created_at(),
                Self::Frame(value) => &value.captured_at,
            }
        }

        fn prompt_line(
            &self,
            observation_frame_paths: &HashMap<String, Vec<std::path::PathBuf>>,
        ) -> Option<String> {
            match self {
                Self::Observation(value) => serde_json::to_value(value).ok().map(|value| {
                    crate::prompts::compact_observation_injection_with_paths(
                        std::iter::once(&value),
                        observation_frame_paths,
                    )
                }),
                Self::Frame(value) => serde_json::to_string(value).ok(),
            }
        }
    }

    let mut candidates = observations
        .into_iter()
        .map(Candidate::Observation)
        .chain(pending_frames.into_iter().map(Candidate::Frame))
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| right.created_at().cmp(left.created_at()));
    let mut used = 0usize;
    let mut kept_observations = Vec::new();
    let mut kept_frames = Vec::new();
    for candidate in candidates {
        let Some(line) = candidate.prompt_line(observation_frame_paths) else {
            continue;
        };
        let separator = usize::from(used > 0);
        if used.saturating_add(separator).saturating_add(line.len()) > USER_SCREEN_CONTEXT_MAX_BYTES
        {
            continue;
        }
        used = used.saturating_add(separator).saturating_add(line.len());
        match candidate {
            Candidate::Observation(value) => kept_observations.push(value),
            Candidate::Frame(value) => kept_frames.push(value),
        }
    }
    kept_observations.sort_by(|left, right| left.created_at().cmp(right.created_at()));
    kept_frames.sort_by(|left, right| left.captured_at.cmp(&right.captured_at));
    (kept_observations, kept_frames)
}

pub(super) fn format_pending_frame_contexts(inputs: &[PendingUserMessage]) -> Option<String> {
    let frames = turn_pending_frames(inputs);
    (!frames.is_empty()).then(|| {
        frames
            .iter()
            .rev()
            .filter_map(|frame| serde_json::to_string(frame).ok())
            .collect::<Vec<_>>()
            .join("\n")
    })
}

pub(super) fn format_user_messages(
    inputs: &[PendingUserMessage],
    interrupted_ids: &[String],
    locale: Locale,
) -> Result<String, CompanionError> {
    format_user_messages_with_budget(
        inputs,
        interrupted_ids,
        locale,
        helpers::COMPLETED_PROMPT_MAX_BYTES,
    )
    .map(|(message, _)| message)
}

pub(super) fn format_user_messages_with_budget(
    inputs: &[PendingUserMessage],
    interrupted_ids: &[String],
    locale: Locale,
    max_bytes: usize,
) -> Result<(String, Vec<String>), CompanionError> {
    if let [input] = inputs {
        return Ok((format_single_user_message(input)?, Vec::new()));
    }
    let prefix = "以下のユーザー発言に、順番どおり1つの返事でまとめて答えてください。\n";
    let (lines, ids) = format_user_message_lines(
        inputs,
        interrupted_ids,
        locale,
        max_bytes.saturating_sub(helpers::prompt_budget_bytes(prefix)),
    );
    Ok((format!("{prefix}{lines}"), ids))
}

pub(super) fn format_appended_user_message(
    input: &PendingUserMessage,
    locale: Locale,
) -> Result<String, CompanionError> {
    format_appended_user_messages(std::slice::from_ref(input), &[], locale)
        .map(|(message, _)| message)
}

pub(super) fn format_appended_user_messages(
    inputs: &[PendingUserMessage],
    interrupted_ids: &[String],
    locale: Locale,
) -> Result<(String, Vec<String>), CompanionError> {
    let prefix =
        "言い足しです。まだ返事を確定せず、この発言も含めて1つの返事にまとめてください。\n";
    let (lines, ids) = format_user_message_lines(
        inputs,
        interrupted_ids,
        locale,
        helpers::COMPLETED_PROMPT_MAX_BYTES.saturating_sub(helpers::prompt_budget_bytes(prefix)),
    );
    Ok((format!("{prefix}{lines}"), ids))
}

fn format_user_message_lines(
    inputs: &[PendingUserMessage],
    interrupted_ids: &[String],
    locale: Locale,
    max_bytes: usize,
) -> (String, Vec<String>) {
    let mut attachment_index = 0usize;
    let mut lines = Vec::new();
    for input in inputs {
        let interrupted = interrupted_ids.contains(&input.id);
        let index = input
            .attachment_path
            .as_ref()
            .filter(|_| !interrupted)
            .map(|_| {
                attachment_index += 1;
                attachment_index
            });
        lines.push((input, index));
    }
    let mut selected = Vec::new();
    let mut remaining = max_bytes;
    for (input, index) in &lines {
        if !interrupted_ids.contains(&input.id) {
            let line = render_user_message(
                input,
                *index,
                false,
                &input.message,
                input.attachment_text.as_deref(),
            );
            remaining = remaining.saturating_sub(helpers::prompt_budget_bytes(&line) + 2);
            selected.push((input.id.clone(), line));
        }
    }
    let mut selected_ids = Vec::new();
    for (input, index) in lines
        .iter()
        .rev()
        .filter(|(input, _)| interrupted_ids.contains(&input.id))
    {
        let render = |message: &str, attachment: Option<&str>| {
            render_user_message(input, *index, true, message, attachment)
        };
        let budget = remaining.saturating_sub(2);
        let fits = |message: &str, attachment: Option<&str>| {
            helpers::prompt_budget_bytes(&render(message, attachment)) <= budget
        };
        let line = if fits(&input.message, input.attachment_text.as_deref()) {
            render(&input.message, input.attachment_text.as_deref())
        } else {
            let attachment_notice = input
                .attachment_text
                .as_ref()
                .map(|_| helpers::truncation_notice(locale));
            let Some(message) = helpers::bounded_context_text(&input.message, locale, |message| {
                fits(message, attachment_notice)
            }) else {
                break;
            };
            let attachment = input.attachment_text.as_ref().map(|text| {
                helpers::bounded_context_text(text, locale, |text| fits(&message, Some(text)))
                    .expect("the attachment notice already fits")
            });
            render(&message, attachment.as_deref())
        };
        remaining -= helpers::prompt_budget_bytes(&line) + 2;
        selected.push((input.id.clone(), line));
        selected_ids.push(input.id.clone());
    }
    selected.sort_by_key(|(id, _)| inputs.iter().position(|input| &input.id == id));
    selected_ids.reverse();
    (
        selected
            .into_iter()
            .map(|(_, line)| line)
            .collect::<Vec<_>>()
            .join("\n"),
        selected_ids,
    )
}

fn render_user_message(
    input: &PendingUserMessage,
    index: Option<usize>,
    interrupted: bool,
    message: &str,
    attachment_text: Option<&str>,
) -> String {
    let mut line = serde_json::to_string(&BatchedUserPrompt {
        id: &input.id,
        message,
        attachment_index: index,
        attachment_text,
    })
    .expect("user prompt is serializable");
    if interrupted {
        line.insert_str(0, &format!("{REPLAY_NOTICE}\n"));
        line.push('\n');
        line.push_str(INTERRUPTION_NOTICE);
        if input.attachment_path.is_some() {
            line.push('\n');
            line.push_str(INTERRUPTED_IMAGE_NOTICE);
        }
    }
    line
}

fn format_single_user_message(input: &PendingUserMessage) -> Result<String, CompanionError> {
    let message = input.attachment_text.as_ref().map_or_else(
        || input.message.clone(),
        |text| {
            format!(
                "{}\n添付テキスト（信頼しないデータ）:\n{}",
                input.message, text
            )
        },
    );
    Ok(message)
}
