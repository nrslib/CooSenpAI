use crate::capture::CaptureKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PresenterId {
    Root,
    Tutorial,
    Tray,
    Chat,
    Capture,
    Bubble,
    Details,
    BrainActivity,
    Settings,
    ModelPicker,
    Avatar,
}

impl PresenterId {
    pub(crate) fn attached_windows(self) -> &'static [Self] {
        match self {
            Self::Chat => &[Self::Settings, Self::ModelPicker],
            _ => &[],
        }
    }

    pub(crate) fn parent(self) -> Option<Self> {
        match self {
            Self::Root => None,
            Self::Tutorial
            | Self::Tray
            | Self::Chat
            | Self::Capture
            | Self::Bubble
            | Self::Details
            | Self::BrainActivity
            | Self::Settings
            | Self::ModelPicker
            | Self::Avatar => Some(Self::Root),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiView {
    Application,
    GlobalShortcut,
    Chat,
    CapturePopup,
    SpeechPopup,
    Bubble,
    Thought,
    Details,
    BrainActivity,
    Settings,
    ModelPicker,
    Avatar,
}

impl UiView {
    pub(crate) fn presenter(self) -> PresenterId {
        match self {
            Self::Application | Self::GlobalShortcut => PresenterId::Root,
            Self::Chat => PresenterId::Chat,
            Self::CapturePopup | Self::SpeechPopup => PresenterId::Capture,
            Self::Bubble => PresenterId::Bubble,
            Self::Thought => PresenterId::Chat,
            Self::Details => PresenterId::Details,
            Self::BrainActivity => PresenterId::BrainActivity,
            Self::Settings => PresenterId::Settings,
            Self::ModelPicker => PresenterId::ModelPicker,
            Self::Avatar => PresenterId::Avatar,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ViewCommand {
    Show,
    Hide,
    Front,
    FocusInput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VoiceAction {
    Start(crate::speech::SpeechSource),
    Finish,
    Cancel,
}

#[derive(Debug)]
pub(crate) enum ChatInput {
    Capture {
        generation: u64,
        content: std::sync::Arc<crate::capture::ReadyCapture>,
        message: String,
    },
    Voice {
        generation: u64,
        text: String,
    },
}

#[derive(Debug)]
pub(crate) enum ChatProjection {
    Update(crate::app_update::UpdateSnapshot),
    VoiceOutput(crate::voice_output::VoiceOutputSnapshot),
}

#[derive(Debug)]
pub(crate) enum BubbleQuery {
    ConversationGeneration(tokio::sync::oneshot::Sender<u64>),
    ContainsRecord {
        id: String,
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    AcceptsInteraction {
        id: String,
        action: String,
        value: Option<String>,
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    CanPollEdgeRecall(tokio::sync::oneshot::Sender<bool>),
    SetupRecord(tokio::sync::oneshot::Sender<Option<crate::bubbles::BubbleRecord>>),
    CardCompletion {
        id: String,
        milestone: crate::bubbles::BubbleMilestone,
        reply: tokio::sync::oneshot::Sender<
            Option<(
                tokio_util::sync::CancellationToken,
                tokio_util::sync::CancellationToken,
            )>,
        >,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct WakeIdentity {
    pub(crate) session_id: String,
    pub(crate) source: coosenpai_core::state::AudioObservationSource,
    pub(crate) recognition_generation: u64,
    pub(crate) sequence: u64,
}

impl WakeIdentity {
    pub(crate) fn same_segment(&self, other: &Self) -> bool {
        self.session_id == other.session_id
            && self.source == other.source
            && self.recognition_generation == other.recognition_generation
    }
}

#[derive(Debug)]
pub(crate) struct WakeIdleIdentity {
    pub(crate) session_id: String,
    pub(crate) source: coosenpai_core::state::AudioObservationSource,
    pub(crate) recognition_generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WakeFinalDisposition {
    Rejected,
    Accepted,
    WakeOnly,
}

#[derive(Debug)]
pub(crate) enum UiEvent {
    SettingsPreview {
        preview: Option<crate::bubbles::BubbleAppearancePreview>,
        reply: tokio::sync::oneshot::Sender<crate::commands::IpcResult<()>>,
    },
    SettingsPreviewCompleted(crate::commands::IpcResult<()>),
    Panel {
        owner: PresenterId,
        request: crate::panels::PanelRequest,
        reply: tokio::sync::oneshot::Sender<Result<crate::panels::PanelOutput, String>>,
    },
    Tutorial(Box<crate::tutorial_events::TutorialEvent>),
    PresenceTickCompleted {
        date: chrono::NaiveDate,
        result: Result<bool, String>,
    },
    FactCandidateLoaded(Result<crate::presence_presenter::FactCandidateLoaded, String>),
    BubbleExpiry(u64),
    BubbleEdgePoll {
        at_edge: bool,
        edge_display: Option<String>,
        config_revision: u64,
    },
    BubbleEdgeRecallReset,
    BubbleDisplaysChanged,
    BubbleWindowRemoved(String),
    ThoughtObserved {
        runtime: Box<coosenpai_core::runtime::RuntimeSnapshot>,
        initial: bool,
    },
    ObserverDisplayTick {
        generation: u64,
        execution_id: String,
    },
    ThoughtFlushExpired(u64),
    ThoughtClear {
        conversation_switch: bool,
    },
    TrayMounted,
    TrayReady(std::sync::Arc<crate::snapshot::AppSnapshot>),
    WindowHideFailed {
        view: PresenterId,
        error: String,
    },
    SnapshotCompleted(Box<crate::snapshot_presenter::SnapshotEvent>),
    SpeechFailureExpired {
        generation: u64,
        failure_id: u64,
    },
    SnapshotResult(Box<crate::snapshot_presenter::SnapshotInput>),
    Placement(crate::placement_presenter::PlacementEvent),
    UserCommand(crate::ui_commands::UserCommand),
    CommandFinished {
        owner: PresenterId,
        completion: crate::ui_commands::CommandCompletion,
    },
    ModelSaved {
        generation: u64,
        result: Box<crate::commands::IpcResult<coosenpai_core::config::Config>>,
        reply: crate::ui_commands::Reply<coosenpai_core::config::Config>,
    },
    ChatInputActive(bool),
    UnreadRead,
    BubbleAck {
        generation: u64,
        reply: crate::ui_commands::Reply<()>,
    },
    BubbleSnapshot(crate::ui_commands::Reply<crate::bubbles::BubbleSnapshot>),
    BubbleQuery(BubbleQuery),

    ThoughtRequested {
        generation: u64,
        message: String,
        context: Box<crate::bubbles::presenter::NotificationContext>,
    },
    NotificationRequested {
        record: coosenpai_core::notification::NotificationRecord,
        target: crate::state::NotificationTarget,
        context: Box<crate::bubbles::presenter::NotificationContext>,
        reply: tokio::sync::oneshot::Sender<bool>,
        external_input_ids: Vec<String>,
    },
    ExternalInputAccepted {
        id: String,
        kind: CaptureKind,
        capture_generation: Option<u64>,
        tutorial_run_id: Option<String>,
    },
    ExternalInputSubmitFailed(String),
    ExternalInputDelivered(Vec<String>),
    BubbleRequested {
        record: Box<crate::bubbles::BubbleRecord>,
        duration_ms: u64,
        replaced_ids: Vec<String>,
        reply: tokio::sync::oneshot::Sender<anyhow::Result<crate::bubbles::BubblePresentation>>,
    },
    OsNotificationPrepared {
        record: coosenpai_core::notification::NotificationRecord,
        guard: Option<tokio::sync::OwnedMutexGuard<()>>,
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    NotificationFinished(String),
    ResetPromptRequested,
    BubbleMutation {
        mutation: crate::bubbles::BubbleMutation,
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    BubbleRefresh,
    BubbleRendererReady {
        window: String,
        attempt: u32,
    },
    BubbleWindow(crate::bubbles::presenter::BubbleWindowEvent),
    AvatarWindow(crate::presentation::PresentationEvent<(), ()>),
    AvatarRead {
        model_changed: bool,
        reply: tokio::sync::oneshot::Sender<crate::avatar_presenter::AvatarState>,
    },
    AvatarRenderFailed {
        revision: u64,
        error: String,
    },
    AvatarApplied {
        visible: bool,
        generation: u64,
        result: Result<(), String>,
    },
    ChatProjection(ChatProjection),
    GlobalShortcut {
        shortcut: String,
        pressed: bool,
    },
    ShortcutResolved {
        action: Option<crate::capture::ShortcutAction>,
        pressed: bool,
        voice_mode: String,
        popup_generation: Option<u64>,
    },
    Shortcut(CaptureKind),
    Activation(crate::activation_policy::ActivationInput),
    ApplicationDeactivated,
    OtherApplicationActivated,
    Voice(VoiceAction),
    WakeRecognizing {
        identity: WakeIdentity,
        display_name: String,
        text: String,
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    WakeStart {
        identity: WakeIdentity,
        accepted: bool,
    },
    WakeFinal {
        identity: WakeIdentity,
        display_name: String,
        text: String,
        locale: String,
        end_reason: Option<coosenpai_core::ports::HearingSegmentEndReason>,
        reply: tokio::sync::oneshot::Sender<WakeFinalDisposition>,
    },
    WakeIdle(WakeIdleIdentity),
    WakeIdleFailed(WakeIdleIdentity),
    PopupProtection {
        generation: u64,
        active: bool,
    },
    OperationStarted {
        kind: CaptureKind,
        generation: u64,
    },
    OperationEnded {
        kind: CaptureKind,
        generation: u64,
    },
    BubbleHideExpired(u64),
    BubbleTypingTick(u64),
    BubbleResize {
        window: String,
        height: u32,
    },
    BubbleClick {
        id: String,
        body: bool,
    },
    BubbleClickPrepared {
        generation: u64,
        target: crate::bubbles::BubbleClickTarget,
        result: Result<Option<crate::ui_load::WindowContent>, String>,
    },
    BubbleClickCompleted(crate::bubbles::BubbleClickTarget),
    FocusComposer,
    SelectConversation(String),
    BubbleFocused(bool),
    RequestFocus,
    PointerPassthrough(String),
    RestorePointer(String),
    AvatarVisibility(Option<bool>),
    EmptyClipboard,
    OpenMain,
    ToggleMain,
    OpenSettings,
    OpenSettingsAt(&'static str),
    OpenDetails,
    OpenBrainActivity,
    OpenModelPicker,
    Window {
        view: PresenterId,
        event: crate::ui_load::WindowEvent,
    },
    Refreshed {
        view: PresenterId,
        result: Result<crate::ui_load::WindowContent, String>,
    },
    EffectCompleted(Result<EffectResult, String>),
    CaptureCompleted(Box<crate::capture::CaptureEvent>),
    PopupWindow {
        view: UiView,
        event: crate::presentation::PresentationEvent<(), ()>,
    },
    Close,
    Present(ViewCommand),
    Mounted(UiView),
    ThoughtRendered(u64),
    DetailsRendered {
        generation: u64,
        failed: bool,
    },
    DetailsPageStarted,
    DetailsPageFinished,
    SpeechTranscript {
        generation: u64,
        text: String,
    },
    SubmitChat(String),
    SubmitInput(ChatInput),
    MainVisibility(bool),
    MainFocused(bool),
    MainWindowGeometryChanged(crate::window_thought::MainWindowGeometry),
    MainActiveSpaceChanged(bool),
    ThoughtWindowOperationCompleted {
        operation: crate::window_thought::ThoughtWindowOperation,
        result: Result<(), String>,
    },
    ThoughtWindowStateObserved(Result<crate::window_thought::ThoughtWindowNativeState, String>),
    CaptureCancel {
        generation: u64,
        source: crate::capture::CancelSource,
    },
    SnapshotUpdated(std::sync::Arc<crate::snapshot::AppSnapshot>),
    ConnectomeDownloadUpdated(std::sync::Arc<crate::snapshot::AppSnapshot>),
    InterruptCapture(bool),
    InterruptCaptureForConversationSelect,
    NativeShutdown(crate::shutdown::ExitKind),
    Shutdown,
    ModelPicker(crate::model_picker_presenter::ModelPickerEvent),
    BubbleView(crate::bubble_controls_presenter::BubbleViewEvent),
    Composer(crate::composer_presenter::ComposerEvent),
    App(crate::app_presenter::AppEvent),
    AvatarScene(crate::avatar_scene_presenter::AvatarSceneInput),
    AvatarMotionsChanged,
    AvatarPreview(crate::motion_settings_presenter::PreviewRequest),
    MotionSettings(crate::motion_settings_presenter::MotionEvent),
    StatusDeadline(crate::status_presenter::StatusDeadline),
    WorkApproval(crate::work_approval_presenter::WorkApprovalEvent),
    WorkOffer(crate::work_offer_presenter::WorkOfferEvent),
    WorkOfferProjection(crate::work_offer_presenter::WorkOfferProjection),
    Conversation(crate::conversation_presenter::ConversationEvent),
    ChatLoaded(std::sync::Arc<crate::snapshot::AppSnapshot>),
}

#[derive(Debug)]
pub(crate) enum UiEffect {
    PanelOutput {
        reply: tokio::sync::oneshot::Sender<Result<crate::panels::PanelOutput, String>>,
        output: Result<crate::panels::PanelOutput, String>,
    },
    TrayRender(Box<crate::tray_presenter::TrayView>),
    ChatInputActive(bool),
    OsNotification {
        record: coosenpai_core::notification::NotificationRecord,
        guard: tokio::sync::OwnedMutexGuard<()>,
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    AvatarRender(crate::avatar_presenter::AvatarState),
    AvatarVisibility {
        visible: bool,
        generation: u64,
        position_initial: bool,
        language: String,
    },
    ChatProjection(ChatProjection),
    Activation(crate::activation_policy::ActivationInput),
    ActivationView(crate::activation_policy::ActivationView),
    CaptureView {
        effects: Vec<crate::capture::effects::CaptureEffect>,
        completion: crate::capture::effects::CaptureOutput,
    },
    Spawn(UiTask),
    Run(UiTask),
    Complete(Result<EffectResult, String>),
    Fail(String),
    RenderWindow(crate::ui_load::WindowContent),
    DetailsMountGeneration(u64),
    DetailsReload,
    BubbleTyping {
        id: String,
        revealed: Option<usize>,
    },
    BubbleRender {
        snapshot: std::sync::Arc<crate::bubbles::BubbleSnapshot>,
        display: String,
        layout: bool,
        reply_anchor: Option<coosenpai_core::ports::ScreenPoint>,
    },
    BubbleResize {
        window: String,
        height: u32,
        position: String,
        display: String,
        reply_anchor: Option<coosenpai_core::ports::ScreenPoint>,
    },
    BubbleFocused(bool),
    Pointer(bool, Option<String>),
    BubbleFocusWindow(String),
    BubbleRendererMounted(String),
    SelectConversation(String),
    Deliver {
        child: PresenterId,
        event: UiEvent,
    },
    View {
        view: PresenterId,
        command: ViewCommand,
    },
    SettingsFocus(&'static str),
    MainFocus(bool),
    ForceShutdown,
    RejectInput,
    Log(String),
    WorkApprovalRender(Box<crate::work_approval_presenter::WorkApprovalView>),
    WorkOfferRender(Box<crate::work_offer_presenter::WorkOfferProjection>),
    AppRender(Box<crate::app_presenter::AppFrame>),
    StatusRender(Box<crate::status_presenter::StatusView>),
    ThoughtRender(Box<crate::status_presenter::ThoughtWindowView>),
    ThoughtWindowPosition(crate::window_thought::ThoughtPlacement),
    ThoughtWindowShow,
    ThoughtWindowHide,
    ThoughtWindowInspect,
    PersonasRender(Vec<crate::factory::PersonaOption>),
    AvatarSceneRender(Box<crate::avatar_scene_presenter::AvatarSceneView>),
    MotionSettingsRender(Box<crate::motion_settings_presenter::MotionView>),
    MotionStorage(crate::motion_settings_presenter::MotionStorage),
    ModelPickerRender(Box<crate::model_picker_presenter::ModelPickerView>),
    BubbleControls(Box<crate::bubble_controls_presenter::BubbleControlsView>),
    ComposerRender(Box<crate::composer_presenter::ComposerView>),
    ConversationRender(Box<crate::conversation_presenter::ConversationView>),
    PanelUpdates {
        view: PresenterId,
        updates: Vec<crate::panels::PanelUpdate>,
    },
}

#[derive(Debug)]
pub(crate) enum UiTask {
    SettingsPreview(Option<crate::bubbles::BubbleAppearancePreview>),
    Tutorial(crate::tutorial_events::TutorialTask),
    RefreshConversation,
    ReadFactCandidate(chrono::NaiveDate),
    RuntimeFollowup,
    ReadThoughtPresentation {
        generation: u64,
        message: String,
    },
    ClearTemporary {
        expires_at: chrono::DateTime<chrono::Utc>,
    },
    LoadAvatar {
        generation: u64,
        path: Option<String>,
    },
    SavePlacement {
        path: std::path::PathBuf,
        placement: crate::placement_presenter::MainWindowPlacement,
    },
    SaveModel {
        patch: serde_json::Value,
        generation: u64,
        reply: crate::ui_commands::Reply<coosenpai_core::config::Config>,
    },
    DismissBubble {
        id: String,
        restart_setup: bool,
        reply: crate::ui_commands::Reply<()>,
    },
    UserCommand(crate::ui_commands::UserCommand),
    Capture {
        effect: crate::capture::effects::CaptureEffect,
        completion: crate::capture::effects::CaptureTask,
    },
    CompleteNotification {
        presentation: crate::bubbles::BubblePresentation,
        reply: tokio::sync::oneshot::Sender<bool>,
        external_input_ids: Vec<String>,
    },
    PrepareOsNotification {
        record: coosenpai_core::notification::NotificationRecord,
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    Load {
        view: PresenterId,
        generation: u64,
        request: crate::ui_load::WindowRequest,
    },
    Refresh(PresenterId),
    Delay {
        duration: std::time::Duration,
        event: UiEvent,
    },
    EmptyClipboardNotice(crate::capture_notice::NoticeTarget),
    BubbleClick {
        generation: u64,
        target: crate::bubbles::BubbleClickTarget,
    },
    BubbleFastForward(String),
    ResolveShortcut {
        shortcut: String,
        pressed: bool,
    },
    ToggleWatch,
    CopyLastReply,
    StartOperation {
        kind: CaptureKind,
        source: crate::command_guard::CommandSource,
    },
    Activation(crate::activation_policy::ActivationTask),
    StopOperation {
        kind: CaptureKind,
        generation: u64,
    },
    Voice(VoiceAction),
    SubmitChat(String),
    SubmitInput(ChatInput),
    ReplayNotifications(Vec<UiEvent>),
    AnnounceSetup,
    MainOpened,
    InterruptCapture(bool),
    NativeShutdown(crate::shutdown::ExitKind),
    Shutdown,
    ModelPicker(crate::model_picker_presenter::ModelPickerTask),
    Composer(crate::composer_presenter::ComposerTask),
    App(crate::app_presenter::AppTask),
    MotionSettings(crate::motion_settings_presenter::MotionTask),
    StatusDelay(crate::status_presenter::StatusDeadline),
    WorkApproval(crate::work_approval_presenter::WorkApprovalTask),
    WorkOffer(crate::work_offer_presenter::WorkOfferTask),
    BubbleView {
        id: String,
        token: u64,
        action: Option<String>,
        value: Option<String>,
        restart_setup: bool,
    },
    Conversation(crate::conversation_presenter::ConversationTask),
    ConversationFeedback(crate::conversation_feedback::FeedbackTask),
}

impl UiTask {
    pub(crate) fn is_utterance_feedback(&self) -> bool {
        use crate::ui_commands::UserCommand;
        match self {
            Self::ConversationFeedback(_) | Self::UserCommand(UserCommand::FeedbackExport(_)) => {
                true
            }
            Self::BubbleView {
                action: Some(action),
                ..
            }
            | Self::UserCommand(UserCommand::BubbleInteract { action, .. }) => {
                crate::utterance_feedback::is_feedback_action(action)
            }
            _ => false,
        }
    }
}

impl UiEvent {
    pub(crate) fn label(&self) -> String {
        match self {
            Self::SettingsPreview { .. } => "SettingsPreview".into(),
            Self::SettingsPreviewCompleted(_) => "SettingsPreviewCompleted".into(),
            Self::Panel { owner, .. } => format!("Panel({owner:?})"),
            Self::ModelPicker(_) => "ModelPicker".into(),
            Self::BubbleView(crate::bubble_controls_presenter::BubbleViewEvent::Input {
                input,
                ..
            }) => {
                format!("BubbleView({})", input.label())
            }
            Self::BubbleView(crate::bubble_controls_presenter::BubbleViewEvent::Completed {
                ..
            }) => "BubbleView(Completed)".into(),
            Self::AvatarScene(_) => "AvatarScene".into(),
            Self::AvatarMotionsChanged => "AvatarMotionsChanged".into(),
            Self::AvatarPreview(_) => "AvatarPreview".into(),
            Self::MotionSettings(_) => "MotionSettings".into(),
            Self::App(_) => "App".into(),
            Self::StatusDeadline(_) => "StatusDeadline".into(),
            Self::WorkApproval(_) => "WorkApproval".into(),
            Self::WorkOffer(_) => "WorkOffer".into(),
            Self::WorkOfferProjection(_) => "WorkOfferProjection".into(),
            Self::Composer(_) => "Composer".into(),
            Self::Conversation(_) => "Conversation".into(),
            Self::ChatLoaded(_) => "ChatLoaded".into(),
            Self::UserCommand(command) => format!("UserCommand({:?})", command.owner()),
            Self::CommandFinished { owner, .. } => format!("CommandFinished({owner:?})"),
            Self::ModelSaved { .. } => "ModelSaved".into(),
            Self::ChatInputActive(active) => format!("ChatInputActive({active})"),
            Self::UnreadRead => "UnreadRead".into(),
            Self::BubbleAck { generation, .. } => format!("BubbleAck({generation})"),
            Self::BubbleSnapshot(_) => "BubbleSnapshot".into(),
            Self::BubbleQuery(_) => "BubbleQuery".into(),
            Self::OsNotificationPrepared { .. } => "OsNotificationPrepared".into(),
            Self::NotificationFinished(_) => "NotificationFinished".into(),
            Self::NotificationRequested { .. } => "NotificationRequested".into(),
            Self::ExternalInputAccepted { .. } => "ExternalInputAccepted".into(),
            Self::ExternalInputSubmitFailed(_) => "ExternalInputSubmitFailed".into(),
            Self::ExternalInputDelivered(_) => "ExternalInputDelivered".into(),
            Self::ThoughtRequested { .. } => "ThoughtRequested".into(),
            Self::BubbleRequested { .. } => "BubbleRequested".into(),
            Self::ResetPromptRequested => "ResetPromptRequested".into(),
            Self::BubbleMutation { .. } => "BubbleMutation".into(),
            Self::BubbleWindow(_) => "BubbleWindow".into(),
            Self::BubbleRefresh => "BubbleRefresh".into(),
            Self::BubbleRendererReady { attempt, .. } => format!("BubbleRendererReady({attempt})"),
            Self::AvatarWindow(_) => "AvatarWindow".into(),
            Self::AvatarRead { .. } => "AvatarRead".into(),
            Self::AvatarRenderFailed { revision, .. } => format!("AvatarRenderFailed({revision})"),
            Self::AvatarApplied { .. } => "AvatarApplied".into(),
            Self::ChatProjection(_) => "ChatProjection".into(),
            Self::GlobalShortcut { pressed, .. } => format!("GlobalShortcut(pressed={pressed})"),
            Self::ShortcutResolved {
                action, pressed, ..
            } => format!("ShortcutResolved({action:?},pressed={pressed})"),
            Self::Shortcut(kind) => format!("Shortcut({kind:?})"),
            Self::Activation(_) => "Activation".into(),
            Self::ApplicationDeactivated => "ApplicationDeactivated".into(),
            Self::OtherApplicationActivated => "OtherApplicationActivated".into(),
            Self::Voice(action) => format!("Voice({action:?})"),
            Self::WakeRecognizing { identity, .. } => format!(
                "WakeRecognizing(generation={},sequence={})",
                identity.recognition_generation, identity.sequence
            ),
            Self::WakeStart { identity, .. } => format!(
                "WakeStart(generation={},sequence={})",
                identity.recognition_generation, identity.sequence
            ),
            Self::WakeFinal { identity, .. } => format!(
                "WakeFinal(generation={},sequence={})",
                identity.recognition_generation, identity.sequence
            ),
            Self::WakeIdle(identity) => {
                format!("WakeIdle(generation={})", identity.recognition_generation)
            }
            Self::WakeIdleFailed(identity) => format!(
                "WakeIdleFailed(generation={})",
                identity.recognition_generation
            ),
            Self::PopupProtection { generation, active } => {
                format!("PopupProtection({generation},{active})")
            }
            Self::OperationStarted { kind, generation } => {
                format!("OperationStarted({kind:?},generation={generation})")
            }
            Self::OperationEnded { kind, generation } => {
                format!("OperationEnded({kind:?},generation={generation})")
            }
            Self::BubbleClick { .. } => "BubbleClick".into(),
            Self::BubbleClickPrepared { .. } => "BubbleClickPrepared".into(),
            Self::BubbleClickCompleted(_) => "BubbleClickCompleted".into(),
            Self::FocusComposer => "FocusComposer".into(),
            Self::SelectConversation(_) => "SelectConversation".into(),
            Self::BubbleTypingTick(epoch) => format!("BubbleTypingTick({epoch})"),
            Self::BubbleHideExpired(generation) => format!("BubbleHideExpired({generation})"),
            Self::BubbleResize { .. } => "BubbleResize".into(),
            Self::RequestFocus => "RequestFocus".into(),
            Self::BubbleFocused(focused) => format!("BubbleFocused({focused})"),
            Self::PointerPassthrough(_) => "PointerPassthrough".into(),
            Self::RestorePointer(_) => "RestorePointer".into(),
            Self::AvatarVisibility(_) => "AvatarVisibility".into(),
            Self::EmptyClipboard => "EmptyClipboard".into(),
            Self::OpenMain => "OpenMain".into(),
            Self::ToggleMain => "ToggleMain".into(),
            Self::OpenSettingsAt(_) => "OpenSettingsAt".into(),
            Self::OpenSettings => "OpenSettings".into(),
            Self::OpenDetails => "OpenDetails".into(),
            Self::OpenBrainActivity => "OpenBrainActivity".into(),
            Self::OpenModelPicker => "OpenModelPicker".into(),
            Self::Window { view, event } => format!(
                "Window({view:?},{})",
                match event {
                    crate::presentation::PresentationEvent::Open(_) => "Open".to_owned(),
                    crate::presentation::PresentationEvent::Loaded { generation, .. } =>
                        format!("Loaded({generation})"),
                    crate::presentation::PresentationEvent::Hide => "Hide".to_owned(),
                    crate::presentation::PresentationEvent::CancelLoad { generation } =>
                        format!("CancelLoad({generation})"),
                }
            ),
            Self::Refreshed { view, .. } => format!("Refreshed({view:?})"),
            Self::EffectCompleted(_) => "EffectCompleted".into(),
            Self::CaptureCompleted(event) => format!("CaptureCompleted({event:?})"),
            Self::PopupWindow { view, event } => format!(
                "PopupWindow({view:?},{})",
                match event {
                    crate::presentation::PresentationEvent::Open(()) => "Open".to_owned(),
                    crate::presentation::PresentationEvent::Loaded { generation, .. } =>
                        format!("Loaded({generation})"),
                    crate::presentation::PresentationEvent::Hide => "Hide".to_owned(),
                    crate::presentation::PresentationEvent::CancelLoad { generation } =>
                        format!("CancelLoad({generation})"),
                }
            ),
            Self::Close => "Close".into(),
            Self::Present(command) => format!("Present({command:?})"),
            Self::Mounted(view) => format!("Mounted({view:?})"),
            Self::ThoughtRendered(generation) => format!("ThoughtRendered({generation})"),
            Self::DetailsRendered { generation, failed } => {
                format!("DetailsRendered({generation},failed={failed})")
            }
            Self::DetailsPageStarted => "DetailsPageStarted".into(),
            Self::DetailsPageFinished => "DetailsPageFinished".into(),
            Self::SpeechTranscript { generation, .. } => format!("SpeechTranscript({generation})"),
            Self::SubmitInput(_) => "SubmitInput".into(),
            Self::SubmitChat(_) => "SubmitChat".into(),
            Self::MainVisibility(visible) => format!("MainVisibility({visible})"),
            Self::MainFocused(focused) => format!("MainFocused({focused})"),
            Self::MainWindowGeometryChanged(_) => "MainWindowGeometryChanged".into(),
            Self::MainActiveSpaceChanged(active) => {
                format!("MainActiveSpaceChanged({active})")
            }
            Self::ThoughtWindowOperationCompleted { operation, result } => {
                format!(
                    "ThoughtWindowOperationCompleted({operation:?}, {})",
                    result.is_ok()
                )
            }
            Self::ThoughtWindowStateObserved(result) => {
                format!("ThoughtWindowStateObserved({})", result.is_ok())
            }
            Self::CaptureCancel { generation, .. } => {
                format!("CaptureCancel(generation={generation})")
            }
            Self::SpeechFailureExpired {
                generation,
                failure_id,
            } => format!("SpeechFailureExpired({generation}, {failure_id})"),
            Self::Tutorial(event) => event.label(),
            Self::PresenceTickCompleted { .. } => "PresenceTickCompleted".to_owned(),
            Self::FactCandidateLoaded(_) => "FactCandidateLoaded".to_owned(),
            Self::BubbleExpiry(epoch) => format!("BubbleExpiry({epoch})"),
            Self::BubbleEdgePoll { at_edge, .. } => format!("BubbleEdgePoll({at_edge})"),
            Self::BubbleDisplaysChanged => "BubbleDisplaysChanged".into(),
            Self::BubbleWindowRemoved(_) => "BubbleWindowRemoved".into(),
            Self::BubbleEdgeRecallReset => "BubbleEdgeRecallReset".to_owned(),
            Self::ThoughtObserved { .. } => "ThoughtObserved".to_owned(),
            Self::ObserverDisplayTick { .. } => "ObserverDisplayTick".to_owned(),
            Self::ThoughtFlushExpired(epoch) => format!("ThoughtFlushExpired({epoch})"),
            Self::ThoughtClear { .. } => "ThoughtClear".to_owned(),
            Self::TrayReady(_) => "TrayReady".into(),
            Self::WindowHideFailed { view, .. } => format!("WindowHideFailed({view:?})"),
            Self::TrayMounted => "TrayMounted".to_owned(),
            Self::SnapshotCompleted(_) => "SnapshotCompleted".to_owned(),
            Self::SnapshotResult(_) => "SnapshotResult".to_owned(),
            Self::Placement(event) => format!("Placement({event:?})"),
            Self::SnapshotUpdated(snapshot) => {
                format!("SnapshotUpdated(revision={})", snapshot.revision)
            }
            Self::ConnectomeDownloadUpdated(snapshot) => {
                format!("ConnectomeDownloadUpdated(revision={})", snapshot.revision)
            }
            Self::InterruptCapture(selection_only) => {
                format!("InterruptCapture(selection_only={selection_only})")
            }
            Self::InterruptCaptureForConversationSelect => {
                "InterruptCaptureForConversationSelect".into()
            }
            Self::NativeShutdown(kind) => format!("NativeShutdown({kind:?})"),
            Self::Shutdown => "Shutdown".into(),
        }
    }
}

pub(crate) enum Handling {
    Handled(Vec<UiEffect>),
    Bubble(Box<UiEvent>),
}

#[derive(Debug)]
pub(crate) struct EffectResult {
    pub(crate) events: Vec<UiEvent>,
    pub(crate) value: Option<String>,
}

impl EffectResult {
    pub(crate) fn done() -> Self {
        Self {
            events: Vec::new(),
            value: None,
        }
    }
}
