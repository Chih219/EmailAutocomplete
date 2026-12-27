use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use tauri::{AppHandle, Manager, WebviewWindow};
use webview2_com::{
    Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, ICoreWebView2_3, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    },
    TrySuspendCompletedHandler,
};
use windows::core::Interface;

use crate::diagnostics;

const BUBBLE_SUSPEND_DELAY: Duration = Duration::from_secs(30);
const MAIN_SUSPEND_DELAY: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManagedWindow {
    Main,
    Bubble,
}

impl ManagedWindow {
    fn label(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Bubble => "bubble",
        }
    }

    fn suspend_delay(self) -> Duration {
        match self {
            Self::Main => MAIN_SUSPEND_DELAY,
            Self::Bubble => BUBBLE_SUSPEND_DELAY,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleMode {
    VisibleNormal,
    HiddenLow,
    Suspending,
    Suspended,
}

#[derive(Debug, Clone, Copy)]
struct WindowState {
    generation: u64,
    mode: LifecycleMode,
}

struct LifecycleInner {
    states: HashMap<ManagedWindow, WindowState>,
}

#[derive(Clone)]
pub struct WebViewLifecycle {
    inner: Arc<Mutex<LifecycleInner>>,
}

impl Default for WebViewLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl WebViewLifecycle {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(LifecycleInner {
                states: HashMap::from([
                    (
                        ManagedWindow::Main,
                        WindowState {
                            generation: 0,
                            mode: LifecycleMode::VisibleNormal,
                        },
                    ),
                    (
                        ManagedWindow::Bubble,
                        WindowState {
                            generation: 0,
                            mode: LifecycleMode::VisibleNormal,
                        },
                    ),
                ]),
            })),
        }
    }

    pub fn on_hidden(&self, app: &AppHandle, kind: ManagedWindow) {
        let (generation, should_apply_low) = {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            let state = inner.states.entry(kind).or_insert(WindowState {
                generation: 0,
                mode: LifecycleMode::VisibleNormal,
            });
            state.generation = state.generation.wrapping_add(1);
            let should_apply_low = matches!(
                state.mode,
                LifecycleMode::VisibleNormal | LifecycleMode::HiddenLow
            );
            if should_apply_low {
                state.mode = LifecycleMode::HiddenLow;
            }
            (state.generation, should_apply_low)
        };

        diagnostics::write(format_args!(
            "webview.hidden label={} generation={} low_applied={}",
            kind.label(),
            generation,
            should_apply_low
        ));

        if should_apply_low {
            if let Some(window) = app.get_webview_window(kind.label()) {
                let _ = window.with_webview(move |webview| {
                    if let Err(error) = set_webview_memory_level(&webview, MemoryLevel::Low) {
                        eprintln!(
                            "[webview] failed to set Low memory level for {}: {error}",
                            kind.label()
                        );
                        diagnostics::write(format_args!(
                            "webview.low.failed label={} error={error}",
                            kind.label()
                        ));
                    } else {
                        diagnostics::write(format_args!(
                            "webview.low.applied label={}",
                            kind.label()
                        ));
                    }
                });
            }
        }

        let lifecycle = self.clone();
        let app_handle = app.clone();
        let delay = kind.suspend_delay();
        if let Err(error) = thread::Builder::new()
            .name(format!("webview-suspend-{}", kind.label()))
            .spawn(move || {
                thread::sleep(delay);
                lifecycle.suspend_if_still_hidden(app_handle, kind, generation);
            })
        {
            eprintln!("[webview] failed to spawn suspend timer: {error}");
            diagnostics::write(format_args!(
                "webview.suspend_timer.spawn_failed label={} error={error}",
                kind.label()
            ));
        }
    }

    pub fn resume_before_show(&self, window: &WebviewWindow) {
        let kind = window_kind(window.label());
        let was_hidden = {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            let state = inner.states.entry(kind).or_insert(WindowState {
                generation: 0,
                mode: LifecycleMode::VisibleNormal,
            });
            state.generation = state.generation.wrapping_add(1);
            let was_hidden = state.mode != LifecycleMode::VisibleNormal;
            state.mode = LifecycleMode::VisibleNormal;
            was_hidden
        };

        diagnostics::write(format_args!(
            "webview.resume_before_show label={} was_hidden={}",
            kind.label(),
            was_hidden
        ));

        let _ = window.with_webview(move |webview| {
            let controller = webview.controller();
            let core = unsafe { controller.CoreWebView2() };
            match core {
                Ok(core) => match core.cast::<ICoreWebView2_3>() {
                    Ok(webview3) => {
                        if let Err(error) = unsafe { webview3.Resume() } {
                            diagnostics::write(format_args!(
                                "webview.resume_skipped label={} result={error}",
                                kind.label()
                            ));
                        }
                        if let Err(error) = unsafe { controller.SetIsVisible(true) } {
                            diagnostics::write(format_args!(
                                "webview.set_visible_true.failed label={} error={error}",
                                kind.label()
                            ));
                        }
                    }
                    Err(error) => {
                        eprintln!("[webview] ICoreWebView2_3 unavailable: {error}");
                    }
                },
                Err(error) => {
                    eprintln!("[webview] CoreWebView2 unavailable: {error}");
                }
            }
        });
    }

    pub fn restore_normal_after_show(&self, window: &WebviewWindow) {
        let kind = window_kind(window.label());
        let _ = window.with_webview(move |webview| {
            if let Err(error) = set_webview_memory_level(&webview, MemoryLevel::Normal) {
                eprintln!(
                    "[webview] failed to restore Normal memory level for {}: {error}",
                    kind.label()
                );
            }
        });
        diagnostics::write(format_args!(
            "webview.normal_after_show label={}",
            kind.label()
        ));
    }

    fn suspend_if_still_hidden(
        &self,
        app: AppHandle,
        kind: ManagedWindow,
        generation: u64,
    ) {
        diagnostics::write(format_args!(
            "webview.suspend_timer.fired label={} generation={}",
            kind.label(),
            generation
        ));
        let lifecycle = self.clone();
        let app_for_main = app.clone();
        let _ = app.run_on_main_thread(move || {
            diagnostics::write(format_args!(
                "webview.suspend_timer.on_main label={} generation={}",
                kind.label(),
                generation
            ));
            let still_hidden = {
                let Ok(mut inner) = lifecycle.inner.lock() else {
                    return;
                };
                let Some(state) = inner.states.get_mut(&kind) else {
                    return;
                };
                if state.generation != generation
                    || !matches!(state.mode, LifecycleMode::HiddenLow)
                {
                    return;
                }
                state.mode = LifecycleMode::Suspending;
                true
            };

            if !still_hidden {
                diagnostics::write(format_args!(
                    "webview.suspend_timer.cancelled label={} generation={}",
                    kind.label(),
                    generation
                ));
                return;
            }

            let Some(window) = app_for_main.get_webview_window(kind.label()) else {
                return;
            };
            let lifecycle_for_callback = lifecycle.clone();
            diagnostics::write(format_args!(
                "webview.suspend_timer.requesting_webview label={} generation={}",
                kind.label(),
                generation
            ));
            if let Err(error) = window.with_webview(move |webview| {
                diagnostics::write(format_args!(
                    "webview.suspend_timer.in_webview label={} generation={}",
                    kind.label(),
                    generation
                ));
                // Never suspend while Low is active: restore Normal first.
                if let Err(error) = set_webview_memory_level(&webview, MemoryLevel::Normal) {
                    eprintln!(
                        "[webview] failed to restore Normal before TrySuspend for {}: {error}",
                        kind.label()
                    );
                    lifecycle_for_callback.cancel_suspending(kind, generation);
                    return;
                }
                diagnostics::write(format_args!(
                    "webview.suspend_timer.normal_restored label={} generation={}",
                    kind.label(),
                    generation
                ));

                let controller = webview.controller();
                if let Err(error) = unsafe { controller.SetIsVisible(false) } {
                    eprintln!(
                        "[webview] failed to mark {} WebView2 controller hidden before TrySuspend: {error}",
                        kind.label()
                    );
                    diagnostics::write(format_args!(
                        "webview.try_suspend.controller_hidden_failed label={} error={error}",
                        kind.label()
                    ));
                    lifecycle_for_callback.cancel_suspending(kind, generation);
                    return;
                }
                let core = match unsafe { controller.CoreWebView2() } {
                    Ok(core) => core,
                    Err(error) => {
                        eprintln!("[webview] CoreWebView2 unavailable: {error}");
                        diagnostics::write(format_args!(
                            "webview.suspend.core_unavailable label={} error={error}",
                            kind.label()
                        ));
                        lifecycle_for_callback.cancel_suspending(kind, generation);
                        return;
                    }
                };
                let webview3 = match core.cast::<ICoreWebView2_3>() {
                    Ok(webview3) => webview3,
                    Err(error) => {
                        eprintln!("[webview] ICoreWebView2_3 unavailable: {error}");
                        diagnostics::write(format_args!(
                            "webview.suspend.interface_unavailable label={} error={error}",
                            kind.label()
                        ));
                        lifecycle_for_callback.cancel_suspending(kind, generation);
                        return;
                    }
                };

                let callback_lifecycle = lifecycle_for_callback.clone();
                let resume_webview = webview3.clone();
                let handler = TrySuspendCompletedHandler::create(Box::new(
                    move |result, suspended| {
                        match result {
                            Ok(()) => {
                                diagnostics::write(format_args!(
                                    "webview.try_suspend_completed label={} suspended={}",
                                    kind.label(),
                                    suspended
                                ));
                                let needs_resume = callback_lifecycle.finish_suspend(
                                    kind,
                                    generation,
                                    suspended,
                                );
                                if needs_resume {
                                    if let Err(error) = unsafe { resume_webview.Resume() } {
                                        eprintln!(
                                            "[webview] failed to recover from a stale suspension for {}: {error}",
                                            kind.label()
                                        );
                                    } else {
                                        diagnostics::write(format_args!(
                                            "webview.stale_suspend_resumed label={}",
                                            kind.label()
                                        ));
                                    }
                                }
                            }
                            Err(error) => {
                                eprintln!(
                                    "[webview] TrySuspend failed for {}: {error}",
                                    kind.label()
                                );
                                callback_lifecycle.cancel_suspending(kind, generation);
                            }
                        }
                        Ok(())
                    },
                ));

                if let Err(error) = unsafe { webview3.TrySuspend(&handler) } {
                    eprintln!(
                        "[webview] failed to start TrySuspend for {}: {error}",
                        kind.label()
                    );
                    lifecycle_for_callback.cancel_suspending(kind, generation);
                    diagnostics::write(format_args!(
                        "webview.try_suspend.failed label={} error={error}",
                        kind.label()
                    ));
                } else {
                    diagnostics::write(format_args!(
                        "webview.try_suspend.requested label={} generation={}",
                        kind.label(),
                        generation
                    ));
                }
            }) {
                diagnostics::write(format_args!(
                    "webview.suspend.dispatch_failed label={} error={error}",
                    kind.label()
                ));
            }
        });
    }

    fn finish_suspend(&self, kind: ManagedWindow, generation: u64, suspended: bool) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        let Some(state) = inner.states.get_mut(&kind) else {
            return false;
        };

        if state.generation != generation
            || !matches!(state.mode, LifecycleMode::Suspending)
        {
            return suspended;
        }

        state.mode = if suspended {
            LifecycleMode::Suspended
        } else {
            LifecycleMode::HiddenLow
        };
        false
    }

    fn cancel_suspending(&self, kind: ManagedWindow, generation: u64) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if let Some(state) = inner.states.get_mut(&kind) {
            if state.generation == generation
                && matches!(state.mode, LifecycleMode::Suspending)
            {
                state.mode = LifecycleMode::HiddenLow;
            }
        }
    }
}

#[derive(Clone, Copy)]
enum MemoryLevel {
    Normal,
    Low,
}

fn set_webview_memory_level(
    webview: &tauri::webview::PlatformWebview,
    level: MemoryLevel,
) -> Result<(), String> {
    let core = unsafe { webview.controller().CoreWebView2() }
        .map_err(|error| format!("CoreWebView2 failed: {error}"))?;
    let webview19 = core
        .cast::<ICoreWebView2_19>()
        .map_err(|error| format!("ICoreWebView2_19 unavailable: {error}"))?;
    let target = match level {
        MemoryLevel::Normal => COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
        MemoryLevel::Low => COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
    };

    unsafe { webview19.SetMemoryUsageTargetLevel(target) }
        .map_err(|error| format!("SetMemoryUsageTargetLevel failed: {error}"))
}

fn window_kind(label: &str) -> ManagedWindow {
    if label == "main" {
        ManagedWindow::Main
    } else {
        ManagedWindow::Bubble
    }
}
