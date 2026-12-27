use std::{
    ffi::c_void,
    mem::size_of,
    sync::{
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

use tauri::{AppHandle, Emitter, Manager};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
        MONITOR_DEFAULTTONEAREST,
    },
    UI::{
        HiDpi::GetDpiForWindow,
        Shell::{
            DefSubclassProc, SetWindowSubclass, SHQueryUserNotificationState, QUNS_BUSY,
            QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
        },
        WindowsAndMessaging::{
            GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
            SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, MA_NOACTIVATE, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, WM_MOUSEACTIVATE, WS_EX_NOACTIVATE,
        },
    },
};

use crate::{
    bubble_state::{AutoCloseToken, BubbleInputEvent, BubbleInputUpdate, BubbleState},
    diagnostics,
    settings::{BubblePositionMode, SettingsStore},
    webview_lifecycle::{ManagedWindow, WebViewLifecycle},
};

const BUBBLE_LABEL: &str = "bubble";
pub const CANDIDATES_EVENT: &str = "email-candidates";
pub const BUBBLE_NOTICE_EVENT: &str = "bubble-notice";
pub const BUBBLE_HIDDEN_EVENT: &str = "bubble-window-hidden";

const BUBBLE_WIDTH_LOGICAL: f64 = 260.0;
const MAX_VISIBLE_ITEMS: usize = 5;
const ITEM_HEIGHT_LOGICAL: f64 = 32.0;
const PANEL_PADDING_Y_LOGICAL: f64 = 6.0;
const OUTER_INSET_LOGICAL: f64 = 4.0;
const UIA_OFFSET: i32 = 8;
const CURSOR_OFFSET: i32 = 12;
const TOP_RIGHT_MARGIN: i32 = 16;
const SAFE_SCREEN_MARGIN: i32 = 8;
const WECHAT_EDGE_OFFSET: i32 = 24;
const WECHAT_BOTTOM_INSET: i32 = 180;
const INVALID_INPUT_GRACE: Duration = Duration::from_secs(2);
const BUBBLE_SUBCLASS_ID: usize = 0x4541_4255;

struct AutoCloseJob {
    token: AutoCloseToken,
    app: AppHandle,
    state: BubbleState,
    lifecycle: WebViewLifecycle,
    delay: Duration,
}

enum AutoCloseCommand {
    Schedule(AutoCloseJob),
    Cancel,
}

static AUTO_CLOSE_TX: OnceLock<Option<Sender<AutoCloseCommand>>> = OnceLock::new();

struct TimerDeadline<T> {
    current: Option<(Instant, T)>,
}

impl<T> TimerDeadline<T> {
    fn new() -> Self {
        Self { current: None }
    }

    fn schedule(&mut self, now: Instant, delay: Duration, job: T) {
        self.current = Some((now + delay, job));
    }

    fn cancel(&mut self) {
        self.current = None;
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.current.as_ref().map(|(deadline, _)| *deadline)
    }

    fn take_expired(&mut self, now: Instant) -> Option<T> {
        if self
            .current
            .as_ref()
            .is_some_and(|(deadline, _)| now >= *deadline)
        {
            self.current.take().map(|(_, job)| job)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenBounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenBounds {
    fn is_valid(self) -> bool {
        self.right > self.left && self.bottom > self.top
    }

    fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhysicalPoint {
    x: i32,
    y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowSize {
    width: i32,
    height: i32,
}

pub fn show_candidates(
    app: &AppHandle,
    state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    settings: &SettingsStore,
    local: String,
    typed_domain: String,
    candidates: Vec<String>,
    focused_bounds: Option<ScreenBounds>,
    is_wechat: bool,
    target_hwnd: Option<isize>,
) {
    if candidates.is_empty() {
        return;
    }

    let Some(session_id) = state.begin_session(
        local,
        typed_domain,
        candidates.clone(),
        is_wechat,
        target_hwnd,
    ) else {
        return;
    };

    let app_on_main = app.clone();
    let state_on_main = state.clone();
    let lifecycle_on_main = lifecycle.clone();
    let settings_on_main = settings.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        match show_candidates_on_main(
            &app_on_main,
            &lifecycle_on_main,
            &settings_on_main,
            candidates,
            focused_bounds,
            is_wechat,
            target_hwnd,
        ) {
            Ok(()) => {
                state_on_main.mark_visible(session_id);
                if let Some(token) = state_on_main.bump_auto_close_revision(Some(session_id)) {
                    schedule_auto_close(
                        token,
                        &app_on_main,
                        &state_on_main,
                        &lifecycle_on_main,
                        settings_on_main.auto_close_duration(),
                    );
                    diagnostics::write(format_args!(
                        "bubble.auto_close.scheduled session={} seconds={}",
                        session_id,
                        settings_on_main.get().bubble_auto_close_seconds
                    ));
                }
            }
            Err(error) => {
                state_on_main.cancel_session(session_id);
                eprintln!("[bubble] failed to show candidates: {error}");
            }
        }
    }) {
        state.cancel_session(session_id);
        eprintln!("[bubble] failed to schedule main-thread display: {error}");
    }
}

pub fn hide_for_session(
    app: &AppHandle,
    state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    session_id: u64,
) {
    let app_on_main = app.clone();
    let state_on_main = state.clone();
    let lifecycle_on_main = lifecycle.clone();

    if let Err(error) = app.run_on_main_thread(move || {
        hide_session_on_main(
            &app_on_main,
            &state_on_main,
            &lifecycle_on_main,
            session_id,
        );
    }) {
        cancel_auto_close();
        state.finish_session(session_id);
        eprintln!("[bubble] failed to schedule hide on main thread: {error}");
    }
}

fn hide_session_on_main(
    app: &AppHandle,
    state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    session_id: u64,
) {
    if !state.is_current_session(session_id) {
        return;
    }

    cancel_auto_close();
    let _ = app.emit(BUBBLE_HIDDEN_EVENT, ());
    if let Some(window) = app.get_webview_window(BUBBLE_LABEL) {
        if let Err(error) = window.hide() {
            eprintln!("[bubble] failed to hide bubble window: {error}");
        }
        lifecycle.on_hidden(app, ManagedWindow::Bubble);
    }
    state.finish_session(session_id);
}

pub fn emit_notice(app: &AppHandle, message: &str) {
    diagnostics::write(format_args!("bubble.notice message={message:?}"));
    if let Err(error) = app.emit(BUBBLE_NOTICE_EVENT, message.to_string()) {
        eprintln!("[bubble] failed to emit notice: {error}");
    }
}

pub fn handle_active_bubble_input(
    app: &AppHandle,
    state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    settings: &SettingsStore,
    event: BubbleInputEvent,
) {
    if event == BubbleInputEvent::NewAt {
        if let Some(session_id) = state.mark_invalid_for_new_at() {
            diagnostics::write(format_args!(
                "bubble.input.new_at session={} grace_ms={}",
                session_id,
                INVALID_INPUT_GRACE.as_millis()
            ));
            schedule_activity_timer(
                session_id,
                app,
                state,
                lifecycle,
                INVALID_INPUT_GRACE,
                "invalid_new_at",
            );
        }
        return;
    }

    match state.apply_input(event) {
        Some(BubbleInputUpdate::Valid {
            session_id,
            candidates,
        }) => {
            if let Err(error) = app.emit(CANDIDATES_EVENT, candidates) {
                eprintln!("[bubble] failed to update candidates after typing: {error}");
            }
            diagnostics::write(format_args!(
                "bubble.input.valid session={} event={event:?}",
                session_id
            ));
            schedule_activity_timer(
                session_id,
                app,
                state,
                lifecycle,
                settings.auto_close_duration(),
                "valid_input",
            );
        }
        Some(BubbleInputUpdate::Invalid { session_id }) => {
            diagnostics::write(format_args!(
                "bubble.input.invalid session={} event={event:?} grace_ms={}",
                session_id,
                INVALID_INPUT_GRACE.as_millis()
            ));
            schedule_activity_timer(
                session_id,
                app,
                state,
                lifecycle,
                INVALID_INPUT_GRACE,
                "invalid_input",
            );
        }
        None => {}
    }
}

pub fn schedule_auto_close_for_active(
    app: &AppHandle,
    state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    settings: &SettingsStore,
) {
    let Some(candidates_valid) = state.active_candidates_valid() else {
        return;
    };
    let delay = if candidates_valid {
        settings.auto_close_duration()
    } else {
        INVALID_INPUT_GRACE
    };
    let Some(token) = state.bump_auto_close_revision(None) else {
        return;
    };
    schedule_auto_close(token, app, state, lifecycle, delay);
    diagnostics::write(format_args!(
        "bubble.auto_close.reset session={} revision={} delay_ms={} candidates_valid={}",
        token.session_id,
        token.revision,
        delay.as_millis(),
        candidates_valid
    ));
}

pub fn cancel_auto_close() {
    send_auto_close_command(AutoCloseCommand::Cancel);
}

fn schedule_activity_timer(
    session_id: u64,
    app: &AppHandle,
    state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    delay: Duration,
    reason: &'static str,
) {
    let Some(token) = state.bump_auto_close_revision(Some(session_id)) else {
        return;
    };
    schedule_auto_close(token, app, state, lifecycle, delay);
    diagnostics::write(format_args!(
        "bubble.auto_close.scheduled session={} revision={} delay_ms={} reason={}",
        token.session_id,
        token.revision,
        delay.as_millis(),
        reason
    ));
}

fn schedule_auto_close(
    token: AutoCloseToken,
    app: &AppHandle,
    state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    delay: Duration,
) {
    send_auto_close_command(AutoCloseCommand::Schedule(AutoCloseJob {
        token,
        app: app.clone(),
        state: state.clone(),
        lifecycle: lifecycle.clone(),
        delay,
    }));
}

fn send_auto_close_command(command: AutoCloseCommand) {
    let Some(sender) = auto_close_sender() else {
        return;
    };
    if sender.send(command).is_err() {
        diagnostics::write(format_args!("bubble.auto_close.worker_unavailable"));
    }
}

fn auto_close_sender() -> Option<&'static Sender<AutoCloseCommand>> {
    AUTO_CLOSE_TX
        .get_or_init(|| {
            let (sender, receiver) = mpsc::channel();
            match thread::Builder::new()
                .name("email-autocomplete-bubble-timer".to_string())
                .spawn(move || auto_close_worker(receiver))
            {
                Ok(_) => Some(sender),
                Err(error) => {
                    eprintln!("[bubble] failed to start auto-close timer worker: {error}");
                    None
                }
            }
        })
        .as_ref()
}

fn auto_close_worker(receiver: Receiver<AutoCloseCommand>) {
    let mut timer = TimerDeadline::new();

    loop {
        let command = match timer.next_deadline() {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match receiver.recv_timeout(remaining) {
                    Ok(command) => Some(command),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            None => match receiver.recv() {
                Ok(command) => Some(command),
                Err(_) => break,
            },
        };

        match command {
            Some(AutoCloseCommand::Schedule(job)) => {
                let delay = job.delay;
                timer.schedule(Instant::now(), delay, job);
            }
            Some(AutoCloseCommand::Cancel) => {
                timer.cancel();
            }
            None => {
                let Some(job) = timer.take_expired(Instant::now()) else {
                    continue;
                };
                let AutoCloseJob {
                    token,
                    app,
                    state,
                    lifecycle,
                    ..
                } = job;
                let main_app = app.clone();
                let _ = app.run_on_main_thread(move || {
                    if !state.claim_auto_close(token) {
                        diagnostics::write(format_args!(
                            "bubble.auto_close.stale session={} revision={}",
                            token.session_id, token.revision
                        ));
                        return;
                    }

                    diagnostics::write(format_args!(
                        "bubble.auto_close.fired session={} revision={}",
                        token.session_id, token.revision
                    ));
                    hide_session_on_main(
                        &main_app,
                        &state,
                        &lifecycle,
                        token.session_id,
                    );
                });
            }
        }
    }
}

fn show_candidates_on_main(
    app: &AppHandle,
    lifecycle: &WebViewLifecycle,
    settings: &SettingsStore,
    candidates: Vec<String>,
    focused_bounds: Option<ScreenBounds>,
    is_wechat: bool,
    target_hwnd: Option<isize>,
) -> Result<(), String> {
    let window = app
        .get_webview_window(BUBBLE_LABEL)
        .ok_or_else(|| "bubble window was not found".to_string())?;
    let hwnd = window
        .hwnd()
        .map_err(|error| format!("failed to get bubble HWND: {error}"))?;

    let cursor = raw_cursor_position();
    let monitor = monitor_for_target(target_hwnd, cursor)
        .ok_or_else(|| "failed to resolve the target monitor".to_string())?;
    let target_rect = target_window_rect(target_hwnd);
    let fullscreen = notification_state_is_fullscreen()
        || target_rect.is_some_and(|rect| window_covers_monitor(rect, monitor));
    let position_mode = settings.bubble_position();
    let logical_height = calculate_logical_height(candidates.len());

    unsafe {
        ensure_noactivate(hwnd);

        // Park the hidden window on the target monitor before querying DPI so
        // per-monitor DPI is observed before physical dimensions are applied.
        SetWindowPos(
            hwnd,
            None,
            monitor.left,
            monitor.top,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
        )
        .map_err(|error| format!("failed to move bubble window to target monitor: {error}"))?;
    }

    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let scale = if dpi == 0 { 1.0 } else { dpi as f64 / 96.0 };
    let desired_size = fit_to_monitor(
        monitor,
        WindowSize {
            width: (BUBBLE_WIDTH_LOGICAL * scale).round() as i32,
            height: (logical_height * scale).round() as i32,
        },
    );

    unsafe {
        SetWindowPos(
            hwnd,
            None,
            monitor.left,
            monitor.top,
            desired_size.width,
            desired_size.height,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER,
        )
        .map_err(|error| format!("failed to size bubble window: {error}"))?;
    }

    let reported_outer_size = window
        .outer_size()
        .map_err(|error| format!("failed to read bubble outer size: {error}"))?;
    let outer_size = fit_to_monitor(
        monitor,
        WindowSize {
            width: reported_outer_size.width.max(1) as i32,
            height: reported_outer_size.height.max(1) as i32,
        },
    );

    if outer_size != desired_size {
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                monitor.left,
                monitor.top,
                outer_size.width,
                outer_size.height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
            .map_err(|error| format!("failed to cap bubble window to monitor: {error}"))?;
        }
    }

    let raw_position = desired_bubble_position(
        position_mode,
        monitor,
        outer_size,
        fullscreen,
        focused_bounds,
        cursor,
        target_rect,
        is_wechat,
    );
    let position = clamp_position_to_monitor(raw_position, monitor, outer_size);

    unsafe {
        SetWindowPos(
            hwnd,
            None,
            position.x,
            position.y,
            outer_size.width,
            outer_size.height,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER,
        )
        .map_err(|error| format!("failed to position bubble window: {error}"))?;
    }

    app.emit(CANDIDATES_EVENT, candidates)
        .map_err(|error| format!("failed to emit candidates: {error}"))?;

    // The window is configured with focus=false and focusable=false. Never
    // call set_focus() here, so the source application keeps keyboard focus.
    lifecycle.resume_before_show(&window);
    window
        .show()
        .map_err(|error| format!("failed to show bubble window: {error}"))?;
    lifecycle.restore_normal_after_show(&window);
    diagnostics::write(format_args!(
        "bubble.shown mode={} x={} y={} width={} height={} monitor=({},{},{},{}) fullscreen={} is_wechat={}",
        position_mode_name(position_mode),
        position.x,
        position.y,
        outer_size.width,
        outer_size.height,
        monitor.left,
        monitor.top,
        monitor.right,
        monitor.bottom,
        fullscreen,
        is_wechat
    ));
    Ok(())
}

fn calculate_logical_height(candidate_count: usize) -> f64 {
    let visible_items = candidate_count.min(MAX_VISIBLE_ITEMS) as f64;

    (OUTER_INSET_LOGICAL * 2.0)
        + (PANEL_PADDING_Y_LOGICAL * 2.0)
        + (ITEM_HEIGHT_LOGICAL * visible_items)
}

fn desired_bubble_position(
    mode: BubblePositionMode,
    monitor: ScreenBounds,
    bubble_size: WindowSize,
    fullscreen: bool,
    focused_bounds: Option<ScreenBounds>,
    cursor: Option<PhysicalPoint>,
    target_rect: Option<ScreenBounds>,
    is_wechat: bool,
) -> PhysicalPoint {
    if fullscreen || mode == BubblePositionMode::TopRight {
        return top_right_position(monitor, bubble_size);
    }

    if is_wechat {
        if let Some(cursor) = cursor {
            return PhysicalPoint {
                x: cursor.x.saturating_add(CURSOR_OFFSET),
                y: cursor.y.saturating_add(CURSOR_OFFSET),
            };
        }
        if let Some(rect) = target_rect.filter(|rect| rect.is_valid()) {
            return PhysicalPoint {
                x: rect.left.saturating_add(WECHAT_EDGE_OFFSET),
                y: rect
                    .bottom
                    .saturating_sub(WECHAT_BOTTOM_INSET)
                    .max(rect.top.saturating_add(WECHAT_EDGE_OFFSET)),
            };
        }
    }

    if let Some(bounds) = focused_bounds.filter(|bounds| bounds.is_valid()) {
        return PhysicalPoint {
            x: bounds.right.saturating_add(UIA_OFFSET),
            y: bounds.bottom.saturating_add(UIA_OFFSET),
        };
    }

    if let Some(cursor) = cursor {
        return PhysicalPoint {
            x: cursor.x.saturating_add(CURSOR_OFFSET),
            y: cursor.y.saturating_add(CURSOR_OFFSET),
        };
    }

    top_right_position(monitor, bubble_size)
}

fn top_right_position(monitor: ScreenBounds, bubble_size: WindowSize) -> PhysicalPoint {
    PhysicalPoint {
        x: monitor
            .right
            .saturating_sub(TOP_RIGHT_MARGIN)
            .saturating_sub(bubble_size.width),
        y: monitor.top.saturating_add(TOP_RIGHT_MARGIN),
    }
}

fn clamp_position_to_monitor(
    position: PhysicalPoint,
    monitor: ScreenBounds,
    bubble_size: WindowSize,
) -> PhysicalPoint {
    let min_x = monitor.left.saturating_add(SAFE_SCREEN_MARGIN);
    let min_y = monitor.top.saturating_add(SAFE_SCREEN_MARGIN);
    let max_x = monitor
        .right
        .saturating_sub(SAFE_SCREEN_MARGIN)
        .saturating_sub(bubble_size.width)
        .max(min_x);
    let max_y = monitor
        .bottom
        .saturating_sub(SAFE_SCREEN_MARGIN)
        .saturating_sub(bubble_size.height)
        .max(min_y);

    PhysicalPoint {
        x: position.x.clamp(min_x, max_x),
        y: position.y.clamp(min_y, max_y),
    }
}

fn fit_to_monitor(monitor: ScreenBounds, desired: WindowSize) -> WindowSize {
    let max_width = monitor
        .width()
        .saturating_sub(SAFE_SCREEN_MARGIN * 2)
        .max(1);
    let max_height = monitor
        .height()
        .saturating_sub(SAFE_SCREEN_MARGIN * 2)
        .max(1);
    WindowSize {
        width: desired.width.clamp(1, max_width),
        height: desired.height.clamp(1, max_height),
    }
}

fn raw_cursor_position() -> Option<PhysicalPoint> {
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_ok() {
        Some(PhysicalPoint {
            x: cursor.x,
            y: cursor.y,
        })
    } else {
        None
    }
}

fn monitor_for_target(
    target_hwnd: Option<isize>,
    cursor: Option<PhysicalPoint>,
) -> Option<ScreenBounds> {
    if let Some(hwnd) = target_hwnd.map(hwnd_from_isize) {
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if let Some(bounds) = monitor_bounds(monitor) {
            return Some(bounds);
        }
    }

    if let Some(cursor) = cursor {
        let monitor = unsafe {
            MonitorFromPoint(
                POINT {
                    x: cursor.x,
                    y: cursor.y,
                },
                MONITOR_DEFAULTTONEAREST,
            )
        };
        if let Some(bounds) = monitor_bounds(monitor) {
            return Some(bounds);
        }
    }

    let foreground = unsafe { GetForegroundWindow() };
    if !foreground.0.is_null() {
        let monitor = unsafe { MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST) };
        if let Some(bounds) = monitor_bounds(monitor) {
            return Some(bounds);
        }
    }

    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST) };
    monitor_bounds(monitor)
}

fn monitor_bounds(monitor: HMONITOR) -> Option<ScreenBounds> {
    if monitor.0.is_null() {
        return None;
    }

    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then(|| screen_bounds_from_rect(info.rcMonitor))
        .filter(|bounds| bounds.is_valid())
}

fn target_window_rect(target_hwnd: Option<isize>) -> Option<ScreenBounds> {
    if let Some(hwnd) = target_hwnd.map(hwnd_from_isize) {
        if let Some(rect) = window_rect(hwnd) {
            return Some(rect);
        }
    }

    let foreground = unsafe { GetForegroundWindow() };
    if !foreground.0.is_null() {
        window_rect(foreground)
    } else {
        None
    }
}

fn window_rect(hwnd: HWND) -> Option<ScreenBounds> {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
        let bounds = screen_bounds_from_rect(rect);
        bounds.is_valid().then_some(bounds)
    } else {
        None
    }
}

fn screen_bounds_from_rect(rect: RECT) -> ScreenBounds {
    ScreenBounds {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

fn hwnd_from_isize(value: isize) -> HWND {
    HWND(value as *mut c_void)
}

fn notification_state_is_fullscreen() -> bool {
    match unsafe { SHQueryUserNotificationState() } {
        Ok(state) => {
            state == QUNS_BUSY
                || state == QUNS_RUNNING_D3D_FULL_SCREEN
                || state == QUNS_PRESENTATION_MODE
        }
        Err(_) => false,
    }
}

fn window_covers_monitor(window: ScreenBounds, monitor: ScreenBounds) -> bool {
    window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom
}

fn position_mode_name(mode: BubblePositionMode) -> &'static str {
    match mode {
        BubblePositionMode::TopRight => "top_right",
        BubblePositionMode::FollowInput => "follow_input",
    }
}

unsafe fn ensure_noactivate(hwnd: HWND) {
    let current_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    let noactivate_style = WS_EX_NOACTIVATE.0 as isize;

    if current_style & noactivate_style == 0 {
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, current_style | noactivate_style);
        }
    }

    let _ = unsafe {
        SetWindowSubclass(
            hwnd,
            Some(bubble_subclass_proc),
            BUBBLE_SUBCLASS_ID,
            0,
        )
    };
}

unsafe extern "system" fn bubble_subclass_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    if message == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }

    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(left: i32) -> ScreenBounds {
        ScreenBounds {
            left,
            top: 0,
            right: left + 1920,
            bottom: 1080,
        }
    }

    #[test]
    fn top_right_uses_sixteen_pixel_margin() {
        let position = desired_bubble_position(
            BubblePositionMode::TopRight,
            monitor(0),
            WindowSize {
                width: 260,
                height: 120,
            },
            false,
            None,
            Some(PhysicalPoint { x: 100, y: 100 }),
            None,
            false,
        );
        assert_eq!(position, PhysicalPoint { x: 1644, y: 16 });
    }

    #[test]
    fn top_right_uses_the_target_monitor_origin() {
        let position = desired_bubble_position(
            BubblePositionMode::TopRight,
            monitor(1920),
            WindowSize {
                width: 260,
                height: 120,
            },
            false,
            None,
            None,
            None,
            false,
        );
        assert_eq!(position, PhysicalPoint { x: 3564, y: 16 });
    }

    #[test]
    fn follow_mode_prefers_focused_control_then_clamps_inside_monitor() {
        let screen = monitor(0);
        let size = WindowSize {
            width: 260,
            height: 120,
        };
        let focused = ScreenBounds {
            left: 100,
            top: 100,
            right: 300,
            bottom: 130,
        };
        let desired = desired_bubble_position(
            BubblePositionMode::FollowInput,
            screen,
            size,
            false,
            Some(focused),
            Some(PhysicalPoint { x: 10, y: 10 }),
            None,
            false,
        );
        assert_eq!(desired, PhysicalPoint { x: 308, y: 138 });

        let edge = ScreenBounds {
            left: 1900,
            top: 1060,
            right: 1910,
            bottom: 1070,
        };
        let raw = desired_bubble_position(
            BubblePositionMode::FollowInput,
            screen,
            size,
            false,
            Some(edge),
            None,
            None,
            false,
        );
        assert_eq!(
            clamp_position_to_monitor(raw, screen, size),
            PhysicalPoint { x: 1652, y: 952 }
        );
    }

    #[test]
    fn fullscreen_follow_mode_falls_back_to_top_right() {
        let position = desired_bubble_position(
            BubblePositionMode::FollowInput,
            monitor(0),
            WindowSize {
                width: 260,
                height: 120,
            },
            true,
            Some(ScreenBounds {
                left: 500,
                top: 500,
                right: 600,
                bottom: 530,
            }),
            Some(PhysicalPoint { x: 1800, y: 1000 }),
            None,
            false,
        );
        assert_eq!(position, PhysicalPoint { x: 1644, y: 16 });
    }

    #[test]
    fn detects_window_covering_the_full_monitor() {
        let screen = monitor(0);
        assert!(window_covers_monitor(screen, screen));
        assert!(window_covers_monitor(
            ScreenBounds {
                left: -8,
                top: -8,
                right: 1928,
                bottom: 1088
            },
            screen
        ));
        assert!(!window_covers_monitor(
            ScreenBounds {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040
            },
            screen
        ));
    }

    #[test]
    fn bubble_size_is_capped_to_safe_monitor_area() {
        let screen = ScreenBounds {
            left: 0,
            top: 0,
            right: 200,
            bottom: 100,
        };
        assert_eq!(
            fit_to_monitor(
                screen,
                WindowSize {
                    width: 260,
                    height: 120
                }
            ),
            WindowSize {
                width: 184,
                height: 84
            }
        );
    }

    #[test]
    fn resolves_a_real_desktop_monitor() {
        let monitor = monitor_for_target(None, raw_cursor_position())
            .expect("the current desktop monitor should be available");
        assert!(monitor.is_valid());
    }

    #[test]
    fn single_timer_reset_replaces_the_previous_deadline() {
        let started = Instant::now();
        let mut timer = TimerDeadline::new();
        timer.schedule(started, Duration::from_secs(5), 1);
        assert_eq!(timer.take_expired(started + Duration::from_secs(4)), None);

        timer.schedule(started + Duration::from_secs(4), Duration::from_secs(3), 2);
        assert_eq!(timer.take_expired(started + Duration::from_secs(5)), None);
        assert_eq!(
            timer.take_expired(started + Duration::from_secs(7)),
            Some(2)
        );
        assert_eq!(timer.take_expired(started + Duration::from_secs(7)), None);

        timer.schedule(started, Duration::from_secs(3), 3);
        timer.cancel();
        assert_eq!(timer.take_expired(started + Duration::from_secs(10)), None);
    }
}
