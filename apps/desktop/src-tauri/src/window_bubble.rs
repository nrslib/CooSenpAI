use coosenpai_core::ports::{BubbleDisplay, RuntimeLogger, ScreenPoint};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager, WebviewWindow};

const DISPLAY_WINDOW_PREFIX: &str = "bubble-display-";

pub(crate) fn is_bubble_window(label: &str) -> bool {
    label == "bubble" || display_window_uuid(label).is_some()
}

fn display_window_uuid(label: &str) -> Option<&str> {
    let (uuid, instance) = label.strip_prefix(DISPLAY_WINDOW_PREFIX)?.split_once('_')?;
    coosenpai_core::config::bubble_display_uuid(&format!("display:{uuid}"))?;
    uuid::Uuid::parse_str(instance).ok()?;
    Some(uuid)
}

fn single_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    app.get_webview_window("bubble")
        .ok_or(tauri::Error::WindowNotFound)
}

#[derive(Default)]
pub(crate) struct BubbleWindows {
    displays: Arc<Mutex<DisplayWindows>>,
}

struct DisplayWindows<W = WebviewWindow> {
    attached: HashMap<String, DisplayWindow<W>>,
    reclaiming: HashMap<String, ReclaimingWindow>,
    showing_single: bool,
}

impl<W> Default for DisplayWindows<W> {
    fn default() -> Self {
        Self {
            attached: HashMap::new(),
            reclaiming: HashMap::new(),
            showing_single: false,
        }
    }
}

struct DisplayWindow<W> {
    window: W,
    ready: bool,
}

struct ReclaimingWindow {
    label: String,
    // Only successfully configured windows can return to the drawing targets.
    ready: Option<bool>,
    close_requested: bool,
}

impl BubbleWindows {
    fn windows(&self, app: &AppHandle) -> tauri::Result<Vec<WebviewWindow>> {
        let displays = self.displays.lock().expect("bubble windows");
        if displays.showing_single || displays.attached.is_empty() {
            return Ok(vec![single_window(app)?]);
        }
        Ok(displays
            .attached
            .values()
            .filter(|entry| entry.ready)
            .map(|entry| entry.window.clone())
            .collect())
    }

    pub(crate) fn window(
        &self,
        app: &AppHandle,
        label: &str,
    ) -> tauri::Result<Option<WebviewWindow>> {
        Ok(self
            .windows(app)?
            .into_iter()
            .find(|window| window.label() == label))
    }

    pub(crate) fn emit(
        &self,
        app: &AppHandle,
        event: &str,
        payload: &impl serde::Serialize,
    ) -> tauri::Result<()> {
        for window in self.windows(app)? {
            crate::webview_event::emit_to(app, window.label(), event, payload)?;
        }
        Ok(())
    }

    pub(crate) fn set_pointer(
        &self,
        app: &AppHandle,
        enabled: bool,
        label: Option<&str>,
    ) -> tauri::Result<()> {
        for window in self.windows(app)? {
            if label.is_none_or(|label| window.label() == label) {
                window.set_ignore_cursor_events(!enabled)?;
            }
        }
        Ok(())
    }

    pub(crate) fn hide(&self, app: &AppHandle) -> tauri::Result<()> {
        for window in self.windows(app)? {
            crate::webview_event::emit_to(app, window.label(), "coosenpai:bubble:clear", &())?;
            window.hide()?;
        }
        Ok(())
    }

    pub(crate) async fn show(&self, app: &AppHandle) -> Result<(), String> {
        if self
            .displays
            .lock()
            .expect("bubble windows")
            .attached
            .is_empty()
        {
            let window = single_window(app).map_err(|error| error.to_string())?;
            crate::windows::window_focus::present_window(&window).await?;
        }
        Ok(())
    }

    pub(crate) fn focus_target(&self, app: &AppHandle) -> tauri::Result<WebviewWindow> {
        let windows = self.windows(app)?;
        if windows.len() == 1 {
            return Ok(windows.into_iter().next().expect("one window"));
        }
        run_on_main(app.clone(), move || {
            let port = crate::platform::bubble_display();
            let cursor = port
                .cursor_point()
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            let displays = port
                .displays()
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            let uuid = displays
                .iter()
                .find(|display| MonitorArea::from(display.bounds).contains(cursor))
                .map(|display| display.uuid.as_str());
            windows
                .into_iter()
                .find(|window| display_window_uuid(window.label()) == uuid)
                .ok_or(tauri::Error::WindowNotFound)
        })
    }

    pub(crate) fn renderer_ready(&self, label: &str) {
        if let Some(uuid) = display_window_uuid(label) {
            self.displays
                .lock()
                .expect("bubble windows")
                .renderer_ready(uuid, label, |window| window.label() == label);
        }
    }

    pub(crate) fn render(
        &self,
        app: &AppHandle,
        snapshot: Arc<crate::bubbles::BubbleSnapshot>,
        display: String,
        layout: bool,
        reply_anchor: Option<ScreenPoint>,
    ) -> tauri::Result<()> {
        let app = app.clone();
        let display_windows = self.displays.clone();
        run_on_main(app.clone(), move || {
            let mut mirrors = display_windows.lock().expect("bubble windows");
            let has_content = !snapshot.records.is_empty();
            let displays = if display == "all"
                && (has_content || !mirrors.attached.is_empty() || mirrors.showing_single)
            {
                crate::platform::bubble_display()
                    .displays()
                    .map_err(|error| anyhow::anyhow!(error.to_string()))?
            } else {
                Vec::new()
            };
            let find = |label: &str| find_display_window(&app, label);
            mirrors.retry_reclamation(if has_content { &displays } else { &[] }, find, |window| {
                request_display_close(&app, window)
            });
            mirrors.close_unused_displays(&displays, |window, ready| {
                if let Some(state) = app.try_state::<Arc<crate::state::DesktopState>>() {
                    state.ui.input(
                        crate::ui_events::UiView::Bubble,
                        crate::ui_events::UiEvent::BubbleWindowRemoved(window.label().to_owned()),
                    );
                }
                reclaim_display(&app, window, Some(ready))
            });
            let single = single_window(&app)?;
            if display != "all" {
                mirrors.showing_single = false;
                if layout {
                    update_layout(&single, &snapshot.position, &display, reply_anchor)?;
                }
                return emit_snapshot(&app, &single, &snapshot);
            }
            let frames = display_frames(&displays, &snapshot.position, 104.0);
            for (uuid, area, frame) in &frames {
                let reused = if has_content && !mirrors.attached.contains_key(*uuid) {
                    mirrors.attach_display(
                        uuid,
                        find,
                        || {
                            let label =
                                format!("{DISPLAY_WINDOW_PREFIX}{uuid}_{}", uuid::Uuid::new_v4());
                            let window = crate::windows::build_bubble_window(&app, &label)?;
                            watch_display_window(&app, &display_windows, uuid, &window);
                            Ok(window)
                        },
                        |window| {
                            crate::windows::configure_bubble_window(window)?;
                            apply_frame(window, *frame)
                        },
                        |window| reclaim_display(&app, window, None),
                    )?
                } else {
                    false
                };
                if layout || reused {
                    if let Some(entry) = mirrors.attached.get(*uuid) {
                        layout_display_window(&entry.window, *area, &snapshot.position)?;
                    }
                }
            }
            let single_visible = single.is_visible()?;
            let (render_single, show_displays) =
                mirrors.render_targets(&displays, has_content, single_visible);
            let mut shown = 0;
            let mut visibility_changed = false;
            if render_single {
                if layout || !mirrors.showing_single {
                    if let Some(area) = single_renderer_area(&single, &displays)? {
                        layout_display_window(&single, area, &snapshot.position)?;
                    }
                }
                emit_snapshot(&app, &single, &snapshot)?;
                if !single_visible {
                    show_display_window(&single)?;
                    visibility_changed = true;
                }
                shown += 1;
            }
            // During hotplug, visible windows keep updating while a new renderer loads.
            for (uuid, ..) in frames {
                let Some(entry) = mirrors.attached.get(uuid).filter(|entry| entry.ready) else {
                    continue;
                };
                let window = &entry.window;
                let visible = window.is_visible()?;
                if !(visible || show_displays) {
                    continue;
                }
                emit_snapshot(&app, window, &snapshot)?;
                if !visible {
                    show_display_window(window)?;
                    visibility_changed = true;
                }
                shown += 1;
            }
            // Keep the single renderer visible if showing a replacement fails.
            if !render_single && single_visible {
                single.set_ignore_cursor_events(true)?;
                crate::webview_event::emit_to(&app, single.label(), "coosenpai:bubble:clear", &())?;
                crate::platform::hide_window(single.ns_window()?).map_err(tauri::Error::Anyhow)?;
            }
            mirrors.showing_single = render_single;
            if visibility_changed || layout && has_content && shown > 0 {
                log(
                    &app,
                    "INFO",
                    &format!("吹き出しを表示しました: display=all windows={shown}"),
                );
            }
            Ok(())
        })
    }
}

fn log(app: &AppHandle, level: &str, message: &str) {
    if let Some(state) = app.try_state::<Arc<crate::state::DesktopState>>() {
        let _ = state.logger.write(level, message);
    }
}

impl<W> DisplayWindows<W> {
    fn renderer_ready(&mut self, uuid: &str, label: &str, matches_window: impl FnOnce(&W) -> bool) {
        if let Some(entry) = self
            .attached
            .get_mut(uuid)
            .filter(|entry| matches_window(&entry.window))
        {
            entry.ready = true;
        }
        if let Some(ready) = self
            .reclaiming
            .get_mut(uuid)
            .filter(|entry| entry.label == label)
            .and_then(|entry| entry.ready.as_mut())
        {
            *ready = true;
        }
    }

    fn render_targets(
        &self,
        displays: &[BubbleDisplay],
        has_content: bool,
        single_visible: bool,
    ) -> (bool, bool) {
        let all_ready = displays.iter().all(|display| {
            self.attached
                .get(&display.uuid)
                .is_some_and(|entry| entry.ready)
        });
        let render_single = if has_content {
            !all_ready && (single_visible || displays.len() == 1)
        } else {
            self.showing_single && single_visible && !displays.is_empty()
        };
        (render_single, has_content && all_ready)
    }

    fn attach_display(
        &mut self,
        uuid: &str,
        find: impl FnOnce(&str) -> Option<W>,
        build: impl FnOnce() -> tauri::Result<W>,
        initialize: impl FnOnce(&W) -> tauri::Result<()>,
        reclaim: impl FnOnce(&W) -> ReclaimingWindow,
    ) -> tauri::Result<bool> {
        if let Some(reclaiming) = self.reclaiming.get(uuid) {
            if let Some(window) = find(&reclaiming.label) {
                if let Some(ready) = reclaiming.ready {
                    self.reclaiming.remove(uuid);
                    self.attached
                        .insert(uuid.to_owned(), DisplayWindow { window, ready });
                    return Ok(true);
                }
                // A partially configured window still needs cleanup before another build.
                return Ok(false);
            }
            self.reclaiming.remove(uuid);
        }
        let window = build()?;
        if let Err(error) = initialize(&window) {
            self.reclaiming.insert(uuid.to_owned(), reclaim(&window));
            return Err(error);
        }
        self.attached.insert(
            uuid.to_owned(),
            DisplayWindow {
                window,
                ready: false,
            },
        );
        Ok(false)
    }

    fn close_unused_displays(
        &mut self,
        displays: &[BubbleDisplay],
        reclaim: impl Fn(&W, bool) -> ReclaimingWindow,
    ) {
        let detached = self
            .attached
            .extract_if(|uuid, _| !displays.iter().any(|display| &display.uuid == uuid));
        self.reclaiming.extend(detached.map(|(uuid, entry)| {
            let reclaiming = reclaim(&entry.window, entry.ready);
            (uuid, reclaiming)
        }));
    }

    fn retry_reclamation(
        &mut self,
        reconnecting: &[BubbleDisplay],
        find: impl Fn(&str) -> Option<W>,
        close: impl Fn(&W) -> bool,
    ) {
        self.reclaiming.retain(|uuid, reclamation| {
            if reclamation.ready.is_some()
                && reconnecting.iter().any(|display| &display.uuid == uuid)
            {
                return true;
            }
            let Some(window) = find(&reclamation.label) else {
                return false;
            };
            if !reclamation.close_requested {
                reclamation.close_requested = close(&window);
            }
            true
        });
    }

    fn is_reclaiming(&self, uuid: &str, label: &str) -> bool {
        self.reclaiming
            .get(uuid)
            .is_some_and(|entry| entry.label == label)
    }

    fn confirm_destruction(&mut self, uuid: &str, label: &str) -> bool {
        if !self.is_reclaiming(uuid, label) {
            return false;
        }
        self.reclaiming.remove(uuid);
        true
    }
}

fn watch_display_window(
    app: &AppHandle,
    displays: &Arc<Mutex<DisplayWindows>>,
    uuid: &str,
    window: &WebviewWindow,
) {
    let displays = Arc::downgrade(displays);
    let app = app.clone();
    let uuid = uuid.to_owned();
    let label = window.label().to_owned();
    window.on_window_event(move |event| match event {
        tauri::WindowEvent::CloseRequested { api, .. } => {
            // Tauri queues the close request, so the display may have returned in the meantime.
            if displays.upgrade().is_some_and(|displays| {
                !displays
                    .lock()
                    .expect("bubble windows")
                    .is_reclaiming(&uuid, &label)
            }) {
                api.prevent_close();
            }
        }
        tauri::WindowEvent::Destroyed
            if displays.upgrade().is_some_and(|displays| {
                displays
                    .lock()
                    .expect("bubble windows")
                    .confirm_destruction(&uuid, &label)
            }) =>
        {
            log_display_destruction(&app, &label);
        }
        _ => {}
    });
}

fn find_display_window(app: &AppHandle, label: &str) -> Option<WebviewWindow> {
    // The manager can still list the label after the runtime has released the native window.
    let window = app
        .get_webview_window(label)
        .filter(|window| window.ns_window().is_ok());
    if window.is_none() {
        log_display_destruction(app, label);
    }
    window
}

fn reclaim_display(
    app: &AppHandle,
    window: &WebviewWindow,
    ready: Option<bool>,
) -> ReclaimingWindow {
    ReclaimingWindow {
        label: window.label().to_owned(),
        ready,
        close_requested: request_display_close(app, window),
    }
}

fn log_display_destruction(app: &AppHandle, label: &str) {
    log(
        app,
        "INFO",
        &format!("吹き出しのウィンドウを回収しました: window={label}"),
    );
}

fn request_display_close(app: &AppHandle, window: &WebviewWindow) -> bool {
    let label = window.label();
    let hidden = window
        .ns_window()
        .and_then(|native| crate::platform::hide_window(native).map_err(tauri::Error::Anyhow));
    if let Err(error) = hidden {
        log(
            app,
            "WARN",
            &format!("吹き出しのウィンドウを隠せません: window={label} error={error}"),
        );
        if let Err(error) = crate::webview_event::emit_to(app, label, "coosenpai:bubble:clear", &())
        {
            log(
                app,
                "WARN",
                &format!("吹き出しの表示を消去できません: window={label} error={error}"),
            );
        }
    }
    let result = window.close();
    if let Err(error) = &result {
        log(
            app,
            "WARN",
            &format!("吹き出しのウィンドウを閉じられません: window={label} error={error}"),
        );
    }
    result.is_ok()
}

fn show_display_window(window: &WebviewWindow) -> tauri::Result<()> {
    window.set_ignore_cursor_events(false)?;
    crate::platform::show_window_without_activation(window.ns_window()?)
        .map_err(tauri::Error::Anyhow)
}

fn emit_snapshot(
    app: &AppHandle,
    window: &WebviewWindow,
    snapshot: &crate::bubbles::BubbleSnapshot,
) -> tauri::Result<()> {
    crate::webview_event::emit_to(app, window.label(), "coosenpai:bubble:show", snapshot)
}

fn layout_display_window(
    window: &WebviewWindow,
    area: MonitorArea,
    position: &str,
) -> tauri::Result<()> {
    let scale = window.scale_factor()?;
    let height = window.outer_size()?.to_logical::<f64>(scale).height;
    apply_frame(window, bubble_frame(area, position, height, None))
}

fn single_renderer_area<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    displays: &[BubbleDisplay],
) -> tauri::Result<Option<MonitorArea>> {
    if let [display] = displays {
        return Ok(Some(display.bounds.into()));
    }
    let origin = window
        .outer_position()?
        .to_logical::<f64>(window.scale_factor()?);
    let target = DisplayTarget {
        point: Some(ScreenPoint {
            x: origin.x,
            y: origin.y,
        }),
        uuid: None,
        warning: None,
    };
    Ok(resolve_monitor_area(displays, &target))
}

pub(crate) fn position(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    update_layout(window, "bottom-right", "main", None)
}

pub(crate) fn update_layout(
    window: &tauri::WebviewWindow,
    position: &str,
    display: &str,
    reply_anchor: Option<ScreenPoint>,
) -> tauri::Result<()> {
    resize(window, 104, position, display, reply_anchor)
}

pub(crate) fn resize(
    window: &tauri::WebviewWindow,
    height: u32,
    position: &str,
    display: &str,
    reply_anchor: Option<ScreenPoint>,
) -> tauri::Result<()> {
    resize_with_port(
        window,
        height,
        position,
        display,
        reply_anchor,
        crate::platform::bubble_display(),
    )
}

fn resize_with_port<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    height: u32,
    position: &str,
    display: &str,
    reply_anchor: Option<ScreenPoint>,
    display_port: std::sync::Arc<dyn coosenpai_core::ports::BubbleDisplayPort>,
) -> tauri::Result<()> {
    let window = window.clone();
    let app = window.app_handle().clone();
    let position = position.to_owned();
    let display = display.to_owned();
    run_on_main(app, move || {
        resize_on_main(
            &window,
            height,
            &position,
            &display,
            reply_anchor,
            display_port,
        )
    })
}

fn run_on_main<R: tauri::Runtime, T: Send + 'static>(
    app: AppHandle<R>,
    task: impl FnOnce() -> tauri::Result<T> + Send + 'static,
) -> tauri::Result<T> {
    if objc2::MainThreadMarker::new().is_some() {
        return task();
    }
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    app.run_on_main_thread(move || {
        let _ = sender.send(task());
    })?;
    receiver.recv().map_err(|error| {
        tauri::Error::Anyhow(anyhow::anyhow!(
            "吹き出しのウィンドウ操作結果を受け取れませんでした: {error}"
        ))
    })?
}

fn resize_on_main<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    height: u32,
    position: &str,
    display: &str,
    reply_anchor: Option<ScreenPoint>,
    display_port: std::sync::Arc<dyn coosenpai_core::ports::BubbleDisplayPort>,
) -> tauri::Result<()> {
    let reply_anchor = reply_anchor.filter(|_| display != "all");
    let area = if display == "all" {
        let displays = display_port
            .displays()
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        if window.label() == "bubble" {
            single_renderer_area(window, &displays)?
        } else {
            display_window_uuid(window.label())
                .and_then(|uuid| displays.iter().find(|display| display.uuid == uuid))
                .map(|display| display.bounds.into())
        }
    } else {
        if window.label() != "bubble" {
            return Ok(());
        }
        let target = reply_anchor.map_or_else(
            || resolve_display_target(display, None, display_port.as_ref()),
            |point| DisplayTarget {
                point: Some(point),
                uuid: None,
                warning: None,
            },
        );
        resolve_display_area(&target, display_port.as_ref())?
    };
    if let Some(area) = area {
        apply_frame(
            window,
            bubble_frame(area, position, f64::from(height), reply_anchor),
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct BubbleFrame {
    origin: ScreenPoint,
    width: f64,
    height: f64,
}

fn bubble_frame(
    area: MonitorArea,
    position: &str,
    height: f64,
    reply_anchor: Option<ScreenPoint>,
) -> BubbleFrame {
    let width = bubble_width(area.width, position);
    let height = bubble_height(area.height, height);
    let origin = reply_anchor.map_or_else(
        || bubble_origin(area, width, height, position),
        |anchor| reply_origin(area, width, height, anchor),
    );
    BubbleFrame {
        origin,
        width,
        height,
    }
}

fn display_frames<'a>(
    displays: &'a [BubbleDisplay],
    position: &str,
    height: f64,
) -> Vec<(&'a str, MonitorArea, BubbleFrame)> {
    displays
        .iter()
        .map(|display| {
            let area = MonitorArea::from(display.bounds);
            (
                display.uuid.as_str(),
                area,
                bubble_frame(area, position, height, None),
            )
        })
        .collect()
}

fn apply_frame<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    BubbleFrame {
        origin,
        width,
        height,
    }: BubbleFrame,
) -> tauri::Result<()> {
    let scale = window.scale_factor()?;
    let current_size = window.outer_size()?.to_logical::<f64>(scale);
    let current_origin = window.outer_position()?.to_logical::<f64>(scale);
    if geometry_differs(current_size.width, width) || geometry_differs(current_size.height, height)
    {
        window.set_size(LogicalSize::new(width, height))?;
    }
    if geometry_differs(current_origin.x, origin.x) || geometry_differs(current_origin.y, origin.y)
    {
        window.set_position(LogicalPosition::new(origin.x, origin.y))?;
    }
    Ok(())
}

pub(crate) async fn cursor_at_bubble_edge(
    app: tauri::AppHandle,
    position: String,
    display: String,
) -> anyhow::Result<BubbleEdgeCheck> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = sender.send(cursor_at_bubble_edge_on_main(&position, &display));
    })?;
    receiver
        .await
        .map_err(|_| anyhow::anyhow!("画面端再表示の画面解決に失敗しました"))?
}

fn cursor_at_bubble_edge_on_main(position: &str, display: &str) -> anyhow::Result<BubbleEdgeCheck> {
    let display_port = crate::platform::bubble_display();
    let cursor = display_port
        .cursor_point()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    if display == "all" {
        let displays = display_port
            .displays()
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let edge_display = display_at_edge(&displays, cursor, position).map(str::to_owned);
        return Ok(BubbleEdgeCheck {
            at_edge: edge_display.is_some(),
            edge_display,
            warning: None,
        });
    }
    let resolved = resolve_edge_display_area(display, cursor, display_port.as_ref())?;
    Ok(BubbleEdgeCheck {
        at_edge: is_at_edge(cursor, resolved.area, position),
        edge_display: None,
        warning: resolved.warning,
    })
}

fn display_at_edge<'a>(
    displays: &'a [BubbleDisplay],
    cursor: ScreenPoint,
    position: &str,
) -> Option<&'a str> {
    displays
        .iter()
        .find(|display| is_at_edge(cursor, display.bounds.into(), position))
        .map(|display| display.uuid.as_str())
}

fn is_at_edge(cursor: ScreenPoint, area: MonitorArea, position: &str) -> bool {
    crate::bubble_edge_recall::is_at_bubble_edge(
        cursor,
        crate::bubble_edge_recall::BubbleDisplayArea {
            x: area.x,
            y: area.y,
            width: area.width,
            height: area.height,
        },
        position,
    )
}

pub(crate) struct BubbleEdgeCheck {
    pub(crate) at_edge: bool,
    pub(crate) edge_display: Option<String>,
    pub(crate) warning: Option<anyhow::Error>,
}

struct DisplayTarget {
    point: Option<ScreenPoint>,
    uuid: Option<String>,
    warning: Option<anyhow::Error>,
}

fn resolve_display_area(
    target: &DisplayTarget,
    display_port: &dyn coosenpai_core::ports::BubbleDisplayPort,
) -> anyhow::Result<Option<MonitorArea>> {
    let displays = display_port
        .displays()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    Ok(resolve_monitor_area(&displays, target))
}

fn resolve_edge_display_area(
    display: &str,
    cursor: ScreenPoint,
    display_port: &dyn coosenpai_core::ports::BubbleDisplayPort,
) -> anyhow::Result<ResolvedEdgeDisplay> {
    let target = resolve_display_target(display, Some(cursor), display_port);
    let area = resolve_display_area(&target, display_port)?
        .ok_or_else(|| anyhow::anyhow!("吹き出しの表示画面を解決できません"))?;
    Ok(ResolvedEdgeDisplay {
        area,
        warning: target.warning,
    })
}

struct ResolvedEdgeDisplay {
    area: MonitorArea,
    warning: Option<anyhow::Error>,
}

fn resolve_display_target(
    display: &str,
    cursor: Option<ScreenPoint>,
    display_port: &dyn coosenpai_core::ports::BubbleDisplayPort,
) -> DisplayTarget {
    match display {
        "cursor" => DisplayTarget {
            point: cursor.or_else(|| display_port.cursor_point().ok()),
            uuid: None,
            warning: None,
        },
        "front" => match display_port.frontmost_window_point() {
            Ok(point) => DisplayTarget {
                point,
                uuid: None,
                warning: None,
            },
            Err(error) => DisplayTarget {
                point: None,
                uuid: None,
                warning: Some(anyhow::anyhow!(error.to_string())),
            },
        },
        _ => DisplayTarget {
            point: None,
            uuid: coosenpai_core::config::bubble_display_uuid(display).map(str::to_owned),
            warning: None,
        },
    }
}

fn geometry_differs(current: f64, target: f64) -> bool {
    (current - target).abs() >= 0.5
}

fn resolve_monitor_area(
    displays: &[coosenpai_core::ports::BubbleDisplay],
    target: &DisplayTarget,
) -> Option<MonitorArea> {
    target
        .uuid
        .as_ref()
        .and_then(|uuid| {
            displays
                .iter()
                .find(|display| display.uuid.eq_ignore_ascii_case(uuid))
        })
        .or_else(|| {
            target.point.and_then(|point| {
                displays
                    .iter()
                    .find(|display| MonitorArea::from(display.bounds).contains(point))
            })
        })
        .or_else(|| displays.iter().find(|display| display.is_main))
        .map(|display| MonitorArea::from(display.bounds))
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MonitorArea {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl MonitorArea {
    fn contains(self, point: ScreenPoint) -> bool {
        point.x >= self.x
            && point.x < self.x + self.width
            && point.y >= self.y
            && point.y < self.y + self.height
    }
}

impl From<coosenpai_core::ports::WindowBounds> for MonitorArea {
    fn from(bounds: coosenpai_core::ports::WindowBounds) -> Self {
        Self {
            x: bounds.x,
            y: bounds.y,
            width: bounds.width,
            height: bounds.height,
        }
    }
}

fn bubble_width(display_width: f64, position: &str) -> f64 {
    let margin = 16.0_f64.min(display_width / 4.0);
    let content_width: f64 = if position.ends_with("left") {
        392.0
    } else {
        374.0
    };
    content_width.min(display_width - margin * 2.0)
}

fn bubble_height(display_height: f64, requested_height: f64) -> f64 {
    let margin = 16.0_f64.min(display_height / 4.0);
    requested_height.min(display_height - margin * 2.0)
}

fn bubble_origin(monitor: MonitorArea, width: f64, height: f64, position: &str) -> ScreenPoint {
    let left = position.ends_with("left");
    let bottom = position.starts_with("bottom");
    let horizontal_margin = 16.0_f64.min((monitor.width - width) / 2.0);
    ScreenPoint {
        x: if left {
            monitor.x + horizontal_margin
        } else {
            monitor.x + monitor.width - width - horizontal_margin
        },
        y: if bottom {
            monitor.y + monitor.height - height - 16.0_f64.min((monitor.height - height) / 2.0)
        } else {
            monitor.y + 16.0_f64.min((monitor.height - height) / 2.0)
        },
    }
}

fn reply_origin(monitor: MonitorArea, width: f64, height: f64, anchor: ScreenPoint) -> ScreenPoint {
    ScreenPoint {
        x: anchor
            .x
            .max(monitor.x)
            .min(monitor.x + monitor.width - width),
        y: anchor
            .y
            .max(monitor.y)
            .min(monitor.y + monitor.height - height),
    }
}
