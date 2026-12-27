use std::{
    ffi::c_void,
    ptr::copy_nonoverlapping,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::Duration,
};

use enigo::{Direction, Enigo, Key, Keyboard, Settings};
use tauri::AppHandle;
use windows::{
    Win32::{
        Foundation::{GlobalFree, HANDLE, HWND},
        System::{
            DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
            Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
            Threading::{AttachThreadInput, GetCurrentThreadId},
        },
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, VIRTUAL_KEY, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN,
                VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
            },
            WindowsAndMessaging::{
                GetForegroundWindow, GetWindowThreadProcessId, IsWindow, SetForegroundWindow,
            },
        },
    },
};

use crate::{
    bubble_state::{AdoptionRequest, BubbleState},
    bubble_window,
    diagnostics,
    webview_lifecycle::WebViewLifecycle,
};

const CF_UNICODETEXT: u32 = 13;
const MODIFIER_RELEASE_TIMEOUT: Duration = Duration::from_millis(20);
const CLIPBOARD_NOTICE_DURATION: Duration = Duration::from_millis(1600);
const ADOPTION_THREAD_NAME: &str = "email-autocomplete-adoption-writer";

const MODIFIER_KEYS: [(VIRTUAL_KEY, Key); 8] = [
    (VK_LSHIFT, Key::LShift),
    (VK_RSHIFT, Key::RShift),
    (VK_LCONTROL, Key::LControl),
    (VK_RCONTROL, Key::RControl),
    (VK_LMENU, Key::LMenu),
    (VK_RMENU, Key::RMenu),
    (VK_LWIN, Key::LWin),
    (VK_RWIN, Key::RWin),
];

#[derive(Clone)]
pub struct AdoptionWriter {
    request_tx: Sender<AdoptionRequest>,
}

impl AdoptionWriter {
    pub fn start(
        app: AppHandle,
        bubble_state: BubbleState,
        lifecycle: WebViewLifecycle,
    ) -> Result<Self, String> {
        let (request_tx, request_rx) = mpsc::channel();

        thread::Builder::new()
            .name(ADOPTION_THREAD_NAME.to_string())
            .spawn(move || worker_main(app, bubble_state, lifecycle, request_rx))
            .map_err(|error| format!("failed to spawn adoption writer thread: {error}"))?;

        Ok(Self { request_tx })
    }

    pub fn submit(&self, request: AdoptionRequest) -> Result<(), String> {
        self.request_tx
            .send(request)
            .map_err(|_| "adoption writer thread is not running".to_string())
    }
}

fn worker_main(
    app: AppHandle,
    bubble_state: BubbleState,
    lifecycle: WebViewLifecycle,
    request_rx: Receiver<AdoptionRequest>,
) {
    while let Ok(request) = request_rx.recv() {
        process_request(&app, &bubble_state, &lifecycle, request);
    }
}

fn process_request(
    app: &AppHandle,
    bubble_state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    request: AdoptionRequest,
) {
    let Some(missing) = compute_missing_suffix(&request.typed_domain, &request.suffix) else {
        fail_and_hide(
            app,
            bubble_state,
            lifecycle,
            request.session_id,
            "候选后缀与已输入 domain 不匹配",
        );
        return;
    };

    diagnostics::write(format_args!(
        "adoption.start session={} is_wechat={} typed_local={:?} typed_domain={:?} suffix={:?} missing={:?} target_hwnd={:?}",
        request.session_id,
        request.is_wechat,
        request.local,
        request.typed_domain,
        request.suffix,
        missing,
        request.target_hwnd
    ));

    if missing.is_empty() {
        bubble_state.record_tab_adoption(&request.suffix);
        diagnostics::write(format_args!(
            "adoption.no_write session={} reason=already_complete suffix={}",
            request.session_id, request.suffix
        ));
        bubble_window::hide_for_session(
            app,
            bubble_state,
            lifecycle,
            request.session_id,
        );
        return;
    }

    ensure_target_foreground(request.target_hwnd);
    thread::sleep(Duration::from_millis(20));

    match write_clipboard_and_paste(&missing) {
        Ok(()) => {
            finish_adoption(
                app,
                bubble_state,
                lifecycle,
                &request,
                &missing,
                "clipboard + simulated Ctrl+V append",
            );
            return;
        }
        Err(error) => {
            diagnostics::write(format_args!(
                "adoption.clipboard_paste.failed error={error}"
            ));
        }
    }

    ensure_target_foreground(request.target_hwnd);
    thread::sleep(Duration::from_millis(20));
    match write_with_enigo(&missing) {
        Ok(()) => {
            finish_adoption(
                app,
                bubble_state,
                lifecycle,
                &request,
                &missing,
                "enigo per-character Unicode append",
            );
        }
        Err(error) => {
            diagnostics::write(format_args!("adoption.enigo.failed error={error}"));
            clipboard_fallback(app, bubble_state, lifecycle, &request, &missing);
        }
    }
}

pub fn compute_missing_suffix(typed_domain: &str, candidate_suffix: &str) -> Option<String> {
    let candidate_domain = candidate_suffix.strip_prefix('@').unwrap_or(candidate_suffix);
    let typed_len = typed_domain.len();

    if typed_len > candidate_domain.len()
        || !candidate_domain
            .get(..typed_len)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(typed_domain))
    {
        return None;
    }

    Some(candidate_domain[typed_len..].to_string())
}

fn finish_adoption(
    app: &AppHandle,
    bubble_state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    request: &AdoptionRequest,
    missing: &str,
    method: &str,
) {
    bubble_state.record_tab_adoption(&request.suffix);
    diagnostics::write(format_args!(
        "adoption.success method={method} missing={missing:?} suffix={}",
        request.suffix
    ));
    bubble_window::hide_for_session(
        app,
        bubble_state,
        lifecycle,
        request.session_id,
    );
}

fn clipboard_fallback(
    app: &AppHandle,
    bubble_state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    request: &AdoptionRequest,
    missing: &str,
) {
    match write_clipboard_text(missing) {
        Ok(()) => {
            bubble_state.record_tab_adoption(&request.suffix);
            diagnostics::write(format_args!(
                "adoption.clipboard_only missing={missing:?}"
            ));
            bubble_window::emit_notice(app, "已复制缺失后缀，请按 Ctrl+V 粘贴");
            thread::sleep(CLIPBOARD_NOTICE_DURATION);
            bubble_window::hide_for_session(
                app,
                bubble_state,
                lifecycle,
                request.session_id,
            );
        }
        Err(error) => {
            fail_and_hide(
                app,
                bubble_state,
                lifecycle,
                request.session_id,
                &format!("采纳失败，请检查输入法或手动输入（{error}）"),
            );
        }
    }
}

fn fail_and_hide(
    app: &AppHandle,
    bubble_state: &BubbleState,
    lifecycle: &WebViewLifecycle,
    session_id: u64,
    message: &str,
) {
    diagnostics::write(format_args!("adoption.failed message={message:?}"));
    bubble_window::emit_notice(app, message);
    thread::sleep(CLIPBOARD_NOTICE_DURATION);
    bubble_window::hide_for_session(app, bubble_state, lifecycle, session_id);
}

fn ensure_target_foreground(target_hwnd: Option<isize>) {
    let Some(raw_hwnd) = target_hwnd.filter(|value| *value != 0) else {
        return;
    };
    let target = HWND(raw_hwnd as *mut c_void);

    unsafe {
        if !IsWindow(Some(target)).as_bool() {
            return;
        }
        let foreground = GetForegroundWindow();
        if foreground == target {
            return;
        }

        let current_thread = GetCurrentThreadId();
        let foreground_thread = GetWindowThreadProcessId(foreground, None);
        let attached = foreground_thread != 0
            && AttachThreadInput(current_thread, foreground_thread, true).as_bool();
        let result = SetForegroundWindow(target);
        if attached {
            let _ = AttachThreadInput(current_thread, foreground_thread, false);
        }

        diagnostics::write(format_args!(
            "adoption.target_focus_restore target={:#x} success={}",
            raw_hwnd, result.as_bool()
        ));
    }
}

fn write_with_enigo(missing: &str) -> Result<(), String> {
    let mut enigo = Enigo::new(&Settings::default())
        .map_err(|error| format!("failed to create enigo instance: {error:?}"))?;
    release_pressed_modifiers(&mut enigo)?;
    thread::sleep(MODIFIER_RELEASE_TIMEOUT);

    for character in missing.chars() {
        enigo
            .text(&character.to_string())
            .map_err(|error| format!("enigo Unicode input failed: {error:?}"))?;
    }
    Ok(())
}

fn write_clipboard_and_paste(text: &str) -> Result<(), String> {
    write_clipboard_text(text)?;

    let mut enigo = Enigo::new(&Settings::default())
        .map_err(|error| format!("failed to create enigo instance: {error:?}"))?;
    release_pressed_modifiers(&mut enigo)?;
    thread::sleep(MODIFIER_RELEASE_TIMEOUT);

    enigo
        .key(Key::Control, Direction::Press)
        .map_err(|error| format!("failed to press Control for paste: {error:?}"))?;
    let paste_result = enigo
        .key(Key::V, Direction::Click)
        .map_err(|error| format!("failed to press V for paste: {error:?}"));
    let release_result = enigo
        .key(Key::Control, Direction::Release)
        .map_err(|error| format!("failed to release Control after paste: {error:?}"));
    paste_result?;
    release_result
}

fn release_pressed_modifiers(enigo: &mut Enigo) -> Result<(), String> {
    for (virtual_key, key) in MODIFIER_KEYS {
        let state = unsafe { GetAsyncKeyState(virtual_key.0 as i32) };
        if (state as u16 & 0x8000) != 0 {
            enigo
                .key(key, Direction::Release)
                .map_err(|error| format!("failed to release modifier {key:?}: {error:?}"))?;
        }
    }
    Ok(())
}

fn write_clipboard_text(text: &str) -> Result<(), String> {
    let mut last_open_error = None;
    for _ in 0..3 {
        match unsafe { OpenClipboard(None) } {
            Ok(()) => {
                last_open_error = None;
                break;
            }
            Err(error) => {
                last_open_error = Some(error);
                thread::sleep(MODIFIER_RELEASE_TIMEOUT);
            }
        }
    }
    if let Some(error) = last_open_error {
        return Err(format!("OpenClipboard failed: {error}"));
    }

    let result = write_clipboard_while_open(text);
    let _ = unsafe { CloseClipboard() };
    result
}

fn write_clipboard_while_open(text: &str) -> Result<(), String> {
    unsafe { EmptyClipboard() }.map_err(|error| format!("EmptyClipboard failed: {error}"))?;

    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .ok_or_else(|| "clipboard text is too large".to_string())?;

    let global = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }
        .map_err(|error| format!("GlobalAlloc failed: {error}"))?;
    let destination = unsafe { GlobalLock(global) };
    if destination.is_null() {
        let _ = unsafe { GlobalFree(Some(global)) };
        return Err("GlobalLock failed".to_string());
    }

    unsafe {
        copy_nonoverlapping(wide.as_ptr(), destination.cast::<u16>(), wide.len());
    }
    let _ = unsafe { GlobalUnlock(global) };

    let clipboard_handle = HANDLE(global.0);
    if let Err(error) = unsafe { SetClipboardData(CF_UNICODETEXT, Some(clipboard_handle)) } {
        let _ = unsafe { GlobalFree(Some(global)) };
        return Err(format!("SetClipboardData failed: {error}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_only_the_missing_suffix() {
        assert_eq!(
            compute_missing_suffix("g", "@gmail.com"),
            Some("mail.com".to_string())
        );
        assert_eq!(
            compute_missing_suffix("", "@qq.com"),
            Some("qq.com".to_string())
        );
        assert_eq!(
            compute_missing_suffix("GM", "@gmail.com"),
            Some("ail.com".to_string())
        );
        assert_eq!(
            compute_missing_suffix("gmail.com", "@gmail.com"),
            Some(String::new())
        );
        assert_eq!(compute_missing_suffix("x", "@gmail.com"), None);
    }
}
