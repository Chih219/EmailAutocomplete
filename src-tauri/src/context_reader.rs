use std::{
    sync::{
        mpsc::{self, Receiver, Sender, SyncSender},
        Arc, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

use regex::Regex;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use windows::{
    core::IUnknown,
    Win32::{
        Foundation::RECT,
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        },
        UI::{
            Accessibility::{
                IUIAutomation, IUIAutomationTextPattern, IUIAutomationValuePattern,
                TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, CUIAutomation,
                UIA_TextPatternId, UIA_ValuePatternId,
            },
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, GetKeyboardLayout, GetKeyboardState, ToUnicodeEx,
                VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_MENU,
                VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RETURN, VK_SHIFT, VK_SPACE,
            },
            WindowsAndMessaging::{
                GetForegroundWindow, GetWindowThreadProcessId, LLKHF_INJECTED,
                LLKHF_LOWER_IL_INJECTED, GetWindowRect, WM_KEYDOWN, WM_KEYUP,
                WM_SYSKEYDOWN, WM_SYSKEYUP,
            },
        },
    },
};

use crate::{
    bubble_state::{BubbleInputEvent, BubbleState},
    bubble_window::{self, ScreenBounds},
    diagnostics,
    keyboard_hook::{
        RawHookEvent, RawMouseEvent, MODIFIER_ALT, MODIFIER_CONTROL, MODIFIER_SHIFT,
    },
    platform_info::{self, ForegroundAppInfo},
    settings::SettingsStore,
    webview_lifecycle::WebViewLifecycle,
};

pub const EMAIL_CONTEXT_EVENT: &str = "email-context";
const CONTEXT_THREAD_NAME: &str = "email-autocomplete-context-reader";
const EMAIL_AT_END_PATTERN: &str = r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]*$";
const READ_RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);
const TRIGGER_SETTLE_DELAY: Duration = Duration::from_millis(50);
const WECHAT_CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);
const TOUNICODE_DO_NOT_CHANGE_KEYBOARD_STATE: u32 = 0x0004;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EmailContext {
    pub local: String,
    pub domain: String,
}

#[derive(Debug)]
pub enum ContextReadOutcome {
    Matched {
        context: EmailContext,
        bounds: Option<ScreenBounds>,
    },
    NoMatch,
    UiAutomationUnavailable(String),
}

impl ContextReadOutcome {
    fn into_result(self) -> Result<Option<EmailContext>, String> {
        match self {
            Self::Matched { context, .. } => Ok(Some(context)),
            Self::NoMatch => Ok(None),
            Self::UiAutomationUnavailable(error) => Err(error),
        }
    }
}

enum ContextCommand {
    RawKey(RawHookEvent),
    RawMouse(RawMouseEvent),
    ForegroundChanged(isize),
    ReadNow(SyncSender<ContextReadOutcome>),
}

#[derive(Clone)]
pub struct ContextReader {
    command_tx: Sender<ContextCommand>,
}

impl ContextReader {
    pub fn start(
        app: AppHandle,
        bubble_state: BubbleState,
        lifecycle: WebViewLifecycle,
        settings: SettingsStore,
    ) -> Result<Self, String> {
        let (command_tx, command_rx) = mpsc::channel();

        thread::Builder::new()
            .name(CONTEXT_THREAD_NAME.to_string())
            .spawn(move || {
                context_worker_main(app, bubble_state, lifecycle, settings, command_rx)
            })
            .map_err(|error| format!("failed to spawn context reader thread: {error}"))?;

        Ok(Self { command_tx })
    }

    pub fn raw_key_sink(&self) -> Arc<dyn Fn(RawHookEvent) + Send + Sync> {
        let command_tx = self.command_tx.clone();
        Arc::new(move |event| {
            let _ = command_tx.send(ContextCommand::RawKey(event));
        })
    }

    pub fn raw_mouse_sink(&self) -> Arc<dyn Fn(RawMouseEvent) + Send + Sync> {
        let command_tx = self.command_tx.clone();
        Arc::new(move |event| {
            let _ = command_tx.send(ContextCommand::RawMouse(event));
        })
    }

    pub fn foreground_sink(&self) -> Arc<dyn Fn(isize) + Send + Sync> {
        let command_tx = self.command_tx.clone();
        Arc::new(move |hwnd| {
            let _ = command_tx.send(ContextCommand::ForegroundChanged(hwnd));
        })
    }

    pub fn read_now(&self) -> Result<Option<EmailContext>, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.command_tx
            .send(ContextCommand::ReadNow(reply_tx))
            .map_err(|_| "context reader thread is not running".to_string())?;

        reply_rx
            .recv_timeout(READ_RESPONSE_TIMEOUT)
            .map_err(|_| "timed out waiting for context reader thread".to_string())?
            .into_result()
    }
}

struct AtCapture {
    generation: u64,
    typed_local: String,
    typed_domain: String,
    ui_check_at: Option<Instant>,
    deadline: Instant,
    fallback_active: bool,
    boundary_seen: bool,
    foreground: Option<ForegroundAppInfo>,
}

struct WorkerState {
    local_buffer: String,
    at_latch_vk: Option<u32>,
    capture_generation: u64,
    capture: Option<AtCapture>,
}

fn context_worker_main(
    app: AppHandle,
    bubble_state: BubbleState,
    lifecycle: WebViewLifecycle,
    settings: SettingsStore,
    command_rx: Receiver<ContextCommand>,
) {
    let automation = initialize_ui_automation();
    let mut state = WorkerState {
        local_buffer: String::new(),
        at_latch_vk: None,
        capture_generation: 0,
        capture: None,
    };

    loop {
        let command = match next_worker_deadline(&state.capture) {
            Some(deadline) => match command_rx.recv_timeout(
                deadline.saturating_duration_since(Instant::now()),
            ) {
                Ok(command) => Some(command),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match command_rx.recv() {
                Ok(command) => Some(command),
                Err(_) => break,
            },
        };

        if let Some(command) = command {
            match command {
                ContextCommand::RawKey(event) => {
                    if bubble_window::expire_context_if_stale(
                        &app,
                        &bubble_state,
                        &lifecycle,
                    ) {
                        state.local_buffer.clear();
                        state.capture = None;
                    }
                    if clear_context_if_foreground_changed(
                        &app,
                        &bubble_state,
                        &lifecycle,
                        None,
                    ) {
                        state.local_buffer.clear();
                        state.capture = None;
                    }
                    if let Some(activity) = handle_raw_key(&mut state, event) {
                        bubble_window::handle_active_bubble_input(
                            &app,
                            &bubble_state,
                            &lifecycle,
                            &settings,
                            activity,
                        );
                    }
                }
                ContextCommand::RawMouse(event) => {
                    if bubble_window::expire_context_if_stale(
                        &app,
                        &bubble_state,
                        &lifecycle,
                    ) {
                        state.local_buffer.clear();
                        state.capture = None;
                    }
                    if !mouse_is_over_bubble(&app, event) {
                        state.local_buffer.clear();
                        state.capture = None;
                        bubble_window::clear_context_and_hide(
                            &app,
                            &bubble_state,
                            &lifecycle,
                        );
                    }
                }
                ContextCommand::ForegroundChanged(hwnd) => {
                    clear_context_if_foreground_changed(
                        &app,
                        &bubble_state,
                        &lifecycle,
                        Some(hwnd),
                    );
                    state.local_buffer.clear();
                    state.capture = None;
                }
                ContextCommand::ReadNow(reply) => {
                    let outcome = match &automation {
                        Ok((automation, _guard)) => read_current_email_context(automation),
                        Err(error) => {
                            ContextReadOutcome::UiAutomationUnavailable(error.clone())
                        }
                    };
                    let _ = reply.send(outcome);
                }
            }
        }

        process_deadlines(
            &app,
            &bubble_state,
            &lifecycle,
            &settings,
            &automation,
            &mut state,
        );
    }

    drop(automation);
}

fn next_worker_deadline(capture: &Option<AtCapture>) -> Option<Instant> {
    let capture = capture.as_ref()?;
    let ui_check = capture.ui_check_at;
    let capture_timeout = capture.fallback_active.then_some(capture.deadline);
    match (ui_check, capture_timeout) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    }
}

fn mouse_is_over_bubble(app: &AppHandle, event: RawMouseEvent) -> bool {
    let Some(window) = app.get_webview_window("bubble") else {
        return false;
    };
    let Ok(hwnd) = window.hwnd() else {
        return false;
    };
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok()
        && event.x >= rect.left
        && event.x < rect.right
        && event.y >= rect.top
        && event.y < rect.bottom
}

fn clear_context_if_foreground_changed(
    app: &AppHandle,
    bubble_state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    observed_hwnd: Option<isize>,
) -> bool {
    let Some(Some(target_hwnd)) = bubble_state.context_target_hwnd() else {
        return false;
    };
    let current_hwnd = observed_hwnd.or_else(|| {
        let hwnd = unsafe { GetForegroundWindow() };
        (!hwnd.0.is_null()).then_some(hwnd.0 as isize)
    });
    if current_hwnd.is_some_and(|current| current != target_hwnd) {
        bubble_window::clear_context_and_hide(app, bubble_state, lifecycle);
        true
    } else {
        false
    }
}

fn handle_raw_key(state: &mut WorkerState, event: RawHookEvent) -> Option<BubbleInputEvent> {
    let is_key_down = event.message == WM_KEYDOWN || event.message == WM_SYSKEYDOWN;
    let is_key_up = event.message == WM_KEYUP || event.message == WM_SYSKEYUP;
    if !is_key_down && !is_key_up {
        return None;
    }

    if is_key_up {
        if state.at_latch_vk == Some(event.vk_code) {
            state.at_latch_vk = None;
        }
        return None;
    }

    if is_injected(event.flags) {
        return None;
    }

    if event.vk_code == VK_BACK.0 as u32 {
        if let Some(capture) = state.capture.as_mut() {
            if capture.boundary_seen {
                state.local_buffer.pop();
            } else if !capture.typed_domain.is_empty() {
                capture.typed_domain.pop();
            } else {
                state.capture = None;
            }
            return None;
        }

        state.local_buffer.pop();
        return Some(BubbleInputEvent::Backspace);
    }

    let translated = translate_key_to_char(&event);
    let boundary_key = event.vk_code == VK_SPACE.0 as u32
        || event.vk_code == VK_RETURN.0 as u32;

    if translated == Some('@') {
        if state.at_latch_vk == Some(event.vk_code) {
            return None;
        }
        state.at_latch_vk = Some(event.vk_code);
        state.capture_generation = state.capture_generation.wrapping_add(1);
        let generation = state.capture_generation;
        let triggered_at = Instant::now();
        let typed_local = match state.capture.as_ref() {
            Some(capture) if capture.boundary_seen => {
                std::mem::take(&mut state.local_buffer)
            }
            Some(capture) => capture.typed_domain.clone(),
            None => std::mem::take(&mut state.local_buffer),
        };

        diagnostics::write(format_args!(
            "hook.at fired generation={} typed_local={:?}",
            generation, typed_local
        ));

        state.capture = Some(AtCapture {
            generation,
            typed_local,
            typed_domain: String::new(),
            ui_check_at: Some(triggered_at + TRIGGER_SETTLE_DELAY),
            deadline: triggered_at + WECHAT_CAPTURE_TIMEOUT,
            fallback_active: false,
            boundary_seen: false,
            foreground: None,
        });
        return Some(BubbleInputEvent::NewAt);
    }

    if let Some(capture) = state.capture.as_mut() {
        if !capture.boundary_seen {
            match translated {
                Some(character) if is_domain_character(character) => {
                    capture.typed_domain.push(character);
                }
                Some(_) | None if boundary_key => {
                    capture.boundary_seen = true;
                }
                Some(_) => {
                    capture.boundary_seen = true;
                }
                None => {}
            }
            return None;
        }

        // After a boundary the previous capture is closed; start collecting
        // a possible local part for the next '@' while waiting for finalize.
        update_local_buffer(&mut state.local_buffer, translated);
        return None;
    }

    update_local_buffer(&mut state.local_buffer, translated);
    let command_modifier =
        event.modifier_mask & (MODIFIER_CONTROL | MODIFIER_ALT) != 0;
    match translated {
        Some(_) if command_modifier => {
            state.local_buffer.clear();
            Some(BubbleInputEvent::ClearContext)
        }
        Some(character) if is_domain_character(character) => {
            Some(BubbleInputEvent::Character(character))
        }
        Some(_) => {
            state.local_buffer.clear();
            Some(BubbleInputEvent::ClearContext)
        }
        None if is_modifier_only_key(event.vk_code) => None,
        None => {
            state.local_buffer.clear();
            Some(BubbleInputEvent::ClearContext)
        }
    }
}

fn is_modifier_only_key(vk_code: u32) -> bool {
    let vk_code = vk_code as u16;
    matches!(
        vk_code,
        0x10..=0x12 // Shift, Control, Alt
            | 0x14 // Caps Lock
            | 0x5B..=0x5D // Windows and Menu keys
            | 0xA0..=0xA5 // Left/right Shift, Control, Alt
    )
}

fn update_local_buffer(local_buffer: &mut String, translated: Option<char>) {
    match translated {
        Some(character) if is_local_character(character) => local_buffer.push(character),
        Some(_) => local_buffer.clear(),
        None => {}
    }
}

fn process_deadlines(
    app: &AppHandle,
    bubble_state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    settings: &SettingsStore,
    automation: &Result<(IUIAutomation, ComInitializationGuard), String>,
    state: &mut WorkerState,
) {
    let now = Instant::now();

    let should_check_ui = state
        .capture
        .as_ref()
        .and_then(|capture| capture.ui_check_at)
        .is_some_and(|deadline| now >= deadline);

    if should_check_ui {
        if let Some(capture) = state.capture.as_mut() {
            capture.ui_check_at = None;
            let foreground = platform_info::inspect_foreground_app();
            let is_wechat = foreground
                .as_ref()
                .map(|info| info.is_wechat)
                .unwrap_or(false);

            match &foreground {
                Some(info) => diagnostics::write(format_args!(
                    "foreground class={:?} process={:?} pid={} is_wechat={}",
                    info.class_name, info.process_name, info.process_id, info.is_wechat
                )),
                None => diagnostics::write(format_args!("foreground unavailable")),
            }

            if is_wechat {
                log_wechat_elevation(foreground.as_ref());
            }

            let outcome = match automation {
                Ok((automation, _guard)) => read_current_email_context(automation),
                Err(error) => {
                    diagnostics::write(format_args!(
                        "uia.unavailable generation={} error={}",
                        capture.generation, error
                    ));
                    ContextReadOutcome::UiAutomationUnavailable(error.clone())
                }
            };

            if let ContextReadOutcome::Matched { context, bounds } = &outcome {
                diagnostics::write(format_args!(
                    "candidates.calculated generation={} source=uia local={:?} domain={:?}",
                    capture.generation, context.local, context.domain
                ));
                show_context(
                    app,
                    bubble_state,
                    lifecycle,
                    settings,
                    context.clone(),
                    *bounds,
                    is_wechat,
                    foreground.as_ref().map(|info| info.hwnd),
                );
                state.capture = None;
                return;
            }

            if is_wechat {
                capture.foreground = foreground;
                capture.fallback_active = true;
                diagnostics::write(format_args!(
                    "wechat.fallback.active generation={} local={:?} domain={:?} boundary={}",
                    capture.generation,
                    capture.typed_local,
                    capture.typed_domain,
                    capture.boundary_seen
                ));

                if capture.boundary_seen {
                    let capture = state.capture.take().expect("capture exists");
                    finalize_wechat_capture(
                        app,
                        bubble_state,
                        lifecycle,
                        settings,
                        capture,
                        "boundary",
                    );
                }
            } else {
                diagnostics::write(format_args!(
                    "uia.no_match generation={} fallback=not_wechat",
                    capture.generation
                ));
                state.capture = None;
            }
        }
    }

    let should_finalize_capture = state
        .capture
        .as_ref()
        .filter(|capture| capture.fallback_active)
        .is_some_and(|capture| {
            capture.boundary_seen || Instant::now() >= capture.deadline
        });

    if should_finalize_capture {
        let capture = state.capture.take().expect("capture exists");
        let reason = if capture.boundary_seen {
            "boundary"
        } else {
            "timeout"
        };
        finalize_wechat_capture(
            app,
            bubble_state,
            lifecycle,
            settings,
            capture,
            reason,
        );
    }
}

fn finalize_wechat_capture(
    app: &AppHandle,
    bubble_state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    settings: &SettingsStore,
    capture: AtCapture,
    reason: &str,
) {
    let combined = format!(
        "{}@{}",
        capture.typed_local, capture.typed_domain
    );
    diagnostics::write(format_args!(
        "wechat.capture.finalize generation={} reason={} typed_local={:?} typed_domain={:?}",
        capture.generation,
        reason,
        capture.typed_local,
        capture.typed_domain
    ));

    let target_hwnd = capture.foreground.as_ref().map(|info| info.hwnd);
    if let Some(context) =
        parse_wechat_capture(&capture.typed_local, &capture.typed_domain)
    {
        show_context(
            app,
            bubble_state,
            lifecycle,
            settings,
            context,
            None,
            true,
            target_hwnd,
        );
    } else {
        diagnostics::write(format_args!(
            "wechat.capture.no_match generation={} combined={:?}",
            capture.generation, combined
        ));
    }
}

fn show_context(
    app: &AppHandle,
    bubble_state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    settings: &SettingsStore,
    context: EmailContext,
    bounds: Option<ScreenBounds>,
    is_wechat: bool,
    target_hwnd: Option<isize>,
) {
    diagnostics::write(format_args!(
        "email-context: {}@{}",
        context.local, context.domain
    ));
    let _ = app.emit(EMAIL_CONTEXT_EVENT, context.clone());

    let candidates = bubble_state.match_suffixes(&context.domain);
    diagnostics::write(format_args!(
        "candidates.match local={:?} domain={:?} count={} is_wechat={}",
        context.local,
        context.domain,
        candidates.len(),
        is_wechat
    ));

    if !candidates.is_empty() {
        bubble_window::show_candidates(
            app,
            bubble_state,
            lifecycle,
            settings,
            context.local,
            context.domain,
            candidates,
            bounds,
            is_wechat,
            target_hwnd,
        );
    }
}

fn log_wechat_elevation(foreground: Option<&ForegroundAppInfo>) {
    let own_elevated = platform_info::current_process_is_elevated();
    let target_elevated = foreground.and_then(|info| {
        platform_info::process_is_elevated(info.process_id)
    });

    if own_elevated == Some(false) && target_elevated != Some(false) {
        diagnostics::write(format_args!(
            "WECHAT_UIPI_WARNING: Weixin is elevated or cannot be queried while EmailAutocomplete is not. Run EmailAutocomplete as administrator, or use a polling fallback if the hook does not fire."
        ));
    }
}

struct ComInitializationGuard;

impl Drop for ComInitializationGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

fn initialize_ui_automation() -> Result<(IUIAutomation, ComInitializationGuard), String> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .map_err(|error| format!("CoInitializeEx failed: {error}"))?;
    }

    let com_guard = ComInitializationGuard;
    let automation: IUIAutomation = unsafe {
        CoCreateInstance(
            &CUIAutomation,
            None::<&IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    }
    .map_err(|error| format!("failed to create IUIAutomation: {error}"))?;
    Ok((automation, com_guard))
}

fn read_current_email_context(automation: &IUIAutomation) -> ContextReadOutcome {
    match read_focused_control_snapshot(automation) {
        Ok(snapshot) => {
            diagnostics::write(format_args!(
                "uia.read.success text={:?} bounds={:?}",
                snapshot.text, snapshot.bounds
            ));
            match match_email_context(&snapshot.text) {
                Some(context) => ContextReadOutcome::Matched {
                    context,
                    bounds: snapshot.bounds,
                },
                None => ContextReadOutcome::NoMatch,
            }
        }
        Err(error) => {
            diagnostics::write(format_args!("uia.read.failed error={}", error));
            ContextReadOutcome::UiAutomationUnavailable(error)
        }
    }
}

#[derive(Debug)]
struct FocusedControlSnapshot {
    text: String,
    bounds: Option<ScreenBounds>,
}

#[allow(dead_code)]
pub fn read_focused_control_text(automation: &IUIAutomation) -> Result<String, String> {
    read_focused_control_snapshot(automation).map(|snapshot| snapshot.text)
}

fn read_focused_control_snapshot(
    automation: &IUIAutomation,
) -> Result<FocusedControlSnapshot, String> {
    let focused = unsafe { automation.GetFocusedElement() }
        .map_err(|error| format!("GetFocusedElement failed: {error}"))?;
    let bounds = unsafe { focused.CurrentBoundingRectangle() }
        .ok()
        .and_then(|rectangle| {
            (rectangle.right > rectangle.left && rectangle.bottom > rectangle.top).then_some(
                ScreenBounds {
                    left: rectangle.left,
                    top: rectangle.top,
                    right: rectangle.right,
                    bottom: rectangle.bottom,
                },
            )
        });

    let value_pattern_error =
        match unsafe { focused.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
        {
            Ok(pattern) => match unsafe { pattern.CurrentValue() } {
                Ok(value) => {
                    return Ok(FocusedControlSnapshot {
                        text: value.to_string(),
                        bounds,
                    });
                }
                Err(error) => format!("IUIAutomationValuePattern::CurrentValue failed: {error}"),
            },
            Err(error) => format!("IUIAutomationValuePattern is unavailable: {error}"),
        };

    let text_pattern = unsafe {
        focused.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
    }
    .map_err(|text_pattern_error| {
        format!(
            "{value_pattern_error}; IUIAutomationTextPattern is also unavailable: {text_pattern_error}"
        )
    })?;
    let text = read_text_before_caret(&text_pattern)?;
    Ok(FocusedControlSnapshot { text, bounds })
}

fn read_text_before_caret(pattern: &IUIAutomationTextPattern) -> Result<String, String> {
    let document = unsafe { pattern.DocumentRange() }
        .map_err(|error| format!("IUIAutomationTextPattern::DocumentRange failed: {error}"))?;

    if let Ok(selection) = unsafe { pattern.GetSelection() } {
        if unsafe { selection.Length() }.unwrap_or(0) > 0 {
            if let Ok(caret_range) = unsafe { selection.GetElement(0) } {
                if let Ok(prefix) = unsafe { document.Clone() } {
                    let moved = unsafe {
                        prefix.MoveEndpointByRange(
                            TextPatternRangeEndpoint_End,
                            &caret_range,
                            TextPatternRangeEndpoint_Start,
                        )
                    };
                    if moved.is_ok() {
                        if let Ok(text) = unsafe { prefix.GetText(-1) } {
                            return Ok(text.to_string());
                        }
                    }
                }
            }
        }
    }

    unsafe { document.GetText(-1) }
        .map(|text| text.to_string())
        .map_err(|error| format!("IUIAutomationTextRange::GetText failed: {error}"))
}

pub fn match_email_context(text: &str) -> Option<EmailContext> {
    static EMAIL_AT_END: OnceLock<Regex> = OnceLock::new();
    let regex = EMAIL_AT_END.get_or_init(|| {
        Regex::new(EMAIL_AT_END_PATTERN).expect("email-at-end regex must be valid")
    });
    let matched = regex.find(text)?.as_str();
    let (local, domain) = matched.split_once('@')?;
    Some(EmailContext {
        local: local.to_string(),
        domain: domain.to_string(),
    })
}

fn translate_key_to_char(event: &RawHookEvent) -> Option<char> {
    let mut key_state = [0u8; 256];
    if unsafe { GetKeyboardState(&mut key_state) }.is_err() {
        return None;
    }

    let shift_down = event.modifier_mask & MODIFIER_SHIFT != 0;
    let control_down = event.modifier_mask & MODIFIER_CONTROL != 0;
    let alt_down = event.modifier_mask & MODIFIER_ALT != 0;

    set_modifier_state(&mut key_state, VK_LSHIFT, shift_down);
    set_modifier_state(&mut key_state, VK_RSHIFT, shift_down);
    set_modifier_state(&mut key_state, VK_SHIFT, shift_down);
    set_modifier_state(&mut key_state, VK_LCONTROL, control_down);
    set_modifier_state(&mut key_state, VK_RCONTROL, control_down);
    set_modifier_state(&mut key_state, VK_CONTROL, control_down);
    set_modifier_state(&mut key_state, VK_LMENU, alt_down);
    set_modifier_state(&mut key_state, VK_RMENU, alt_down);
    set_modifier_state(&mut key_state, VK_MENU, alt_down);

    // Some layouts expose AltGr as right Ctrl + right Alt; preserve live
    // modifier state where the snapshot flags do not cover it.
    for key in [
        VK_LSHIFT,
        VK_RSHIFT,
        VK_SHIFT,
        VK_LCONTROL,
        VK_RCONTROL,
        VK_CONTROL,
        VK_LMENU,
        VK_RMENU,
        VK_MENU,
    ] {
        let state = unsafe { GetAsyncKeyState(key.0 as i32) };
        if (state as u16 & 0x8000) != 0 {
            key_state[key.0 as usize] |= 0x80;
        }
    }

    let foreground_window = unsafe { GetForegroundWindow() };
    let foreground_thread = unsafe { GetWindowThreadProcessId(foreground_window, None) };
    let layout = unsafe { GetKeyboardLayout(foreground_thread) };

    let mut buffer = [0u16; 8];
    let translated = unsafe {
        ToUnicodeEx(
            event.vk_code,
            event.scan_code,
            &key_state,
            &mut buffer,
            TOUNICODE_DO_NOT_CHANGE_KEYBOARD_STATE,
            Some(layout),
        )
    };
    if translated == 1 {
        char::from_u32(buffer[0] as u32)
    } else {
        None
    }
}

fn set_modifier_state(key_state: &mut [u8; 256], key: VIRTUAL_KEY, down: bool) {
    let state = &mut key_state[key.0 as usize];
    if down {
        *state |= 0x80;
    } else {
        *state &= !0x80;
    }
}

fn is_injected(flags: u32) -> bool {
    let injected = LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0;
    flags & injected != 0
}

fn is_local_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '%' | '+' | '-')
}

fn is_domain_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '-')
}

pub fn parse_wechat_capture(typed_local: &str, typed_domain: &str) -> Option<EmailContext> {
    if typed_local.is_empty()
        || !typed_local.chars().all(is_local_character)
        || !typed_domain.chars().all(is_domain_character)
    {
        return None;
    }

    let combined = format!("{typed_local}@{typed_domain}");
    let context = match_email_context(&combined)?;
    (context.local == typed_local && context.domain == typed_domain)
        .then_some(context)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_email_prefix_at_end() {
        assert_eq!(
            match_email_context("prefix zhang@g"),
            Some(EmailContext {
                local: "zhang".to_string(),
                domain: "g".to_string(),
            })
        );
        assert_eq!(
            match_email_context("a.b+tag@example.com"),
            Some(EmailContext {
                local: "a.b+tag".to_string(),
                domain: "example.com".to_string(),
            })
        );
    }

    #[test]
    fn allows_empty_domain_immediately_after_at() {
        assert_eq!(
            match_email_context("zhang@"),
            Some(EmailContext {
                local: "zhang".to_string(),
                domain: String::new(),
            })
        );
    }

    #[test]
    fn rejects_non_matching_or_full_width_at() {
        assert_eq!(match_email_context("zhang"), None);
        assert_eq!(match_email_context("zhang@example.com "), None);
        assert_eq!(match_email_context("zhang＠g"), None);
    }

    #[test]
    fn parses_wechat_capture_buffers() {
        assert_eq!(
            parse_wechat_capture("zhang", "g"),
            Some(EmailContext {
                local: "zhang".to_string(),
                domain: "g".to_string(),
            })
        );
        assert_eq!(
            parse_wechat_capture("Zhang.Smith", "Example.COM"),
            Some(EmailContext {
                local: "Zhang.Smith".to_string(),
                domain: "Example.COM".to_string(),
            })
        );
        assert_eq!(parse_wechat_capture("", "g"), None);
        assert_eq!(parse_wechat_capture("zhang", "g space"), None);
        assert_eq!(parse_wechat_capture("zhang", "g@x"), None);
    }

    #[test]
    fn capture_character_classes_match_email_rules() {
        assert!(is_local_character('A'));
        assert!(is_local_character('+'));
        assert!(!is_local_character('@'));
        assert!(is_domain_character('-'));
        assert!(!is_domain_character('_'));
        assert!(!is_domain_character(' '));
    }
}
