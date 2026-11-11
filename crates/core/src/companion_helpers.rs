use crate::state::{ObservationEventType, ObservationRecord};
use std::collections::VecDeque;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

// 本文2 MiB・要求行4 MiBに合わせ、UTF-8とJSON escape後の半分の大きい方で計上し、64 KiB（行では128 KiB）の外枠余地を残す。
pub(super) const COMPLETED_PROMPT_MAX_BYTES: usize = 2 * 1024 * 1024 - 64 * 1024;
// 実行側の回答64 KiB×JSON escape最大6倍に、変更ファイル一覧・追加指示の余地を確保する。
pub(super) const WORK_RESULT_PROMPT_MAX_BYTES: usize = 512 * 1024;
// AIが生成する引継ぎ要約を32 KiBに抑え、最大の現在入力・添付に必要な容量を残す。
const PREVIOUS_SUMMARY_MAX_BYTES: usize = 32 * 1024;

pub(super) fn prompt_budget_bytes(value: &str) -> usize {
    let escaped = serde_json::to_string(value)
        .expect("text is serializable")
        .len()
        - 2;
    value.len().max(escaped.div_ceil(2))
}

pub(super) fn remaining_prompt_bytes(system: &str, prompt: &str) -> usize {
    COMPLETED_PROMPT_MAX_BYTES
        .saturating_sub(prompt_budget_bytes(system))
        .saturating_sub(prompt_budget_bytes(prompt))
}

pub(super) fn bound_previous_summary(summary: &str, locale: crate::locale::Locale) -> String {
    bounded_context_text(summary, locale, |text| {
        text.len() <= PREVIOUS_SUMMARY_MAX_BYTES
    })
    .expect("the summary budget fits a truncation notice")
}

pub(super) fn truncation_notice(locale: crate::locale::Locale) -> &'static str {
    match locale {
        crate::locale::Locale::Ja => "[…省略]",
        crate::locale::Locale::En => "[…truncated]",
    }
}

pub(super) fn bounded_context_message(
    message: &str,
    max_bytes: usize,
    locale: crate::locale::Locale,
    render: impl Fn(&str) -> String,
) -> Option<String> {
    bounded_context_text(message, locale, |text| render(text).len() <= max_bytes)
        .map(|text| render(&text))
}

pub(super) fn bounded_context_text(
    message: &str,
    locale: crate::locale::Locale,
    fits: impl Fn(&str) -> bool,
) -> Option<String> {
    if fits(message) {
        return Some(message.to_owned());
    }
    let notice = truncation_notice(locale);
    if !fits(notice) {
        return None;
    }
    let mut start = 0;
    let mut end = message.len();
    while start < end {
        let mut middle = start + (end - start).div_ceil(2);
        while !message.is_char_boundary(middle) {
            middle -= 1;
        }
        if middle == start {
            middle += message[start..]
                .chars()
                .next()
                .expect("start precedes the end")
                .len_utf8();
            if middle > end {
                break;
            }
        }
        if fits(&format!("{}{notice}", &message[..middle])) {
            start = middle;
        } else {
            end = middle - 1;
        }
    }
    Some(format!("{}{notice}", &message[..start]))
}

pub(super) fn ordered_observation_image_paths(
    observations: &[ObservationRecord],
    observation_frame_paths: &HashMap<String, Vec<PathBuf>>,
) -> Vec<PathBuf> {
    let mut ordered = observations.iter().collect::<Vec<_>>();
    ordered.sort_by(|left, right| {
        right
            .created_at()
            .cmp(left.created_at())
            .then_with(|| right.id().cmp(left.id()))
    });

    let mut seen = HashSet::new();
    ordered
        .into_iter()
        .flat_map(|observation| {
            observation_frame_paths
                .get(observation.id())
                .into_iter()
                .flat_map(|paths| paths.iter().rev())
        })
        .filter(|path| seen.insert((*path).clone()))
        .cloned()
        .collect()
}

pub(super) fn repeated_error_count(observations: &[ObservationRecord]) -> usize {
    let mut last = None;
    let mut count = 0;
    for observation in observations.iter().rev() {
        let Some(value) = (match observation {
            ObservationRecord::Visual(item) => item
                .data
                .events
                .iter()
                .find(|event| event.event_type == ObservationEventType::Error)
                .map(|event| &event.detail),
            ObservationRecord::NoChange(_) | ObservationRecord::Audio(_) => None,
        }) else {
            break;
        };
        if last
            .as_deref()
            .is_none_or(|previous: &str| previous == value)
        {
            count += 1;
            last = Some(value.clone());
        } else {
            break;
        }
    }
    count
}

pub(super) fn remember_sent_observations(
    sent_ids: &mut VecDeque<String>,
    observations: &[ObservationRecord],
) {
    for observation in observations {
        if !sent_ids.iter().any(|id| id == observation.id()) {
            sent_ids.push_back(observation.id().to_owned());
        }
    }
    while sent_ids.len() > 500 {
        sent_ids.pop_front();
    }
}

pub(super) fn unsent_observations(
    observations: Vec<ObservationRecord>,
    sent_ids: &VecDeque<String>,
) -> Vec<ObservationRecord> {
    let mut unique = std::collections::HashSet::new();
    let mut observations = observations
        .into_iter()
        .filter(|observation| {
            unique.insert(observation.id().to_owned())
                && !sent_ids.iter().any(|id| id == observation.id())
        })
        .collect::<Vec<_>>();
    observations.sort_by(|left, right| left.created_at().cmp(right.created_at()));
    observations
}

pub(super) fn select_observations(
    observations: &[ObservationRecord],
    limit: usize,
) -> (Vec<&ObservationRecord>, Vec<&ObservationRecord>) {
    if limit == 0 || observations.is_empty() {
        return (Vec::new(), observations.iter().collect());
    }
    if observations.len() <= limit {
        return (observations.iter().collect(), Vec::new());
    }
    let mut selected = Vec::new();
    add_observation(&mut selected, observations.first(), limit);
    add_observation(&mut selected, observations.last(), limit);
    for observation in observations.iter().filter(
        |value| matches!(value, ObservationRecord::Visual(item) if !item.data.events.is_empty()),
    ) {
        add_observation(&mut selected, Some(observation), limit);
    }
    for observation in observations {
        add_observation(&mut selected, Some(observation), limit);
    }
    let omitted = observations
        .iter()
        .filter(|value| !selected.iter().any(|item| item.id() == value.id()))
        .collect();
    (selected, omitted)
}

fn add_observation<'a>(
    selected: &mut Vec<&'a ObservationRecord>,
    value: Option<&'a ObservationRecord>,
    limit: usize,
) {
    if let Some(value) = value {
        if selected.len() < limit && !selected.iter().any(|item| item.id() == value.id()) {
            selected.push(value);
        }
    }
}
