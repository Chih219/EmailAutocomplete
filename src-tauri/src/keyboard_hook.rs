use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::Duration,
};

use windows::Win32::{
    Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_CONTROL, VK_MENU, VK_SHIFT, VK_TAB,
        },
        WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW,
            SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG,
            PM_NOREMOVE, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN,
            WM_SYSKEYUP,
        },
    },
};

const HOOK_THREAD_NAME: &str = "email-autocomplete-keyboard-hook";
const WM_SET_HOOK_ENABLED: u32 = WM_APP + 1;
const WM_SHUTDOWN_HOOK: u32 = WM_APP + 2;
const THREAD_START_TIMEOUT: Duration = Duration::from_secs(5);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy)]
pub struct RawHookEvent {
    pub message: u32,
    pub vk_code: u32,
    pub scan_code: u32,
    pub flags: u32,
    pub modifier_mask: u8,
}

pub const MODIFIER_SHIFT: u8 = 1;
pub const MODIFIER_CONTROL: u8 = 2;
pub const MODIFIER_ALT: u8 = 4;

struct TriggerContext {
    enabled: AtomicBool,
    key_sink: Arc<dyn Fn(RawHookEvent) + Send + Sync>,
    on_tab_key_down: Arc<dyn Fn() -> bool + Send + Sync>,
}

static TRIGGER_CONTEXT: OnceLock<Arc<TriggerContext>> = OnceLock::new();

struct HookCommand {
    enabled: bool,
    reply: SyncSender<Result<(), String>>,
}

pub struct HookController {
    thread_id: u32,
    command_tx: Sender<HookCommand>,
    thread_handle: Mutex<Option<thread::JoinHandle<()>>>,
    shutdown_sent: AtomicBool,
}

impl HookController {
    pub fn set_enabled(&self, enabled: bool) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);

        self.command_tx
            .send(HookCommand {
                enabled,
                reply: reply_tx,
            })
            .map_err(|_| "keyboard hook thread is not running".to_string())?;

        unsafe {
            PostThreadMessageW(self.thread_id, WM_SET_HOOK_ENABLED, WPARAM(0), LPARAM(0))
        }
        .map_err(|error| format!("failed to wake keyboard hook thread: {error}"))?;

        reply_rx
            .recv_timeout(COMMAND_TIMEOUT)
            .map_err(|_| "timed out waiting for keyboard hook thread".to_string())?
    }

    pub fn shutdown(&self) -> Result<(), String> {
        let mut post_error = None;

        if !self.shutdown_sent.swap(true, Ordering::AcqRel) {
            if let Err(error) = unsafe {
                PostThreadMessageW(self.thread_id, WM_SHUTDOWN_HOOK, WPARAM(0), LPARAM(0))
            } {
                post_error = Some(format!(
                    "failed to post shutdown to keyboard hook thread: {error}"
                ));
            }
        }

        if let Ok(mut thread_handle) = self.thread_handle.lock() {
            if let Some(thread_handle) = thread_handle.take() {
                if thread_handle.join().is_err() {
                    return Err("keyboard hook thread panicked".to_string());
                }
            }
        }

        match post_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Drop for HookController {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

pub fn start(
    key_sink: Arc<dyn Fn(RawHookEvent) + Send + Sync>,
    on_tab_key_down: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<HookController, String> {
    let context = Arc::new(TriggerContext {
        enabled: AtomicBool::new(false),
        key_sink,
        on_tab_key_down,
    });

    TRIGGER_CONTEXT
        .set(Arc::clone(&context))
        .map_err(|_| "keyboard hook was already initialized".to_string())?;

    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (command_tx, command_rx) = mpsc::channel();

    let thread_handle = thread::Builder::new()
        .name(HOOK_THREAD_NAME.to_string())
        .spawn(move || hook_thread_main(command_rx, ready_tx))
        .map_err(|error| format!("failed to spawn keyboard hook thread: {error}"))?;

    let thread_id = match ready_rx.recv_timeout(THREAD_START_TIMEOUT) {
        Ok(Ok(thread_id)) => thread_id,
        Ok(Err(error)) => {
            let _ = thread_handle.join();
            return Err(error);
        }
        Err(_) => {
            return Err("timed out waiting for keyboard hook thread to start".to_string());
        }
    };

    Ok(HookController {
        thread_id,
        command_tx,
        thread_handle: Mutex::new(Some(thread_handle)),
        shutdown_sent: AtomicBool::new(false),
    })
}

fn hook_thread_main(command_rx: Receiver<HookCommand>, ready_tx: SyncSender<Result<u32, String>>) {
    let mut hook = match unsafe { install_hook() } {
        Ok(hook) => Some(hook),
        Err(error) => {
            let _ = ready_tx.send(Err(error));
            return;
        }
    };

    let thread_id = unsafe { GetCurrentThreadId() };
    let mut message = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
    }

    if let Err(error) = unsafe { apply_enabled(&mut hook, true) } {
        let _ = ready_tx.send(Err(error));
        return;
    }

    if ready_tx.send(Ok(thread_id)).is_err() {
        if let Some(hook) = hook {
            let _ = unsafe { UnhookWindowsHookEx(hook) };
        }
        return;
    }

    loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };

        if result.0 == -1 {
            eprintln!("[keyboard-hook] GetMessageW failed");
            break;
        }
        if result.0 == 0 {
            break;
        }
        if message.message == WM_SET_HOOK_ENABLED {
            while let Ok(command) = command_rx.try_recv() {
                let result = unsafe { apply_enabled(&mut hook, command.enabled) };
                let _ = command.reply.send(result);
            }
            continue;
        }
        if message.message == WM_SHUTDOWN_HOOK {
            break;
        }

        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    if let Some(context) = TRIGGER_CONTEXT.get() {
        context.enabled.store(false, Ordering::Release);
    }
    if let Some(hook) = hook {
        if let Err(error) = unsafe { UnhookWindowsHookEx(hook) } {
            eprintln!("[keyboard-hook] UnhookWindowsHookEx failed: {error}");
        }
    }
}

unsafe fn install_hook() -> Result<HHOOK, String> {
    let module = unsafe { GetModuleHandleW(None) }
        .map_err(|error| format!("GetModuleHandleW failed: {error}"))?;

    unsafe {
        SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(keyboard_hook_proc),
            Some(HINSTANCE(module.0)),
            0,
        )
    }
    .map_err(|error| format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {error}"))
}

unsafe fn apply_enabled(hook: &mut Option<HHOOK>, enabled: bool) -> Result<(), String> {
    let Some(context) = TRIGGER_CONTEXT.get() else {
        return Err("keyboard hook context is unavailable".to_string());
    };

    if !enabled {
        context.enabled.store(false, Ordering::Release);
        if let Some(current_hook) = *hook {
            unsafe { UnhookWindowsHookEx(current_hook) }
                .map_err(|error| format!("UnhookWindowsHookEx failed: {error}"))?;
            *hook = None;
        }
        return Ok(());
    }

    if hook.is_none() {
        *hook = Some(unsafe { install_hook() }?);
    }
    context.enabled.store(true, Ordering::Release);
    Ok(())
}

unsafe extern "system" fn keyboard_hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && unsafe { handle_keyboard_event(wparam, lparam) } {
        return LRESULT(1);
    }

    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe fn handle_keyboard_event(wparam: WPARAM, lparam: LPARAM) -> bool {
    let Some(context) = TRIGGER_CONTEXT.get() else {
        return false;
    };
    if !context.enabled.load(Ordering::Acquire) || lparam.0 == 0 {
        return false;
    }

    let message = wparam.0 as u32;
    let is_key_down = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
    let is_key_up = message == WM_KEYUP || message == WM_SYSKEYUP;
    if !is_key_down && !is_key_up {
        return false;
    }

    let keyboard = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };

    // Tab interception is the only synchronous decision in the hook callback.
    if is_key_down && keyboard.vkCode == VK_TAB.0 as u32 && (context.on_tab_key_down)() {
        return true;
    }

    // Everything else is queued as a tiny raw event. No translation, process
    // lookup, UIA, logging, or other slow work happens in this callback.
    (context.key_sink)(RawHookEvent {
        message,
        vk_code: keyboard.vkCode,
        scan_code: keyboard.scanCode,
        flags: keyboard.flags.0,
        modifier_mask: current_modifier_mask(),
    });
    false
}

fn current_modifier_mask() -> u8 {
    let mut mask = 0;
    if key_is_down(VK_SHIFT) {
        mask |= MODIFIER_SHIFT;
    }
    if key_is_down(VK_CONTROL) {
        mask |= MODIFIER_CONTROL;
    }
    if key_is_down(VK_MENU) {
        mask |= MODIFIER_ALT;
    }
    mask
}

fn key_is_down(key: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY) -> bool {
    let state = unsafe { GetAsyncKeyState(key.0 as i32) };
    (state as u16 & 0x8000) != 0
}
