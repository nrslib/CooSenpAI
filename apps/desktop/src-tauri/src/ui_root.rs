use crate::capture::CaptureKind;
use crate::presentation::{PresentationEvent, PresentationState};
use crate::ui_events::{
    EffectResult, Handling, PresenterId, UiEffect, UiEvent, UiTask, UiView, ViewCommand,
    VoiceAction,
};
use crate::ui_load::WindowRequest;
use crate::ui_presenters::{BubblePresenter, ChatPresenter, WindowPresenter};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

pub(crate) trait MonotonicClock: Send + Sync + 'static {
    fn now(&self) -> std::time::Instant;
}

pub(crate) struct SystemMonotonicClock;

impl MonotonicClock for SystemMonotonicClock {
    fn now(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
}

pub(crate) fn application_input(app: &tauri::AppHandle, event: UiEvent) {
    use tauri::Manager;
    if let Some(state) = app.try_state::<Arc<crate::state::DesktopState>>() {
        state.ui.input(UiView::Application, event);
    }
}

#[async_trait::async_trait]
pub(crate) trait UiPort: Send + Sync + 'static {
    async fn execute(&self, effect: UiEffect) -> Result<EffectResult, String>;
    async fn run(&self, task: UiTask) -> Result<EffectResult, String>;
}

struct Envelope {
    presenter: PresenterId,
    event: UiEvent,
    reply: Option<oneshot::Sender<Result<Option<String>, String>>>,
    completion: mpsc::UnboundedSender<RootMessage>,
}

enum RootMessage {
    FeedbackCompleted(Envelope),
    Input(Envelope),
    Completed {
        pipeline: Pipeline,
        result: Result<EffectResult, String>,
    },
}

#[derive(Clone)]
pub(crate) struct UiHandle {
    sender: mpsc::UnboundedSender<RootMessage>,
}

impl UiHandle {
    pub(crate) async fn query<T>(
        &self,
        view: UiView,
        event: impl FnOnce(oneshot::Sender<T>) -> UiEvent,
    ) -> Result<T, String> {
        let (reply, response) = oneshot::channel();
        self.input(view, event(reply));
        response
            .await
            .map_err(|_| "UIの応答がありません".to_owned())
    }

    pub(crate) fn input(&self, view: UiView, event: UiEvent) {
        let _ = self.sender.send(RootMessage::Input(Envelope {
            presenter: view.presenter(),
            event,
            reply: None,
            completion: self.sender.clone(),
        }));
    }

    pub(crate) async fn request(
        &self,
        view: UiView,
        event: UiEvent,
    ) -> Result<Option<String>, String> {
        let (reply, result) = oneshot::channel();
        self.sender
            .send(RootMessage::Input(Envelope {
                presenter: view.presenter(),
                event,
                reply: Some(reply),
                completion: self.sender.clone(),
            }))
            .map_err(|_| "UIの受付は終了しています".to_owned())?;
        result
            .await
            .map_err(|_| "UIの処理が完了しませんでした".to_owned())?
    }
}

#[derive(Default)]
pub(crate) struct UiModel {
    active_operation: Option<ActiveOperation>,
    main_focused: bool,
    completed_generation: u64,
    shutdown_signals: u32,
    protected_popup: Option<u64>,
    snapshot_revision: u64,
    external_input_ids: std::collections::HashSet<String>,
    external_submissions_pending: usize,
    pending_notifications: std::collections::VecDeque<UiEvent>,
    capture_popup_positions: std::collections::HashMap<u64, coosenpai_core::ports::ScreenPoint>,
    external_input_positions: std::collections::HashMap<String, coosenpai_core::ports::ScreenPoint>,
    bubble_reply_anchors: std::collections::HashMap<String, coosenpai_core::ports::ScreenPoint>,
    active_bubble_reply: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ActiveOperation {
    kind: CaptureKind,
    generation: u64,
}

pub(crate) struct UiRoot<P: UiPort> {
    monotonic_clock: Arc<dyn MonotonicClock>,
    model: UiModel,
    event_counts: std::collections::BTreeMap<String, u64>,
    diagnostics_at: tokio::time::Instant,
    activation: crate::activation_policy::ActivationPolicy,
    tray: crate::tray_presenter::TrayPresenter,
    snapshot: Option<crate::snapshot_presenter::SnapshotPresenter>,
    chat: ChatPresenter,
    work_offer: crate::work_offer_presenter::WorkOfferPresenter,
    tutorial: crate::ui_commands::TutorialPresenter,
    capture: crate::capture::CapturePresenter,
    avatar: crate::avatar_presenter::AvatarPresenter,
    bubble: BubblePresenter,
    windows: Vec<(PresenterId, WindowPresenter)>,
    observer_display_generation: u64,
    observer_display_execution_id: Option<String>,
    observer_display_timer_scheduled: bool,
    port: Arc<P>,
    operation_busy: bool,
    feedback_busy: bool,
    feedback_tasks: std::collections::VecDeque<(UiTask, mpsc::UnboundedSender<RootMessage>)>,
    deferred: std::collections::VecDeque<Pipeline>,
    receiver: mpsc::UnboundedReceiver<RootMessage>,
}

pub(crate) fn channel(
    monotonic_clock: Arc<dyn MonotonicClock>,
) -> (
    UiHandle,
    impl FnOnce(
            Arc<crate::state::DesktopState>,
            crate::snapshot::AppSnapshot,
            crate::capture::CapturePresenter,
        ) + Send,
) {
    let (handle, receiver) = mpsc::unbounded_channel();
    (
        UiHandle { sender: handle },
        move |state, initial, capture| {
            let config = state.runtime_config();
            let avatar = crate::avatar_presenter::AvatarState {
                emotions: state.runtime_snapshot().companion_emotions,
                emotions_enabled: config.companion.emotions_enabled,
                language: config.ui.language.clone(),
                ..Default::default()
            };
            let popup = crate::capture::window::CapturePopupView::new(state.clone());
            let activation =
                crate::activation_policy::ActivationPolicy::native(state.clone(), popup.clone());
            let mut root = UiRoot::with_activation(
                crate::ui_port::DesktopUiPort::new(state.clone(), popup),
                receiver,
                activation,
                monotonic_clock,
            );
            root.snapshot = Some(
                crate::snapshot_presenter::SnapshotPresenter::with_monotonic_clock(
                    state.snapshot.clone(),
                    state.speech.lifecycle.clone(),
                    state.shortcut_coordinator.clone(),
                    root.monotonic_clock.clone(),
                ),
            );
            root.capture = capture;
            root.bubble = BubblePresenter::new(config, initial.selected_conversation_generation);
            root.bubble.tutorial = Some(state.tutorial.clone());
            root.bubble.initialize(&initial);
            root.bubble
                .initialize_work_offer(root.work_offer.observe(&initial));
            root.avatar = crate::avatar_presenter::AvatarPresenter::new(avatar);
            tauri::async_runtime::spawn(async move {
                root.bubble.sync_latest_coo_speech(&initial).await;
                root.run().await;
            });
        },
    )
}

impl<P: UiPort> UiRoot<P> {

    fn with_activation(
        port: P,
        receiver: mpsc::UnboundedReceiver<RootMessage>,
        activation: crate::activation_policy::ActivationPolicy,
        monotonic_clock: Arc<dyn MonotonicClock>,
    ) -> Self {
        let windows = [
            PresenterId::BrainActivity,
            PresenterId::Details,
            PresenterId::Settings,
            PresenterId::ModelPicker,
        ]
        .into_iter()
        .map(|id| (id, WindowPresenter::new(id)))
        .collect();
        Self {
            monotonic_clock,
            model: UiModel::default(),
            event_counts: Default::default(),
            diagnostics_at: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            activation,
            tray: Default::default(),
            snapshot: None,
            chat: ChatPresenter::default(),
            work_offer: Default::default(),
            tutorial: crate::ui_commands::TutorialPresenter::default(),
            capture: crate::capture::CapturePresenter::default(),
            avatar: crate::avatar_presenter::AvatarPresenter::default(),
            bubble: BubblePresenter::default(),
            windows,
            observer_display_generation: 0,
            observer_display_execution_id: None,
            observer_display_timer_scheduled: false,
            port: Arc::new(port),
            receiver,
            operation_busy: false,
            feedback_busy: false,
            feedback_tasks: Default::default(),
            deferred: std::collections::VecDeque::new(),
        }
    }

    async fn run(mut self) {
        let mut jobs = tokio::task::JoinSet::new();
        let mut ready = std::collections::VecDeque::new();
        if let Err(error) = self
            .port
            .execute(UiEffect::Log(
                "ui: event-diagnostics started period-seconds=60".into(),
            ))
            .await
        {
            eprintln!("ui: event-diagnostics log failed: {error}");
        }
        loop {
            let message = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(self.diagnostics_at) => {
                    self.log_diagnostics_if_due().await;
                    continue;
                }
                message = self.receiver.recv() => match message {
                    Some(message) => message,
                    None => break,
                },
            };
            match message {
                RootMessage::FeedbackCompleted(envelope) => {
                    self.feedback_busy = false;
                    ready.push_back(Pipeline::new(envelope));
                }
                RootMessage::Input(envelope) => {
                    let pipeline = Pipeline::new(envelope);
                    if pipeline.operation && self.operation_busy {
                        self.deferred.push_back(pipeline);
                    } else {
                        self.operation_busy |= pipeline.operation;
                        ready.push_back(pipeline);
                    }
                }
                RootMessage::Completed {
                    mut pipeline,
                    result,
                } => {
                    pipeline.pending.push_front(Pending::Event(
                        PresenterId::Root,
                        UiEvent::EffectCompleted(result),
                    ));
                    ready.push_back(pipeline);
                }
            }
            while let Some(pipeline) = ready.pop_front() {
                if let Some((pipeline, result)) = self.advance(pipeline, &mut jobs).await {
                    self.complete(pipeline, result, &mut ready).await;
                }
            }
            if !self.feedback_busy {
                if let Some((task, sender)) = self.feedback_tasks.pop_front() {
                    self.feedback_busy = true;
                    let port = self.port.clone();
                    jobs.spawn(async move {
                        let result = run_task(port.as_ref(), task).await;
                        let completion = sender.clone();
                        let _ = sender.send(RootMessage::FeedbackCompleted(Envelope {
                            presenter: PresenterId::Root,
                            event: UiEvent::EffectCompleted(result),
                            reply: None,
                            completion,
                        }));
                    });
                }
            }
            while let Some(result) = jobs.try_join_next() {
                result.expect("UI model task");
            }
        }
    }

    async fn log_diagnostics_if_due(&mut self) {
        let now = tokio::time::Instant::now();
        if now < self.diagnostics_at {
            return;
        }
        let period = std::time::Duration::from_secs(60);
        let elapsed = period + now.duration_since(self.diagnostics_at);
        self.diagnostics_at = now + period;
        let counts = std::mem::take(&mut self.event_counts);
        let root_total: u64 = counts
            .iter()
            .filter(|(kind, _)| kind.starts_with("Root."))
            .map(|(_, count)| count)
            .sum();
        let deliveries_total: u64 = counts.values().sum();
        let publications = self
            .snapshot
            .as_mut()
            .map(|snapshot| snapshot.take_publication_counts());
        if let Err(error) = self.port.execute(UiEffect::Log(format!(
            "ui: event-counts period-seconds=60 elapsed-ms={} root-total={root_total} deliveries-total={deliveries_total} queued={} counts={counts:?} snapshot-sources={publications:?}",
            elapsed.as_millis(), self.receiver.len(),
        ))).await {
            eprintln!("ui: event-counts log failed: {error}");
        }
    }

    async fn complete(
        &mut self,
        pipeline: Pipeline,
        result: Result<Option<String>, String>,
        ready: &mut std::collections::VecDeque<Pipeline>,
    ) {
        if let Some(reply) = pipeline.reply {
            let _ = reply.send(result);
        } else if let Err(error) = result {
            let _ = self
                .port
                .execute(UiEffect::Log(format!("ui: failed error={error}")))
                .await;
        }
        if pipeline.operation {
            self.operation_busy = false;
            if let Some(next) = self.deferred.pop_front() {
                self.operation_busy = true;
                ready.push_back(next);
            }
        }
    }

    async fn advance(
        &mut self,
        mut pipeline: Pipeline,
        jobs: &mut tokio::task::JoinSet<()>,
    ) -> Option<(Pipeline, Result<Option<String>, String>)> {
        while let Some(next) = pipeline.pending.pop_front() {
            self.log_diagnostics_if_due().await;
            let (mut presenter, mut event) = match next {
                Pending::Effect {
                    origin,
                    effect: UiEffect::Deliver { child, event },
                } => {
                    match inspect_deliver(origin, child, &event) {
                        Ok(()) => pipeline.pending.push_front(Pending::Event(child, event)),
                        Err(reason) => reject_deliver(&mut pipeline, reason),
                    }
                    continue;
                }
                Pending::Effect {
                    effect: UiEffect::Activation(input),
                    ..
                } => {
                    for effect in self.activation.transition(input).into_iter().rev() {
                        pipeline.pending.push_front(Pending::Effect {
                            origin: PresenterId::Root,
                            effect,
                        });
                    }
                    continue;
                }
                Pending::Effect {
                    effect:
                        UiEffect::View {
                            view: PresenterId::Chat,
                            command: command @ (ViewCommand::Show | ViewCommand::Front),
                        },
                    ..
                } => {
                    for effect in self
                        .activation
                        .transition(crate::activation_policy::ActivationInput::MainWindow(
                            command,
                        ))
                        .into_iter()
                        .rev()
                    {
                        pipeline.pending.push_front(Pending::Effect {
                            origin: PresenterId::Root,
                            effect,
                        });
                    }
                    continue;
                }
                Pending::Effect {
                    effect: UiEffect::Spawn(task),
                    ..
                } => {
                    if task.is_utterance_feedback() {
                        self.feedback_tasks
                            .push_back((task, pipeline.completion.clone()));
                        continue;
                    }
                    let port = self.port.clone();
                    let ui = UiHandle {
                        sender: pipeline.completion.clone(),
                    };
                    jobs.spawn(async move {
                        let result = run_task(port.as_ref(), task).await;
                        ui.input(UiView::Application, UiEvent::EffectCompleted(result));
                    });
                    continue;
                }
                Pending::Effect {
                    effect: UiEffect::Run(task),
                    ..
                } => {
                    let port = self.port.clone();
                    let sender = pipeline.completion.clone();
                    jobs.spawn(async move {
                        let result = run_task(port.as_ref(), task).await;
                        let _ = sender.send(RootMessage::Completed { pipeline, result });
                    });
                    return None;
                }
                Pending::Effect {
                    effect: UiEffect::Complete(result),
                    ..
                } => {
                    match result {
                        Ok(result) => {
                            for event in result.events.into_iter().rev() {
                                pipeline
                                    .pending
                                    .push_front(Pending::Event(PresenterId::Root, event));
                            }
                            if result.value.is_some() {
                                pipeline.value = result.value;
                            }
                        }
                        Err(error) => return Some((pipeline, Err(error))),
                    }
                    continue;
                }
                Pending::Effect {
                    effect: UiEffect::Fail(error),
                    ..
                } => return Some((pipeline, Err(error))),
                Pending::Effect { mut effect, .. } => {
                    self.apply_bubble_placement(&mut effect);
                    let clear_bubble_reply_on_hide = matches!(
                        &effect,
                        UiEffect::View {
                            view: PresenterId::Bubble,
                            command: ViewCommand::Hide,
                        }
                    );
                    let avatar_revision = match &effect {
                        UiEffect::AvatarRender(state) => Some(state.revision),
                        _ => None,
                    };
                    let failed_hide = match &effect {
                        UiEffect::View {
                            view,
                            command: ViewCommand::Hide,
                        } if *view == PresenterId::Chat
                            || navigation_children().any(|child| child == *view) =>
                        {
                            Some(*view)
                        }
                        _ => None,
                    };
                    let presentation_view = match &effect {
                        UiEffect::ActivationView(view) if view.presents_main() => {
                            Some(PresenterId::Chat)
                        }
                        UiEffect::RenderWindow(content) => Some(content.view()),
                        UiEffect::BubbleRender { .. } => Some(PresenterId::Bubble),
                        UiEffect::View {
                            view,
                            command: ViewCommand::Show,
                        } if matches!(
                            view,
                            PresenterId::Chat
                                | PresenterId::Settings
                                | PresenterId::Details
                                | PresenterId::BrainActivity
                                | PresenterId::ModelPicker
                                | PresenterId::Bubble
                        ) =>
                        {
                            Some(*view)
                        }
                        _ => None,
                    };
                    let result = match effect {
                        UiEffect::ActivationView(view) => view.apply(self.port.as_ref()).await,
                        effect => self.port.execute(effect).await,
                    };
                    match result {
                        Ok(result) => {
                            if clear_bubble_reply_on_hide {
                                self.model.bubble_reply_anchors.clear();
                                self.model.active_bubble_reply = None;
                            }
                            for event in result.events.into_iter().rev() {
                                pipeline
                                    .pending
                                    .push_front(Pending::Event(PresenterId::Root, event));
                            }
                            if result.value.is_some() {
                                pipeline.value = result.value;
                            }
                        }
                        Err(error) => {
                            if let Some(revision) = avatar_revision {
                                pipeline.pending.clear();
                                pipeline.pending.push_back(Pending::Event(
                                    PresenterId::Avatar,
                                    UiEvent::AvatarRenderFailed { revision, error },
                                ));
                            } else if let Some(view) = failed_hide {
                                pipeline.pending.clear();
                                for effect in self.activation.transition(
                                    crate::activation_policy::ActivationInput::NavigationFailed(
                                        error.clone(),
                                    ),
                                ) {
                                    pipeline.pending.push_back(Pending::Effect {
                                        origin: PresenterId::Root,
                                        effect,
                                    });
                                }
                                pipeline.pending.push_back(Pending::Event(
                                    view,
                                    UiEvent::WindowHideFailed { view, error },
                                ));
                            } else if let Some(view) = presentation_view {
                                pipeline.pending.clear();
                                pipeline.pending.push_back(Pending::Event(
                                    PresenterId::Root,
                                    if view == PresenterId::Bubble {
                                        UiEvent::BubbleWindow(PresentationEvent::Hide)
                                    } else {
                                        UiEvent::Window {
                                            view,
                                            event: PresentationEvent::Hide,
                                        }
                                    },
                                ));
                                pipeline.pending.push_back(Pending::Effect {
                                    origin: PresenterId::Root,
                                    effect: UiEffect::Fail(error),
                                });
                            } else {
                                return Some((pipeline, Err(error)));
                            }
                        }
                    }
                    continue;
                }
                Pending::Event(presenter, event) => (presenter, event),
            };
            let source = presenter;
            let mut notices = Vec::new();
            let mut effects = loop {
                let label = event.label();
                let kind = match &event {
                    UiEvent::SnapshotResult(input) => {
                        format!("SnapshotResult({})", input.event.source())
                    }
                    UiEvent::SnapshotCompleted(event) => {
                        format!("SnapshotCompleted({})", event.source())
                    }
                    UiEvent::StatusDeadline(crate::status_presenter::StatusDeadline::Presence(
                        _,
                    )) => "StatusDeadline(Presence)".to_owned(),
                    UiEvent::StatusDeadline(crate::status_presenter::StatusDeadline::Thought(
                        _,
                    )) => "StatusDeadline(Thought)".to_owned(),
                    UiEvent::Tutorial(_) | UiEvent::Panel { .. } => label.clone(),
                    UiEvent::CaptureCompleted(event) => format!(
                        "CaptureCompleted({})",
                        format!("{event:?}")
                            .split('(')
                            .next()
                            .expect("capture event label")
                    ),
                    _ => label.split('(').next().expect("event label").to_owned(),
                };
                *self
                    .event_counts
                    .entry(format!("{presenter:?}.{kind}"))
                    .or_default() += 1;
                let handling = match presenter {
                    PresenterId::Root => self.handle(source, event),
                    PresenterId::Chat => self.chat.handle(event),
                    PresenterId::Tutorial => self.tutorial.handle(event, self.model.main_focused),
                    PresenterId::Tray => self.tray.handle(event),
                    PresenterId::Avatar => self.avatar.handle(event),
                    PresenterId::Bubble => {
                        self.bubble
                            .handle_input(event, self.model.main_focused, self.chat.is_visible())
                            .await
                    }
                    PresenterId::Capture => self.capture.handle(event),
                    id => self
                        .windows
                        .iter_mut()
                        .find(|(registered, _)| *registered == id)
                        .expect("registered presenter")
                        .1
                        .handle(event),
                };
                match handling {
                    Handling::Handled(effects) => {
                        {
                            notices.push(UiEffect::Log(format!(
                                "ui: presenter={presenter:?} event={label} handled"
                            )));
                        }
                        break effects;
                    }
                    Handling::Bubble(next) => {
                        notices.push(UiEffect::Log(format!(
                            "ui: presenter={presenter:?} event={label} bubble"
                        )));
                        let Some(parent) = presenter.parent() else {
                            notices.push(UiEffect::Log(format!("ui: unhandled event={label}")));
                            break Vec::new();
                        };
                        presenter = parent;
                        event = *next;
                    }
                }
            };
            effects.extend(self.sync_observer_display_timer());
            for effect in notices
                .into_iter()
                .chain(effects)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                pipeline.pending.push_front(Pending::Effect {
                    origin: presenter,
                    effect,
                });
            }
        }
        let value = pipeline.value.take();
        Some((pipeline, Ok(value)))
    }

    fn apply_bubble_placement(&mut self, effect: &mut UiEffect) {
        match effect {
            UiEffect::BubbleRender {
                snapshot,
                layout,
                reply_anchor,
                ..
            } => {
                let previous_active = self.model.active_bubble_reply.clone();
                self.model
                    .bubble_reply_anchors
                    .retain(|id, _| snapshot.records.iter().any(|record| &record.id == id));
                if previous_active.as_deref() != snapshot.front_id.as_deref() {
                    if let Some(previous) = previous_active.as_ref() {
                        self.model.bubble_reply_anchors.remove(previous);
                    }
                    self.model.active_bubble_reply = None;
                }
                let next_active = snapshot
                    .front_id
                    .as_ref()
                    .cloned()
                    .filter(|id| self.model.bubble_reply_anchors.contains_key(id));
                *reply_anchor = next_active
                    .as_ref()
                    .and_then(|id| self.model.bubble_reply_anchors.get(id).copied());
                self.model.active_bubble_reply = next_active.clone();
                *layout |= previous_active != next_active;
            }
            UiEffect::BubbleResize { reply_anchor, .. } => {
                *reply_anchor = self
                    .model
                    .active_bubble_reply
                    .as_ref()
                    .and_then(|id| self.model.bubble_reply_anchors.get(id).copied());
            }
            _ => {}
        }
    }

    fn sync_observer_display_timer(&mut self) -> Vec<UiEffect> {
        let details_visible = self
            .windows
            .iter()
            .find(|(id, _)| *id == PresenterId::Details)
            .is_some_and(|(_, presenter)| presenter.is_visible());
        let observer = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.current().observer);
        let observer_active = observer.as_ref().is_some_and(|observer| {
            observer.phase == crate::snapshot::ObserverViewPhase::Thinking
                && observer.execution.is_some()
        });
        let execution_id = if details_visible && observer_active {
            observer.as_ref().and_then(|observer| {
                observer
                    .execution
                    .as_ref()
                    .map(|execution| execution.id.clone())
            })
        } else {
            None
        };
        self.schedule_observer_display_timer(details_visible, observer_active, execution_id)
    }

    fn schedule_observer_display_timer(
        &mut self,
        details_visible: bool,
        observer_active: bool,
        execution_id: Option<String>,
    ) -> Vec<UiEffect> {
        let execution_id = if details_visible && observer_active {
            execution_id
        } else {
            None
        };
        if self.observer_display_timer_scheduled
            && self.observer_display_execution_id == execution_id
        {
            return Vec::new();
        }

        if !self.observer_display_timer_scheduled
            && self.observer_display_execution_id.is_none()
            && execution_id.is_none()
        {
            return Vec::new();
        }

        self.observer_display_generation = self.observer_display_generation.saturating_add(1);
        self.observer_display_timer_scheduled = false;
        self.observer_display_execution_id = None;
        let Some(execution_id) = execution_id else {
            return Vec::new();
        };

        self.observer_display_timer_scheduled = true;
        self.observer_display_execution_id = Some(execution_id.clone());
        vec![UiEffect::Spawn(UiTask::Delay {
            duration: std::time::Duration::from_secs(5),
            event: UiEvent::ObserverDisplayTick {
                generation: self.observer_display_generation,
                execution_id,
            },
        })]
    }

    fn observer_display_tick(&mut self, generation: u64, execution_id: String) -> Vec<UiEffect> {
        if generation != self.observer_display_generation {
            return Vec::new();
        }
        self.observer_display_timer_scheduled = false;
        self.observer_display_execution_id = None;

        let details_visible = self
            .windows
            .iter()
            .find(|(id, _)| *id == PresenterId::Details)
            .is_some_and(|(_, presenter)| presenter.is_visible());
        let current_observer = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.current().observer);
        let observer_active = current_observer.as_ref().is_some_and(|observer| {
            observer.phase == crate::snapshot::ObserverViewPhase::Thinking
                && observer.execution.is_some()
        });
        let current_execution_id = current_observer
            .as_ref()
            .and_then(|observer| observer.execution.as_ref().map(|value| value.id.clone()));
        if !details_visible
            || !observer_active
            || current_execution_id.as_deref() != Some(execution_id.as_str())
        {
            return Vec::new();
        }

        vec![UiEffect::Deliver {
            child: PresenterId::Root,
            event: UiEvent::SnapshotCompleted(Box::new(
                crate::snapshot_presenter::SnapshotEvent::ObserverDisplayTick,
            )),
        }]
    }

    fn start_capture(
        &self,
        kind: CaptureKind,
        source: crate::command_guard::CommandSource,
    ) -> Vec<UiEffect> {
        let mut effects = Vec::new();
        if let Some(active) = self.model.active_operation {
            if active.kind != kind {
                effects.push(UiEffect::Run(UiTask::StopOperation {
                    kind: active.kind,
                    generation: active.generation,
                }));
            }
        }
        effects.push(UiEffect::Run(UiTask::StartOperation { kind, source }));
        effects
    }

    fn finish_external_submission(&mut self) -> Vec<UiEffect> {
        self.model.external_submissions_pending = self
            .model
            .external_submissions_pending
            .checked_sub(1)
            .expect("external submission completion without a pending submission");
        if self.model.external_submissions_pending > 0 {
            return Vec::new();
        }
        let notifications: Vec<_> = self.model.pending_notifications.drain(..).collect();
        if notifications.is_empty() {
            Vec::new()
        } else {
            vec![UiEffect::Spawn(UiTask::ReplayNotifications(notifications))]
        }
    }

    fn handle(&mut self, source: PresenterId, event: UiEvent) -> Handling {
        if matches!(
            event,
            UiEvent::NativeShutdown(crate::shutdown::ExitKind::Signal)
        ) {
            self.model.shutdown_signals = self.model.shutdown_signals.saturating_add(1);
            if self.model.shutdown_signals > 1 {
                return Handling::Handled(vec![UiEffect::ForceShutdown]);
            }
        }
        let effects = match event {
            event @ UiEvent::Tutorial(_) => vec![UiEffect::Deliver {
                child: PresenterId::Tutorial,
                event,
            }],
            event @ UiEvent::PresenceTickCompleted { .. } => vec![UiEffect::Deliver {
                child: PresenterId::Chat,
                event,
            }],
            event @ UiEvent::FactCandidateLoaded(_) => vec![UiEffect::Deliver {
                child: PresenterId::Bubble,
                event,
            }],
            event @ (UiEvent::BubbleExpiry(_)
            | UiEvent::BubbleEdgePoll { .. }
            | UiEvent::BubbleEdgeRecallReset
            | UiEvent::BubbleDisplaysChanged
            | UiEvent::BubbleWindowRemoved(_)
            | UiEvent::ThoughtObserved { .. }
            | UiEvent::ThoughtFlushExpired(_)
            | UiEvent::ThoughtClear { .. }) => vec![UiEffect::Deliver {
                child: PresenterId::Bubble,
                event,
            }],
            UiEvent::TrayMounted => {
                let snapshot = self
                    .snapshot
                    .as_ref()
                    .expect("snapshot presenter is initialized before tray mount")
                    .current();
                vec![UiEffect::Deliver {
                    child: PresenterId::Tray,
                    event: UiEvent::TrayReady(Arc::new(snapshot)),
                }]
            }
            event @ UiEvent::TrayReady(_) => vec![UiEffect::Deliver {
                child: PresenterId::Tray,
                event,
            }],
            UiEvent::WindowHideFailed { view, error } => vec![UiEffect::Deliver {
                child: view,
                event: UiEvent::WindowHideFailed { view, error },
            }],
            UiEvent::SpeechFailureExpired {
                generation,
                failure_id,
            } => self
                .snapshot
                .as_mut()
                .expect("snapshot presenter is initialized before accepting input")
                .expire_speech(generation, failure_id),
            UiEvent::SnapshotCompleted(event) => self
                .snapshot
                .as_mut()
                .expect("snapshot presenter is initialized before accepting input")
                .complete(*event),
            UiEvent::ObserverDisplayTick {
                generation,
                execution_id,
            } => self.observer_display_tick(generation, execution_id),
            UiEvent::SnapshotResult(input) => self
                .snapshot
                .as_mut()
                .expect("snapshot presenter is initialized before accepting input")
                .handle(*input),
            UiEvent::UserCommand(command) => vec![UiEffect::Deliver {
                child: command.owner(),
                event: UiEvent::UserCommand(command),
            }],
            UiEvent::CommandFinished { owner, completion } => vec![UiEffect::Deliver {
                child: owner,
                event: UiEvent::CommandFinished { owner, completion },
            }],
            UiEvent::WorkOffer(event) => self.work_offer.handle(event),
            event @ UiEvent::ModelSaved { .. } => vec![UiEffect::Deliver {
                child: PresenterId::ModelPicker,
                event,
            }],
            event @ (UiEvent::Placement(_) | UiEvent::ChatInputActive(_) | UiEvent::UnreadRead) => {
                vec![UiEffect::Deliver {
                    child: PresenterId::Chat,
                    event,
                }]
            }
            event @ (UiEvent::BubbleAck { .. }
            | UiEvent::BubbleSnapshot(_)
            | UiEvent::BubbleQuery(_)) => {
                vec![UiEffect::Deliver {
                    child: PresenterId::Bubble,
                    event,
                }]
            }

            event @ UiEvent::ChatProjection(_) => vec![UiEffect::Deliver {
                child: PresenterId::Chat,
                event,
            }],
            event @ (UiEvent::CaptureCompleted(_)
            | UiEvent::WakeRecognizing { .. }
            | UiEvent::WakeStart { .. }
            | UiEvent::WakeFinal { .. }
            | UiEvent::WakeIdle(_)
            | UiEvent::WakeIdleFailed(_)
            | UiEvent::PopupWindow { .. }) => {
                let mut effects = Vec::new();
                if let UiEvent::CaptureCompleted(completed) = &event {
                    if let crate::capture::CaptureEvent::Applied(applied) = completed.as_ref() {
                        match &applied.completion {
                            crate::capture::effects::CaptureOutput::Presented {
                                view: UiView::CapturePopup,
                                generation,
                            } if applied.result.is_err() => {
                                self.model.capture_popup_positions.remove(generation);
                                effects.extend(self.activation.transition(
                                    crate::activation_policy::ActivationInput::PopupFailed(
                                        *generation,
                                    ),
                                ));
                            }
                            crate::capture::effects::CaptureOutput::Hidden {
                                generation,
                                sent: false,
                                ..
                            } => {
                                self.model.capture_popup_positions.remove(generation);
                            }
                            _ => {}
                        }
                    }
                }
                effects.push(UiEffect::Deliver {
                    child: PresenterId::Capture,
                    event,
                });
                effects
            }
            UiEvent::EffectCompleted(result) => vec![UiEffect::Complete(result)],
            UiEvent::Window { view, event } => {
                let mut effects = Vec::new();
                match &event {
                    PresentationEvent::Open(WindowRequest::PreparedMain(_)) => {}
                    PresentationEvent::Open(_) => {
                        effects.extend(
                            navigation_children()
                                .filter(|other| *other != view)
                                .map(|other| window(other, PresentationEvent::Hide)),
                        );
                    }
                    PresentationEvent::Hide => {
                        effects.extend(
                            view.attached_windows()
                                .iter()
                                .map(|child| window(*child, PresentationEvent::Hide)),
                        );
                    }
                    PresentationEvent::Loaded { .. } | PresentationEvent::CancelLoad { .. } => {}
                }
                effects.push(UiEffect::Deliver {
                    child: view,
                    event: UiEvent::Window { view, event },
                });
                effects
            }
            UiEvent::Refreshed { view, result } => vec![UiEffect::Deliver {
                child: view,
                event: UiEvent::Refreshed { view, result },
            }],
            UiEvent::PopupProtection { generation, active } => {
                if active {
                    self.model.protected_popup = Some(generation);
                } else if self.model.protected_popup == Some(generation) {
                    self.model.protected_popup = None;
                }
                Vec::new()
            }
            UiEvent::InterruptCapture(false) | UiEvent::InterruptCaptureForConversationSelect
                if self.model.protected_popup.is_some() =>
            {
                vec![UiEffect::RejectInput]
            }
            UiEvent::InterruptCaptureForConversationSelect => {
                vec![UiEffect::Run(UiTask::InterruptCapture(false))]
            }
            UiEvent::InterruptCapture(selection_only) => {
                let mut effects = if selection_only {
                    Vec::new()
                } else {
                    hide_navigation()
                };
                effects.push(UiEffect::Run(UiTask::InterruptCapture(selection_only)));
                effects
            }
            UiEvent::GlobalShortcut { shortcut, pressed } => {
                vec![UiEffect::Run(UiTask::ResolveShortcut { shortcut, pressed })]
            }
            UiEvent::ShortcutResolved {
                action,
                pressed,
                voice_mode,
                popup_generation,
            } => {
                use crate::capture::ShortcutAction;
                let event = match action {
                    Some(ShortcutAction::CaptureRegion) if pressed => {
                        UiEvent::Shortcut(CaptureKind::Image)
                    }
                    Some(ShortcutAction::SendText) if pressed => {
                        UiEvent::Shortcut(CaptureKind::Text)
                    }
                    Some(ShortcutAction::TogglePanel) if pressed => UiEvent::ToggleMain,
                    Some(ShortcutAction::Microphone) if pressed => {
                        let recording = self
                            .snapshot
                            .as_ref()
                            .is_some_and(|snapshot| snapshot.speech_phase() == "recording");
                        if voice_mode == "toggle" && recording {
                            UiEvent::Voice(VoiceAction::Finish)
                        } else {
                            UiEvent::Shortcut(CaptureKind::Voice)
                        }
                    }
                    Some(ShortcutAction::Microphone) if voice_mode != "toggle" => {
                        UiEvent::Voice(VoiceAction::Finish)
                    }
                    Some(ShortcutAction::PopupCancel) if pressed => {
                        if let Some(generation) = popup_generation {
                            return Handling::Handled(vec![UiEffect::Deliver {
                                child: PresenterId::Capture,
                                event: UiEvent::CaptureCancel {
                                    generation,
                                    source: crate::capture::CancelSource::Esc,
                                },
                            }]);
                        }
                        return Handling::Handled(Vec::new());
                    }
                    Some(ShortcutAction::SpeechCancel) if pressed => {
                        UiEvent::Voice(VoiceAction::Cancel)
                    }
                    Some(ShortcutAction::ToggleAvatar) if pressed => {
                        UiEvent::AvatarVisibility(None)
                    }
                    Some(ShortcutAction::ToggleWatch) if pressed => {
                        return Handling::Handled(vec![UiEffect::Run(UiTask::ToggleWatch)])
                    }
                    Some(ShortcutAction::CopyLastReply) if pressed => {
                        return Handling::Handled(vec![UiEffect::Run(UiTask::CopyLastReply)])
                    }
                    _ => return Handling::Handled(Vec::new()),
                };
                return self.handle(source, event);
            }
            UiEvent::Shortcut(kind)
                if self.model.protected_popup.is_some()
                    && self
                        .model
                        .active_operation
                        .is_none_or(|active| active.kind != kind) =>
            {
                vec![UiEffect::RejectInput]
            }
            UiEvent::Voice(VoiceAction::Start(_)) if self.model.protected_popup.is_some() => {
                vec![UiEffect::RejectInput]
            }
            UiEvent::Shortcut(kind) => {
                if let Some(snapshot) = self.snapshot.as_mut() {
                    snapshot.input_started();
                }
                let source = if source == PresenterId::Chat {
                    crate::command_guard::CommandSource::IpcMain
                } else {
                    crate::command_guard::CommandSource::GlobalShortcut
                };
                self.start_capture(kind, source)
            }
            UiEvent::Activation(input) => {
                let popup_position = match &input {
                    crate::activation_policy::ActivationInput::PopupShown {
                        generation,
                        result: Ok(position),
                    } if self.activation.is_preparing_popup(*generation) => {
                        Some((*generation, *position))
                    }
                    _ => None,
                };
                let effects = self.activation.transition(input);
                if let Some((generation, position)) = popup_position {
                    self.model.capture_popup_positions.clear();
                    self.model
                        .capture_popup_positions
                        .insert(generation, position);
                }
                effects
            }
            UiEvent::OtherApplicationActivated => self
                .activation
                .transition(crate::activation_policy::ActivationInput::OtherApplicationActivated),
            UiEvent::ApplicationDeactivated => self
                .activation
                .transition(crate::activation_policy::ActivationInput::Deactivated),
            UiEvent::Voice(VoiceAction::Start(source)) => {
                if let Some(snapshot) = self.snapshot.as_mut() {
                    snapshot.input_started();
                }
                let mut effects = if source == crate::speech::SpeechSource::Composer {
                    hide_navigation_children()
                } else {
                    hide_navigation()
                };
                if let Some(active) = self.model.active_operation {
                    if active.kind != CaptureKind::Voice {
                        effects.push(UiEffect::Run(UiTask::StopOperation {
                            kind: active.kind,
                            generation: active.generation,
                        }));
                    }
                }
                effects.push(UiEffect::Run(UiTask::Voice(VoiceAction::Start(source))));
                effects
            }
            UiEvent::Voice(action) => {
                let mut effects = Vec::new();
                if action == VoiceAction::Cancel {
                    effects.push(UiEffect::Deliver {
                        child: PresenterId::Capture,
                        event: UiEvent::PopupWindow {
                            view: crate::ui_events::UiView::SpeechPopup,
                            event: PresentationEvent::Hide,
                        },
                    });
                }
                effects.push(UiEffect::Run(UiTask::Voice(action)));
                effects
            }
            UiEvent::OperationStarted { kind, generation } => {
                if generation > self.model.completed_generation {
                    self.model.active_operation = Some(ActiveOperation { kind, generation });
                }
                Vec::new()
            }
            UiEvent::OperationEnded { kind, generation } => {
                self.model.completed_generation = self.model.completed_generation.max(generation);
                if self.model.active_operation == Some(ActiveOperation { kind, generation }) {
                    self.model.active_operation = None;
                }
                Vec::new()
            }
            UiEvent::SpeechTranscript { generation, text } => vec![UiEffect::Deliver {
                child: PresenterId::Chat,
                event: UiEvent::SpeechTranscript { generation, text },
            }],
            UiEvent::SubmitInput(input) => {
                self.model.external_submissions_pending += 1;
                vec![UiEffect::Deliver {
                    child: PresenterId::Chat,
                    event: UiEvent::SubmitInput(input),
                }]
            }
            UiEvent::ExternalInputAccepted {
                id,
                kind,
                capture_generation,
                tutorial_run_id,
            } => {
                if let Some(position) = capture_generation
                    .and_then(|generation| self.model.capture_popup_positions.remove(&generation))
                {
                    self.model
                        .external_input_positions
                        .insert(id.clone(), position);
                }
                self.model.external_input_ids.insert(id);
                let mut effects = vec![UiEffect::Deliver {
                    child: PresenterId::Tutorial,
                    event: crate::tutorial_progress_presenter::event(
                        crate::tutorial_progress_presenter::ProgressEvent::ExternalInputAccepted {
                            kind,
                            tutorial_run_id,
                        },
                    ),
                }];
                effects.extend(self.finish_external_submission());
                effects
            }
            UiEvent::ExternalInputSubmitFailed(error) => {
                let mut effects = self.finish_external_submission();
                effects.push(UiEffect::Fail(error));
                effects
            }
            UiEvent::ExternalInputDelivered(ids) => {
                self.model.external_input_ids.retain(|id| !ids.contains(id));
                self.model
                    .external_input_positions
                    .retain(|id, _| !ids.contains(id));
                Vec::new()
            }
            UiEvent::BubbleTypingTick(epoch) => vec![UiEffect::Deliver {
                child: PresenterId::Bubble,
                event: UiEvent::BubbleTypingTick(epoch),
            }],
            UiEvent::BubbleHideExpired(generation) => vec![UiEffect::Deliver {
                child: PresenterId::Bubble,
                event: UiEvent::BubbleHideExpired(generation),
            }],
            UiEvent::RequestFocus if self.model.active_operation.is_none() => match source {
                PresenterId::Chat => {
                    vec![window(source, PresentationEvent::Open(WindowRequest::Main))]
                }
                PresenterId::Details => vec![window(
                    source,
                    PresentationEvent::Open(WindowRequest::Details),
                )],
                PresenterId::Settings => vec![window(
                    source,
                    PresentationEvent::Open(WindowRequest::Settings { section: None }),
                )],
                PresenterId::ModelPicker => vec![window(
                    source,
                    PresentationEvent::Open(WindowRequest::ModelPicker),
                )],
                _ => vec![deliver(source, ViewCommand::Front)],
            },
            UiEvent::RequestFocus => Vec::new(),
            UiEvent::PointerPassthrough(window)
                if self.model.active_operation.is_none() && !self.operation_busy =>
            {
                vec![
                    UiEffect::Pointer(false, Some(window.clone())),
                    UiEffect::Run(UiTask::Delay {
                        duration: std::time::Duration::from_millis(300),
                        event: UiEvent::RestorePointer(window),
                    }),
                ]
            }
            UiEvent::PointerPassthrough(_) => Vec::new(),
            UiEvent::RestorePointer(window)
                if self.model.active_operation.is_none() && !self.operation_busy =>
            {
                vec![UiEffect::Deliver {
                    child: PresenterId::Bubble,
                    event: UiEvent::RestorePointer(window),
                }]
            }
            UiEvent::RestorePointer(window) => vec![UiEffect::Run(UiTask::Delay {
                duration: std::time::Duration::from_millis(300),
                event: UiEvent::RestorePointer(window),
            })],
            UiEvent::NotificationRequested {
                record,
                target,
                context,
                reply,
                ..
            } => {
                let external_input_ids: Vec<String> = record
                    .caused_by_ids
                    .iter()
                    .filter(|id| self.model.external_input_ids.contains(*id))
                    .cloned()
                    .collect();
                let latest_is_external = record
                    .caused_by
                    .as_ref()
                    .is_some_and(|id| external_input_ids.contains(id));
                let reply_anchor = if latest_is_external {
                    record
                        .caused_by
                        .as_ref()
                        .and_then(|id| self.model.external_input_positions.remove(id))
                } else {
                    self.model
                        .external_input_ids
                        .retain(|id| !record.caused_by_ids.contains(id));
                    self.model
                        .external_input_positions
                        .retain(|id, _| !record.caused_by_ids.contains(id));
                    None
                };
                let external_input_ids = if latest_is_external {
                    external_input_ids
                } else {
                    Vec::new()
                };
                if external_input_ids.is_empty() && self.model.external_submissions_pending > 0 {
                    self.model
                        .pending_notifications
                        .push_back(UiEvent::NotificationRequested {
                            record,
                            target,
                            context,
                            reply,
                            external_input_ids,
                        });
                    Vec::new()
                } else {
                    if let Some(anchor) = reply_anchor {
                        self.model
                            .bubble_reply_anchors
                            .insert(record.id.clone(), anchor);
                    }
                    vec![UiEffect::Deliver {
                        child: PresenterId::Bubble,
                        event: UiEvent::NotificationRequested {
                            record,
                            target,
                            context,
                            reply,
                            external_input_ids,
                        },
                    }]
                }
            }
            event @ (UiEvent::OsNotificationPrepared { .. }
            | UiEvent::BubbleClickPrepared { .. }
            | UiEvent::BubbleClickCompleted(_)
            | UiEvent::BubbleMutation { .. }
            | UiEvent::BubbleWindow(_)
            | UiEvent::NotificationFinished(_)
            | UiEvent::ThoughtRequested { .. }
            | UiEvent::BubbleRequested { .. }
            | UiEvent::ResetPromptRequested
            | UiEvent::BubbleRendererReady { .. }
            | UiEvent::BubbleRefresh) => vec![UiEffect::Deliver {
                child: PresenterId::Bubble,
                event,
            }],
            event @ (UiEvent::AvatarVisibility(_)
            | UiEvent::AvatarWindow(_)
            | UiEvent::AvatarRead { .. }
            | UiEvent::AvatarRenderFailed { .. }
            | UiEvent::AvatarApplied { .. }) => vec![UiEffect::Deliver {
                child: PresenterId::Avatar,
                event,
            }],
            UiEvent::EmptyClipboard => vec![UiEffect::Run(UiTask::EmptyClipboardNotice(
                if self.chat.is_visible() && self.model.main_focused {
                    crate::capture_notice::NoticeTarget::Status
                } else {
                    crate::capture_notice::NoticeTarget::Bubble
                },
            ))],
            UiEvent::FocusComposer => vec![deliver(PresenterId::Chat, ViewCommand::FocusInput)],
            UiEvent::SelectConversation(id) => {
                let mut effects = hide_navigation_children();
                effects.push(UiEffect::SelectConversation(id.clone()));
                effects.push(UiEffect::Deliver {
                    child: PresenterId::Chat,
                    event: UiEvent::Conversation(
                        crate::conversation_presenter::ConversationEvent::Selected(id),
                    ),
                });
                effects
            }
            UiEvent::OpenMain => vec![window(
                PresenterId::Chat,
                PresentationEvent::Open(WindowRequest::Main),
            )],
            UiEvent::Present(ViewCommand::Hide) => {
                vec![deliver(PresenterId::Bubble, ViewCommand::Hide)]
            }
            UiEvent::ToggleMain => {
                if self.chat.presentation() == PresentationState::Hidden {
                    vec![window(
                        PresenterId::Chat,
                        PresentationEvent::Open(WindowRequest::Main),
                    )]
                } else {
                    vec![window(PresenterId::Chat, PresentationEvent::Hide)]
                }
            }
            UiEvent::MainVisibility(visible) => {
                if !visible {
                    self.model.main_focused = false;
                }
                vec![
                    UiEffect::MainFocus(self.model.main_focused),
                    UiEffect::Deliver {
                        child: PresenterId::Bubble,
                        event: UiEvent::MainVisibility(visible),
                    },
                    UiEffect::Deliver {
                        child: PresenterId::Chat,
                        event: UiEvent::MainVisibility(visible),
                    },
                ]
            }
            UiEvent::MainFocused(focused) => {
                self.model.main_focused = focused;
                let mut effects = vec![UiEffect::MainFocus(focused)];
                if focused {
                    effects.push(deliver(PresenterId::Bubble, ViewCommand::Hide));
                }
                effects
            }
            UiEvent::MainWindowGeometryChanged(geometry) => vec![UiEffect::Deliver {
                child: PresenterId::Chat,
                event: UiEvent::MainWindowGeometryChanged(geometry),
            }],
            UiEvent::MainActiveSpaceChanged(active) => vec![
                UiEffect::Deliver {
                    child: PresenterId::Bubble,
                    event: UiEvent::MainActiveSpaceChanged(active),
                },
                UiEffect::Deliver {
                    child: PresenterId::Chat,
                    event: UiEvent::MainActiveSpaceChanged(active),
                },
            ],
            UiEvent::ThoughtWindowOperationCompleted { operation, result } => {
                vec![UiEffect::Deliver {
                    child: PresenterId::Chat,
                    event: UiEvent::ThoughtWindowOperationCompleted { operation, result },
                }]
            }
            UiEvent::ThoughtWindowStateObserved(result) => vec![UiEffect::Deliver {
                child: PresenterId::Chat,
                event: UiEvent::ThoughtWindowStateObserved(result),
            }],
            UiEvent::SnapshotUpdated(snapshot) => {
                if snapshot.revision < self.model.snapshot_revision {
                    return Handling::Handled(vec![UiEffect::Log(format!(
                        "ui: presenter=Root event=SnapshotUpdated(revision={}) ignored=true reason=stale-revision current={}",
                        snapshot.revision, self.model.snapshot_revision
                    ))]);
                }
                self.model.snapshot_revision = snapshot.revision;
                self.work_offer.observe(&snapshot);
                let mut effects: Vec<_> = self.work_offer.deliver();
                effects.extend(
                    [
                        PresenterId::Chat,
                        PresenterId::Capture,
                        PresenterId::Details,
                        PresenterId::BrainActivity,
                        PresenterId::ModelPicker,
                        PresenterId::Avatar,
                        PresenterId::Bubble,
                    ]
                    .into_iter()
                    .map(|child| UiEffect::Deliver {
                        child,
                        event: UiEvent::SnapshotUpdated(snapshot.clone()),
                    }),
                );
                effects.insert(
                    0,
                    UiEffect::Deliver {
                        child: PresenterId::Tray,
                        event: UiEvent::SnapshotUpdated(snapshot.clone()),
                    },
                );
                effects
            }
            UiEvent::ConnectomeDownloadUpdated(snapshot) => {
                if snapshot.revision < self.model.snapshot_revision {
                    return Handling::Handled(vec![]);
                }
                self.model.snapshot_revision = snapshot.revision;
                vec![UiEffect::Deliver {
                    child: PresenterId::Chat,
                    event: UiEvent::SnapshotUpdated(snapshot),
                }]
            }
            UiEvent::OpenSettings => vec![window(
                PresenterId::Settings,
                PresentationEvent::Open(WindowRequest::Settings { section: None }),
            )],
            UiEvent::OpenSettingsAt(section) => vec![window(
                PresenterId::Settings,
                PresentationEvent::Open(WindowRequest::Settings {
                    section: Some(section),
                }),
            )],
            UiEvent::OpenBrainActivity => vec![window(
                PresenterId::BrainActivity,
                PresentationEvent::Open(WindowRequest::BrainActivity),
            )],
            UiEvent::OpenDetails => vec![window(
                PresenterId::Details,
                PresentationEvent::Open(WindowRequest::Details),
            )],
            UiEvent::OpenModelPicker => vec![window(
                PresenterId::ModelPicker,
                PresentationEvent::Open(WindowRequest::ModelPicker),
            )],
            UiEvent::Close if source != PresenterId::Root => {
                vec![window(source, PresentationEvent::Hide)]
            }
            event @ (UiEvent::Shutdown | UiEvent::NativeShutdown(_)) => {
                vec![match event {
                    UiEvent::NativeShutdown(kind) => UiEffect::Run(UiTask::NativeShutdown(kind)),
                    _ => UiEffect::Run(UiTask::Shutdown),
                }]
            }
            UiEvent::Panel {
                owner,
                request,
                reply,
            } => vec![UiEffect::Deliver {
                child: owner,
                event: UiEvent::Panel {
                    owner,
                    request,
                    reply,
                },
            }],
            event @ (UiEvent::SettingsPreview { .. } | UiEvent::SettingsPreviewCompleted(_)) => {
                vec![UiEffect::Deliver {
                    child: PresenterId::Settings,
                    event,
                }]
            }
            event @ (UiEvent::AvatarScene(_)
            | UiEvent::AvatarMotionsChanged
            | UiEvent::AvatarPreview(_)) => vec![UiEffect::Deliver {
                child: PresenterId::Avatar,
                event,
            }],
            event @ UiEvent::MotionSettings(_) => vec![UiEffect::Deliver {
                child: PresenterId::Settings,
                event,
            }],
            UiEvent::ChatLoaded(snapshot) => {
                self.work_offer.observe(&snapshot);
                vec![
                    UiEffect::Deliver {
                        child: PresenterId::Chat,
                        event: UiEvent::ChatLoaded(snapshot),
                    },
                    self.work_offer.deliver_to(PresenterId::Chat),
                ]
            }
            event @ (UiEvent::Composer(_)
            | UiEvent::Conversation(_)
            | UiEvent::WorkApproval(_)
            | UiEvent::App(_)
            | UiEvent::StatusDeadline(_)) => vec![UiEffect::Deliver {
                child: PresenterId::Chat,
                event,
            }],
            event @ UiEvent::BubbleView(_) => vec![UiEffect::Deliver {
                child: PresenterId::Bubble,
                event,
            }],
            event @ UiEvent::ModelPicker(_) => vec![UiEffect::Deliver {
                child: PresenterId::ModelPicker,
                event,
            }],
            event => return Handling::Bubble(Box::new(event)),
        };
        Handling::Handled(effects)
    }
}

fn deliver(child: PresenterId, command: ViewCommand) -> UiEffect {
    UiEffect::Deliver {
        child,
        event: UiEvent::Present(command),
    }
}

fn is_ancestor(ancestor: PresenterId, id: PresenterId) -> bool {
    let mut current = id.parent();
    while let Some(parent) = current {
        if parent == ancestor {
            return true;
        }
        current = parent.parent();
    }
    false
}

fn inspect_deliver(origin: PresenterId, child: PresenterId, event: &UiEvent) -> Result<(), String> {
    let permitted = origin == PresenterId::Root
        || child == origin
        || is_ancestor(child, origin)
        || is_ancestor(origin, child);
    if permitted {
        return Ok(());
    }
    Err(format!(
        "ui: deliver rejected origin={origin:?} target={child:?} event={} reason=out-of-hierarchy",
        event.label()
    ))
}

fn reject_deliver(pipeline: &mut Pipeline, reason: String) {
    #[cfg(debug_assertions)]
    {
        let _ = &pipeline;
        panic!("{reason}");
    }
    #[cfg(not(debug_assertions))]
    pipeline.pending.push_front(Pending::Effect {
        origin: PresenterId::Root,
        effect: UiEffect::Log(reason),
    });
}

fn window(view: PresenterId, event: crate::ui_load::WindowEvent) -> UiEffect {
    UiEffect::Deliver {
        child: PresenterId::Root,
        event: UiEvent::Window { view, event },
    }
}

fn navigation_children() -> impl Iterator<Item = PresenterId> {
    [
        PresenterId::Settings,
        PresenterId::Details,
        PresenterId::ModelPicker,
    ]
    .into_iter()
}

fn hide_navigation_children() -> Vec<UiEffect> {
    navigation_children()
        .map(|view| window(view, PresentationEvent::Hide))
        .collect()
}

pub(crate) fn hide_navigation() -> Vec<UiEffect> {
    vec![
        window(PresenterId::Chat, PresentationEvent::Hide),
        window(PresenterId::Details, PresentationEvent::Hide),
    ]
}

enum Pending {
    Event(PresenterId, UiEvent),
    Effect {
        origin: PresenterId,
        effect: UiEffect,
    },
}

struct Pipeline {
    pending: std::collections::VecDeque<Pending>,
    reply: Option<oneshot::Sender<Result<Option<String>, String>>>,
    value: Option<String>,
    operation: bool,
    completion: mpsc::UnboundedSender<RootMessage>,
}

impl Pipeline {
    fn new(envelope: Envelope) -> Self {
        let operation = matches!(
            envelope.event,
            UiEvent::GlobalShortcut { .. }
                | UiEvent::Shortcut(_)
                | UiEvent::Voice(_)
                | UiEvent::RequestFocus
                | UiEvent::Shutdown
        );
        Self {
            pending: std::collections::VecDeque::from([Pending::Event(
                envelope.presenter,
                envelope.event,
            )]),
            reply: envelope.reply,
            value: None,
            operation,
            completion: envelope.completion,
        }
    }
}

async fn run_task(port: &impl UiPort, task: UiTask) -> Result<EffectResult, String> {
    match task {
        UiTask::Activation(task) => task.run().await,
        UiTask::SubmitInput(input) => match port.run(UiTask::SubmitInput(input)).await {
            Ok(result) => Ok(result),
            Err(error) => Ok(EffectResult {
                events: vec![UiEvent::ExternalInputSubmitFailed(error)],
                value: None,
            }),
        },
        UiTask::ReplayNotifications(events) => Ok(EffectResult {
            events,
            value: None,
        }),
        task => port.run(task).await,
    }
}
