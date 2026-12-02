use super::tutorial_state::PreparedConfigRuntime;
use super::*;
use crate::config_update::{ConfigUpdateCoordinator, ConfigUpdateOutcome};
use coosenpai_core::config::audio_config_is_only_difference;
use coosenpai_core::config::work_config_is_only_difference;
use coosenpai_core::locale::{text, Locale, TextKey};

impl DesktopState {
    pub(super) async fn update_config_with_raw<F>(
        self: &Arc<Self>,
        permit: &crate::command_guard::CommandContext,
        update: F,
        staged_avatar: Option<crate::avatar::StagedAvatar>,
        expected_revision: Option<u64>,
    ) -> Result<ConfigUpdateOutcome, ConfigCommitError>
    where
        F: FnOnce(Config) -> Result<Config, coosenpai_core::config::ConfigError>,
    {
        if permit.command() == crate::command_guard::DesktopCommand::ConfigAudioUpdate {
            return self
                .update_audio_config_with_raw(update, expected_revision)
                .await;
        }
        // 通常設定の大きな Future を音声操作や呼び出し元のスタックへ持ち回らない。
        Box::pin(self.update_config_transaction(permit, update, staged_avatar, expected_revision))
            .await
    }

    async fn update_config_transaction<F>(
        self: &Arc<Self>,
        permit: &crate::command_guard::CommandContext,
        update: F,
        mut staged_avatar: Option<crate::avatar::StagedAvatar>,
        expected_revision: Option<u64>,
    ) -> Result<ConfigUpdateOutcome, ConfigCommitError>
    where
        F: FnOnce(Config) -> Result<Config, coosenpai_core::config::ConfigError>,
    {
        let transaction = self.config_update.begin().await;
        transaction.ensure_expected_revision(expected_revision)?;
        let shortcut_version = transaction.base_revision.saturating_add(1);
        let previous = self.runtime.config();
        let avatar_updated = staged_avatar.is_some();
        let normal_mode =
            self.onboarding_policy_phase().await == crate::command_guard::OnboardingPhase::Normal;
        let guarded_update = move |current: Config| {
            let next = update(current.clone())?;
            crate::commands_config::validate_work_config_change(&current, &next, normal_mode)?;
            Ok(next)
        };
        let prepared = match prepare_config_update(
            &self.paths,
            &self.runtime,
            &previous,
            guarded_update,
            expected_revision,
        ) {
            Ok(persisted) => persisted,
            Err(error @ coosenpai_core::config::ConfigError::RevisionConflict { actual, .. }) => {
                self.config_update.observe_config_revision(actual);
                return Err(error.into());
            }
            Err(error) => return Err(error.into()),
        };
        let persisted_before = prepared.previous.clone();
        let requested = prepared.requested.clone();
        let staged = prepared.staged.clone();
        let mut provider_start_gate = prepared.provider_start_gate;
        let persona_notice = persona_change_notice(
            &persisted_before,
            &staged,
            Locale::from_config(&staged.ui.language),
        );
        let work_mode_only = work_config_is_only_difference(&persisted_before, &staged);
        let watch_enabled_is_only_difference =
            watch_enabled_is_only_difference(&persisted_before, &staged);
        let inactive_allowlist_is_only_difference =
            persisted_before.inactive_allowlist_is_only_difference(&staged);
        let keymap_only = only_keymap_difference(&persisted_before, &requested);
        let audio_only = audio_config_is_only_difference(&persisted_before, &requested);
        let requires_factory = !work_mode_only
            && !watch_enabled_is_only_difference
            && !inactive_allowlist_is_only_difference
            && !keymap_only
            && !audio_only;
        // この permit だけは、構築中も別の音声 intent を保存・反映できる。
        let provider_update =
            permit.command() == crate::command_guard::DesktopCommand::ConfigProviderUpdate;
        let prepared_runtime = if requires_factory && !provider_update {
            Some(
                PreparedConfigRuntime::prepare(
                    &self.runtime,
                    &self.factory,
                    &self.tutorial,
                    &staged,
                    persona_notice.clone(),
                )
                .await?,
            )
        } else {
            None
        };
        let _voice_start = if previous.voice_output != requested.voice_output {
            let gate = self.voice_output.start_gate.lock().await;
            self.voice_output.stop().await;
            Some(gate)
        } else {
            None
        };
        let shortcut_result = crate::capture::sync_shortcuts(
            self,
            crate::capture::ShortcutBindings::from_config(&requested),
            shortcut_version,
        )
        .await;
        let (config, mut issues) = match shortcut_result {
            Ok(()) => (requested.clone(), Vec::new()),
            Err(message) => (staged.clone(), vec![keymap_issue(message)]),
        };
        let watch_scope_changed = persisted_before.watch_capture_scope_changed(&config);
        let saved = match save_config_candidate_with_watch_scope(
            &self.paths,
            &self.runtime,
            &persisted_before,
            &config,
            &mut staged_avatar,
        ) {
            Ok(saved) => saved,
            Err(error) => {
                restore_shortcuts_after_failed_commit(self, &persisted_before, shortcut_version)
                    .await;
                if let coosenpai_core::config::ConfigError::RevisionConflict { actual, .. } = error
                {
                    self.config_update.observe_config_revision(actual);
                }
                return Err(error.into());
            }
        };
        let config = saved.config;
        let rollback_base = saved.previous;
        let inactive_allowlist_save = rollback_base.inactive_allowlist_is_only_difference(&config);
        if provider_update {
            self.work.approvals.set_mode(config.work.approval_mode);
            self.work.set_roots(config.work.allowed_roots.clone());
        }
        self.config_update.observe_config_revision(config.revision);
        cancel_audio_before_config_saved(
            Self::audio_session_needs_stop(&persisted_before, &config),
            self.cancel_audio(),
            async {
                self.publish_event(crate::snapshot_presenter::SnapshotEvent::ConfigSaved(
                    config.clone(),
                ))
                .await;
            },
        )
        .await;
        if let Some(error) = saved.avatar_cleanup_error.as_deref() {
            let _ = self.logger.write(
                "WARN",
                &format!("アバター旧ファイルの cleanup に失敗しました: {error}"),
            );
        }
        let language_changed = persisted_before.ui.language != config.ui.language;
        let bubble_stack_changed = persisted_before.bubble.max_stack != config.bubble.max_stack;
        let bubble_appearance_changed = bubble_appearance_changed(&persisted_before, &config);
        let watch_was_running = self.snapshot().await.observer_running;
        let config_update = if requires_factory {
            async {
                let prepared_runtime = match prepared_runtime {
                    Some(prepared_runtime) => prepared_runtime,
                    None => {
                        PreparedConfigRuntime::prepare(
                            &self.runtime,
                            &self.factory,
                            &self.tutorial,
                            &config,
                            persona_notice,
                        )
                        .await?
                    }
                };
                prepared_runtime
                    .apply(&self.runtime, &self.tutorial, config.clone())
                    .await
            }
            .await
        } else if audio_only {
            self.runtime
                .update_audio_config(config.audio.clone(), config.revision)
                .await
                .map(|_| ())
                .map_err(ConfigCommitError::Runtime)
        } else {
            self.runtime
                .update_config_without_factory(config.clone())
                .await
                .map(|_| ())
                .map_err(ConfigCommitError::Runtime)
        };
        if let Err(error) = config_update {
            if !provider_update {
                rollback_after_runtime_failure(self, &rollback_base, &config, shortcut_version)
                    .await;
            } else if let Some(avatar) = staged_avatar.as_mut() {
                if let Err(error) = avatar.finalize() {
                    let _ = self.logger.write(
                        "WARN",
                        &format!("アバター旧ファイルの cleanup に失敗しました: {error}"),
                    );
                }
            }
            self.runtime
                .enter_degraded(config_commit_last_error_for_locale(
                    &error,
                    Locale::from_config(&persisted_before.ui.language),
                ))
                .await?;
            self.finish_config_degraded_state(&error).await;
            transaction.commit_config(self.config_update.current_revision())?;
            return Err(error);
        }
        let config = self.runtime.config();
        if !provider_update {
            self.work.approvals.set_mode(config.work.approval_mode);
            self.work.set_roots(config.work.allowed_roots.clone());
        }
        if watch_scope_changed && watch_was_running {
            self.stop_watch_internal(false).await;
        }
        if let Some(gate) = provider_start_gate.take() {
            gate.release();
        }
        if let Some(avatar) = staged_avatar.as_mut() {
            if let Err(error) = avatar.finalize() {
                let _ = self.logger.write(
                    "WARN",
                    &format!("アバター旧ファイルの cleanup に失敗しました: {error}"),
                );
            }
        }
        if inactive_allowlist_save {
            transaction.commit_inactive_allowlist_config(config.revision)?;
        } else {
            transaction.commit_config_while_holding(config.revision)?;
        }
        self.hearing
            .reset_restart_attempts_if_disabled(&config.audio)
            .await;
        if watch_enabled_is_only_difference || work_mode_only || audio_only {
            self.publish_event(crate::snapshot_presenter::SnapshotEvent::ConfigSaved(
                config.clone(),
            ))
            .await;
            self.activate_runtime();
            if avatar_updated {
                self.refresh_avatar_image().await;
            }
            if avatar_updated || language_changed {
                crate::bubbles::sync_window(self).await.map_err(|error| {
                    ConfigCommitError::Runtime(RuntimeError::Factory(error.to_string()))
                })?;
            }
            return Ok(ConfigUpdateOutcome { config, issues });
        }
        record_companion_model_history(
            &self.paths,
            &persisted_before,
            &config,
            self.logger.as_ref(),
        )
        .await;
        if persisted_before.app.launch_at_login != config.app.launch_at_login {
            if let Err(message) = self.sync_launch_at_login(config.app.launch_at_login) {
                issues.push(coosenpai_core::config::ConfigValidationIssue {
                    path: "app.launchAtLogin".to_owned(),
                    message: text(
                        TextKey::LaunchAtLoginSyncFailed,
                        Locale::from_config(&config.ui.language),
                    )
                    .replace("{error}", &message),
                });
            }
        }
        self.publish_event(crate::snapshot_presenter::SnapshotEvent::ConfigLoaded(
            config.clone(),
        ))
        .await;
        if avatar_updated {
            self.refresh_avatar_image().await;
        }
        if !config.ui.thought_bubble {
            self.clear_pending_thought_bubble().await;
        }
        if !config.ui.thought_bubble {
            crate::bubbles::mutate_checked(
                &self.ui,
                crate::bubbles::BubbleMutation::ClearThoughtBubbles,
            )
            .await
            .map_err(|error| ConfigCommitError::Runtime(RuntimeError::Factory(error)))?;
        }
        if bubble_stack_changed {
            crate::bubbles::mutate_checked(
                &self.ui,
                crate::bubbles::BubbleMutation::SetMaxStack(config.bubble.max_stack),
            )
            .await
            .map_err(|error| ConfigCommitError::Runtime(RuntimeError::Factory(error)))?;
        }
        if avatar_updated || language_changed || bubble_appearance_changed {
            crate::bubbles::sync_window(self).await.map_err(|error| {
                ConfigCommitError::Runtime(RuntimeError::Factory(error.to_string()))
            })?;
        }
        self.refresh_debug().await;
        self.activate_runtime();
        if watch_scope_changed && watch_was_running {
            if let Err(error) = self.start_watch(permit).await {
                let error = ConfigCommitError::Runtime(RuntimeError::Factory(error.to_string()));
                if !provider_update {
                    rollback_after_runtime_failure(self, &rollback_base, &config, shortcut_version)
                        .await;
                    self.config_update
                        .record_watch_invalidation(self.config_update.current_revision());
                }
                self.runtime
                    .enter_degraded(config_commit_last_error_for_locale(
                        &error,
                        Locale::from_config(&persisted_before.ui.language),
                    ))
                    .await?;
                self.finish_config_degraded_state(&error).await;
                return Err(error);
            }
        }
        Ok(ConfigUpdateOutcome { config, issues })
    }

    async fn update_audio_config_with_raw<F>(
        self: &Arc<Self>,
        update: F,
        expected_revision: Option<u64>,
    ) -> Result<ConfigUpdateOutcome, ConfigCommitError>
    where
        F: FnOnce(Config) -> Result<Config, coosenpai_core::config::ConfigError>,
    {
        let _audio = self.config_update.audio.lock().await;
        let recovery = self.runtime.config();
        let (config, stop_session) = coosenpai_core::config::patch_config_before_save_if_revision(
            &self.paths,
            Some(&recovery),
            expected_revision,
            |current| {
                let next = update(current.clone())?;
                if !audio_config_is_only_difference(&current, &next) {
                    return Err(coosenpai_core::config::ConfigError::Validation(vec![
                        coosenpai_core::config::ConfigValidationIssue {
                            path: "audio".to_owned(),
                            message: "音声専用の更新で他の設定は変更できません".to_owned(),
                        },
                    ]));
                }
                Ok(next)
            },
            |previous, next| Ok(Self::audio_session_needs_stop(previous, next)),
        )?;
        self.config_update.observe_config_revision(config.revision);
        if stop_session {
            self.cancel_audio().await;
        }
        let applied = self
            .runtime
            .update_audio_config(config.audio.clone(), config.revision)
            .await;
        self.publish_event(crate::snapshot_presenter::SnapshotEvent::ConfigSaved(
            config.clone(),
        ))
        .await;
        applied?;
        self.hearing
            .reset_restart_attempts_if_disabled(&config.audio)
            .await;
        self.config_update
            .record_watch_invalidation(config.revision);
        self.activate_runtime();
        Ok(ConfigUpdateOutcome {
            config,
            issues: Vec::new(),
        })
    }

    pub(super) async fn reload_persona_raw(&self) -> Result<(), ConfigCommitError> {
        let transaction = self.config_update.begin().await;
        if !self.runtime_active.load(Ordering::Acquire) {
            return Err(ConfigCommitError::Runtime(RuntimeError::Factory(
                text(
                    TextKey::WatchConfigInvalid,
                    Locale::from_config(&self.runtime_config().ui.language),
                )
                .to_owned(),
            )));
        }
        let config = self.runtime.config();
        apply_runtime_persona(
            &self.runtime,
            &self.factory,
            &self.tutorial,
            config.clone(),
            None,
        )
        .await?;
        self.publish_event(crate::snapshot_presenter::SnapshotEvent::ConfigLoaded(
            config,
        ))
        .await;
        transaction.commit()?;
        Ok(())
    }

    pub(super) async fn switch_persona_raw(
        self: &Arc<Self>,
        persona: String,
        persona_saved: bool,
    ) -> Result<Config, ConfigCommitError> {
        let selection = if persona_saved {
            PersonaSelection::Saved
        } else {
            PersonaSelection::Normal
        };
        self.switch_persona(persona, selection).await
    }

    pub(super) async fn switch_persona_during_setup_raw(
        self: &Arc<Self>,
        persona: String,
    ) -> Result<Config, ConfigCommitError> {
        self.switch_persona(persona, PersonaSelection::Setup).await
    }

    async fn switch_persona(
        &self,
        persona: String,
        selection: PersonaSelection,
    ) -> Result<Config, ConfigCommitError> {
        let transaction = self.config_update.begin().await;
        if selection != PersonaSelection::Setup && !self.runtime_active.load(Ordering::Acquire) {
            return Err(ConfigCommitError::Runtime(RuntimeError::Factory(
                text(
                    TextKey::WatchConfigInvalid,
                    Locale::from_config(&self.runtime_config().ui.language),
                )
                .to_owned(),
            )));
        }
        let config = match commit_runtime_persona_selection(
            &self.runtime,
            &self.factory,
            &self.tutorial,
            &self.paths,
            &self.config_update,
            persona,
            selection,
        )
        .await
        {
            Err(error @ ConfigCommitError::Runtime(_)) => {
                let locale = Locale::from_config(&self.runtime.config().ui.language);
                self.runtime
                    .enter_degraded(config_commit_last_error_for_locale(&error, locale))
                    .await?;
                self.finish_config_degraded_state(&error).await;
                return Err(error);
            }
            result => result?,
        };
        transaction.commit_config(config.revision)?;
        self.publish_event(crate::snapshot_presenter::SnapshotEvent::ConfigLoaded(
            config.clone(),
        ))
        .await;
        Ok(config)
    }

    async fn finish_config_degraded_state(&self, error: &ConfigCommitError) {
        let locale = Locale::from_config(&self.runtime_config().ui.language);
        let last_error = config_commit_last_error_for_locale(error, locale);
        self.deactivate_runtime().await;
        self.stop_watch_internal(true).await;
        self.publish_event(crate::snapshot_presenter::SnapshotEvent::CompanionFailed(
            last_error,
        ))
        .await;
    }

}

pub(crate) async fn cancel_audio_before_config_saved(
    stop_required: bool,
    cancel: impl std::future::Future<Output = ()>,
    publish: impl std::future::Future<Output = ()>,
) {
    if stop_required {
        cancel.await;
    }
    publish.await;
}

async fn record_companion_model_history(
    paths: &ConfigPaths,
    previous: &Config,
    next: &Config,
    logger: &dyn RuntimeLogger,
) {
    if previous.companion.provider == next.companion.provider
        && previous.companion.model == next.companion.model
    {
        return;
    }
    if let Err(error) = crate::model_catalog::record_companion_selection(
        paths,
        &next.companion.provider,
        &next.companion.model,
    )
    .await
    {
        let _ = logger.write(
            "DEBUG",
            &format!("companion のモデル使用履歴を保存できませんでした: reason={error}"),
        );
    }
}

fn keymap_issue(message: String) -> coosenpai_core::config::ConfigValidationIssue {
    coosenpai_core::config::ConfigValidationIssue {
        path: "keymap".to_owned(),
        message,
    }
}

struct PreparedConfigUpdate {
    previous: Config,
    staged: Config,
    requested: Config,
    provider_start_gate: Option<coosenpai_core::runtime::ProviderStartGate>,
}

pub(crate) struct SavedConfig {
    config: Config,
    previous: Config,
    avatar_cleanup_error: Option<String>,
}

fn prepare_config_update<F>(
    paths: &ConfigPaths,
    runtime: &RuntimeHandle,
    recovery: &Config,
    update: F,
    expected_revision: Option<u64>,
) -> Result<PreparedConfigUpdate, coosenpai_core::config::ConfigError>
where
    F: FnOnce(Config) -> Result<Config, coosenpai_core::config::ConfigError>,
{
    let (previous, requested) = coosenpai_core::config::prepare_config_update(
        paths,
        Some(recovery),
        expected_revision,
        update,
    )?;
    let staged = stage_without_keymap(&requested, &previous);
    let provider_start_gate = runtime.block_provider_starts_for_config_change(&staged);
    Ok(PreparedConfigUpdate {
        previous,
        staged,
        requested,
        provider_start_gate,
    })
}

fn save_config_candidate(
    paths: &ConfigPaths,
    previous: &Config,
    candidate: &Config,
    staged_avatar: &mut Option<crate::avatar::StagedAvatar>,
) -> Result<SavedConfig, coosenpai_core::config::ConfigError> {
    let mut cleanup_errors = Vec::new();
    if let Err(error) = crate::avatar::cleanup_stale_files(paths) {
        cleanup_errors.push(format!("保存前: {error}"));
    }
    if let Some(avatar) = staged_avatar.as_mut() {
        avatar
            .install()
            .map_err(coosenpai_core::config::ConfigError::Io)?;
    }
    let (config, previous) = save_config_preserving_audio(paths, previous, candidate)?;
    Ok(SavedConfig {
        config,
        previous,
        avatar_cleanup_error: (!cleanup_errors.is_empty()).then(|| cleanup_errors.join("; ")),
    })
}

pub(crate) fn save_config_candidate_with_watch_scope(
    paths: &ConfigPaths,
    runtime: &RuntimeHandle,
    previous: &Config,
    candidate: &Config,
    staged_avatar: &mut Option<crate::avatar::StagedAvatar>,
) -> Result<SavedConfig, coosenpai_core::config::ConfigError> {
    let allowlist_scope_changed = previous
        .capture
        .allowlist
        .effective_scope_changed(&candidate.capture.allowlist);
    if allowlist_scope_changed {
        runtime.invalidate_watch_scope();
    }
    let saved = save_config_candidate(paths, previous, candidate, staged_avatar)?;
    if !allowlist_scope_changed && previous.watch_capture_scope_changed(&saved.config) {
        runtime.invalidate_watch_scope();
    }
    Ok(saved)
}

fn save_config_preserving_audio(
    paths: &ConfigPaths,
    previous: &Config,
    candidate: &Config,
) -> Result<(Config, Config), coosenpai_core::config::ConfigError> {
    coosenpai_core::config::patch_config_before_save_if_revision(
        paths,
        Some(previous),
        None,
        |current| {
            if current.revision < previous.revision
                || !audio_config_is_only_difference(previous, &current)
            {
                return Err(coosenpai_core::config::ConfigError::RevisionConflict {
                    expected: previous.revision,
                    actual: current.revision,
                });
            }
            let mut config = candidate.clone();
            if current.revision > previous.revision {
                config.audio = current.audio;
            }
            Ok(config)
        },
        |current, _| Ok(current.clone()),
    )
}

async fn restore_shortcuts_after_failed_commit(
    state: &DesktopState,
    previous: &Config,
    shortcut_version: u64,
) {
    if let Err(error) = crate::capture::sync_shortcuts(
        state,
        crate::capture::ShortcutBindings::from_config(previous),
        shortcut_version,
    )
    .await
    {
        let _ = state.logger.write(
            "WARN",
            &format!("設定保存失敗後のショートカット復元に失敗しました: {error}"),
        );
    }
}

async fn rollback_after_runtime_failure(
    state: &DesktopState,
    previous: &Config,
    committed: &Config,
    shortcut_version: u64,
) {
    restore_shortcuts_after_failed_commit(state, previous, shortcut_version).await;
    match rollback_config_file(&state.paths, &state.config_update, previous, committed) {
        Ok(rollback) => {
            let runtime_update =
                restore_runtime_config(&state.runtime, &state.factory, &rollback).await;
            if let Err(error) = runtime_update {
                let _ = state.logger.write(
                    "WARN",
                    &format!("runtime の設定復元に失敗しました: {error}"),
                );
            }
            state
                .publish_event(crate::snapshot_presenter::SnapshotEvent::ConfigSaved(
                    rollback,
                ))
                .await;
        }
        Err(error) => {
            let _ = state.logger.write(
                "WARN",
                &format!("設定ファイルの rollback に失敗しました: {error}"),
            );
        }
    }
}

fn rollback_config_file(
    paths: &ConfigPaths,
    config_update: &ConfigUpdateCoordinator,
    previous: &Config,
    committed: &Config,
) -> Result<Config, coosenpai_core::config::ConfigError> {
    let (rollback, _) = save_config_preserving_audio(paths, committed, previous)?;
    config_update.observe_config_revision(rollback.revision);
    Ok(rollback)
}

async fn restore_runtime_config(
    runtime: &RuntimeHandle,
    factory: &DesktopRuntimeFactory,
    rollback: &Config,
) -> Result<(), String> {
    factory
        .prepare_connectome_resolution(rollback.clone())
        .await
        .map_err(str::to_owned)?;
    runtime
        .update_config_without_factory(rollback.clone())
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn stage_without_keymap(requested: &Config, previous: &Config) -> Config {
    let mut staged = requested.clone();
    staged.keymap = previous.keymap.clone();
    staged
}

fn watch_enabled_is_only_difference(current: &Config, next: &Config) -> bool {
    let mut current_without_intent = current.clone();
    let mut next_without_intent = next.clone();
    current_without_intent.revision = next_without_intent.revision;
    current_without_intent.watch.enabled = false;
    next_without_intent.watch.enabled = false;
    current_without_intent == next_without_intent
}

fn only_keymap_difference(current: &Config, next: &Config) -> bool {
    let mut current_without_keymap = current.clone();
    current_without_keymap.keymap = next.keymap.clone();
    current_without_keymap.revision = next.revision;
    current_without_keymap == *next
}

fn bubble_appearance_changed(previous: &Config, next: &Config) -> bool {
    previous.ui.theme != next.ui.theme
        || previous.ui.font != next.ui.font
        || previous.ui.avatar_color != next.ui.avatar_color
        || previous.ui.avatar_path != next.ui.avatar_path
        || previous.bubble.position != next.bubble.position
        || previous.bubble.display != next.bubble.display
}

fn persona_change_notice(previous: &Config, next: &Config, locale: Locale) -> Option<String> {
    (previous.companion.persona != next.companion.persona).then(|| {
        text(TextKey::PersonaChangedNotice, locale)
            .replace("{previous}", &previous.companion.persona)
            .replace("{next}", &next.companion.persona)
    })
}

async fn apply_runtime_persona(
    runtime: &RuntimeHandle,
    factory: &DesktopRuntimeFactory,
    tutorial: &Mutex<crate::tutorial::TutorialController>,
    config: Config,
    notice: Option<String>,
) -> Result<(), ConfigCommitError> {
    PreparedConfigRuntime::prepare(runtime, factory, tutorial, &config, notice)
        .await?
        .apply(runtime, tutorial, config)
        .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PersonaSelection {
    Normal,
    Saved,
    Setup,
}

async fn commit_runtime_persona_selection(
    runtime: &RuntimeHandle,
    factory: &DesktopRuntimeFactory,
    tutorial: &Mutex<crate::tutorial::TutorialController>,
    paths: &ConfigPaths,
    config_update: &ConfigUpdateCoordinator,
    persona: String,
    selection: PersonaSelection,
) -> Result<Config, ConfigCommitError> {
    let current = runtime.config();
    let (previous, candidate) = coosenpai_core::config::prepare_config_update(
        paths,
        Some(&current),
        None,
        |mut config| {
            config.companion.persona = persona;
            Ok(config)
        },
    )?;
    let mut comparable = current.clone();
    comparable.revision = candidate.revision;
    let prepared = if selection == PersonaSelection::Saved || comparable != candidate {
        let notice = (selection != PersonaSelection::Setup)
            .then(|| {
                persona_change_notice(
                    &current,
                    &candidate,
                    Locale::from_config(&candidate.ui.language),
                )
            })
            .flatten();
        Some(PreparedConfigRuntime::prepare(runtime, factory, tutorial, &candidate, notice).await?)
    } else {
        None
    };
    let (config, rollback_base) = save_config_preserving_audio(paths, &previous, &candidate)?;
    config_update.observe_config_revision(config.revision);
    let applied = match prepared {
        Some(prepared) => prepared.apply(runtime, tutorial, config.clone()).await,
        None => runtime
            .update_config_without_factory(config.clone())
            .await
            .map(|_| ())
            .map_err(ConfigCommitError::Runtime),
    };
    if let Err(error) = applied {
        let rollback = async {
            let rollback = rollback_config_file(paths, config_update, &rollback_base, &config)
                .map_err(|error| error.to_string())?;
            restore_runtime_config(runtime, factory, &rollback).await
        }
        .await;
        return match rollback {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(RuntimeError::Factory(format!(
                "人格設定の適用に失敗しました ({error})。設定の復元に失敗しました ({rollback_error})"
            )).into()),
        };
    }
    Ok(config)
}

pub(crate) fn config_commit_last_error_for_locale(
    error: &ConfigCommitError,
    locale: Locale,
) -> RuntimeLastError {
    RuntimeLastError {
        kind: RuntimeErrorKind::Config,
        source: coosenpai_core::runtime::RuntimeErrorSource::Config,
        occurred_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        message: Some(error.format_for_locale(locale)),
        issues: error.issues_for_locale(locale),
        attachment_ocr: None,
        user_response: None,
        user_input_id: None,
    }
}
