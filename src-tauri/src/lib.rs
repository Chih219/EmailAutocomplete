mod adoption_writer;
mod bubble_state;
mod bubble_window;
mod context_reader;
mod diagnostics;
mod keyboard_hook;
mod platform_info;
mod settings;
pub mod suffix_ranker;
mod webview_lifecycle;

use std::sync::Arc;

use serde::Deserialize;
use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Listener, Manager, RunEvent, WebviewWindowBuilder,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

use adoption_writer::AdoptionWriter;
use bubble_state::{BubbleState, TabKeyAction};
use context_reader::{ContextReader, EmailContext};
use keyboard_hook::HookController;
use settings::{AppSettings, BubblePositionMode, SettingsStore};
use webview_lifecycle::{ManagedWindow, WebViewLifecycle};

const CANDIDATE_SELECTED_EVENT: &str = "candidate-selected";
const CANDIDATE_CLICKED_EVENT: &str = "candidate-clicked";
const MAIN_WINDOW_SHOWN_EVENT: &str = "main-window-shown";
const TRAY_ID: &str = "email-autocomplete-tray";
const MENU_SETTINGS: &str = "tray-settings";
const MENU_AUTOSTART: &str = "tray-autostart";
const MENU_QUIT: &str = "tray-quit";

#[derive(Deserialize)]
struct CandidateSelectedPayload {
    index: usize,
    suffix: String,
}

#[tauri::command]
fn set_hook_enabled(
    enabled: bool,
    controller: tauri::State<'_, HookController>,
) -> Result<(), String> {
    controller.set_enabled(enabled)
}

#[tauri::command]
fn read_context(
    reader: tauri::State<'_, ContextReader>,
) -> Result<Option<EmailContext>, String> {
    reader.read_now()
}

#[tauri::command]
fn set_diagnostics_enabled(enabled: bool) {
    diagnostics::set_enabled(enabled);
    diagnostics::write(format_args!("diagnostics.toggled enabled={enabled}"));
}

#[tauri::command]
fn diagnostics_enabled() -> bool {
    diagnostics::enabled()
}

#[tauri::command]
fn get_settings(store: tauri::State<'_, SettingsStore>) -> AppSettings {
    store.get()
}

fn reschedule_active_auto_close(app: &AppHandle, settings: &SettingsStore) {
    let Some(bubble_state) = app.try_state::<BubbleState>() else {
        return;
    };
    let Some(lifecycle) = app.try_state::<WebViewLifecycle>() else {
        return;
    };
    bubble_window::schedule_auto_close_for_active(
        app,
        bubble_state.inner(),
        lifecycle.inner(),
        settings,
    );
}

#[tauri::command]
fn update_settings(
    app: AppHandle,
    settings: AppSettings,
    store: tauri::State<'_, SettingsStore>,
) -> Result<AppSettings, String> {
    let updated = store.set(settings)?;
    reschedule_active_auto_close(&app, &store);
    diagnostics::write(format_args!(
        "settings.updated position={:?} auto_close_seconds={}",
        updated.bubble_position, updated.bubble_auto_close_seconds
    ));
    Ok(updated)
}

#[tauri::command]
fn set_bubble_position_mode(
    mode: BubblePositionMode,
    store: tauri::State<'_, SettingsStore>,
) -> Result<AppSettings, String> {
    let updated = store.set_bubble_position(mode)?;
    diagnostics::write(format_args!(
        "settings.bubble_position mode={:?}",
        updated.bubble_position
    ));
    Ok(updated)
}

#[tauri::command]
fn set_bubble_auto_close_seconds(
    app: AppHandle,
    seconds: u32,
    store: tauri::State<'_, SettingsStore>,
) -> Result<AppSettings, String> {
    let updated = store.set_bubble_auto_close_seconds(seconds)?;
    reschedule_active_auto_close(&app, &store);
    diagnostics::write(format_args!(
        "settings.auto_close_seconds value={}",
        updated.bubble_auto_close_seconds
    ));
    Ok(updated)
}

fn app_window_icon() -> Result<tauri::image::Image<'static>, String> {
    tauri::image::Image::from_bytes(include_bytes!("../icons/128x128.png"))
        .map_err(|error| format!("failed to decode application icon: {error}"))
}

fn apply_window_icon(window: &tauri::WebviewWindow) -> Result<(), String> {
    window
        .set_icon(app_window_icon()?)
        .map_err(|error| format!("failed to set window icon: {error}"))
}

fn refresh_autostart_check(app: &AppHandle, item: &CheckMenuItem<tauri::Wry>) {
    match app.autolaunch().is_enabled() {
        Ok(enabled) => {
            if let Err(error) = item.set_checked(enabled) {
                eprintln!("[tray] failed to update autostart check state: {error}");
            }
        }
        Err(error) => {
            eprintln!("[tray] failed to query autostart state: {error}");
        }
    }
}

fn ensure_main_window(app: &AppHandle) -> Result<tauri::WebviewWindow, String> {
    if let Some(window) = app.get_webview_window("main") {
        return Ok(window);
    }

    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == "main")
        .cloned()
        .ok_or_else(|| "main window configuration was not found".to_string())?;

    WebviewWindowBuilder::from_config(app, &config)
        .map_err(|error| format!("failed to rebuild main window builder: {error}"))?
        .build()
        .map_err(|error| format!("failed to recreate main window: {error}"))
}

fn show_main_settings(app: &AppHandle, lifecycle: &WebViewLifecycle) -> Result<(), String> {
    let window = ensure_main_window(app)?;
    apply_window_icon(&window)?;

    // Suspended windows must be resumed before show; Low -> Normal is restored
    // after the window becomes visible.
    lifecycle.resume_before_show(&window);
    window
        .show()
        .map_err(|error| format!("failed to show main window: {error}"))?;
    window
        .set_focus()
        .map_err(|error| format!("failed to focus main window: {error}"))?;
    lifecycle.restore_normal_after_show(&window);
    app.emit_to("main", MAIN_WINDOW_SHOWN_EVENT, ())
        .map_err(|error| format!("failed to emit main-window-shown: {error}"))?;
    diagnostics::write(format_args!("settings.window.shown"));
    Ok(())
}

fn setup_tray(
    app: &tauri::App,
    lifecycle: WebViewLifecycle,
) -> Result<(), Box<dyn std::error::Error>> {
    let initial_autostart = app.autolaunch().is_enabled().unwrap_or(false);

    let settings_item = MenuItem::with_id(app, MENU_SETTINGS, "设置", true, None::<&str>)?;
    let autostart_item = CheckMenuItem::with_id(
        app,
        MENU_AUTOSTART,
        "开机自启",
        true,
        initial_autostart,
        None::<&str>,
    )?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, MENU_QUIT, "退出", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &settings_item,
            &autostart_item,
            &separator,
            &quit_item,
        ],
    )?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/32x32.png"))?;

    let tray_autostart_item = autostart_item.clone();
    let tray_app = app.handle().clone();
    let tray_lifecycle = lifecycle;
    let menu_autostart_item = autostart_item;

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip("EmailAutocomplete")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .show_menu_on_right_click(false)
        .on_tray_icon_event(move |tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Right,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                refresh_autostart_check(&tray_app, &tray_autostart_item);
                if let Err(error) = tray.show_menu() {
                    eprintln!("[tray] failed to show menu: {error}");
                }
            }
        })
        .on_menu_event(move |app, event| match event.id().as_ref() {
            MENU_SETTINGS => {
                if let Err(error) = show_main_settings(app, &tray_lifecycle) {
                    eprintln!("[tray] failed to show settings window: {error}");
                    diagnostics::write(format_args!(
                        "settings.window.show_failed error={error}"
                    ));
                }
            }
            MENU_AUTOSTART => {
                let currently_enabled = app.autolaunch().is_enabled().unwrap_or(false);
                let result = if currently_enabled {
                    app.autolaunch().disable()
                } else {
                    app.autolaunch().enable()
                };
                if let Err(error) = result {
                    eprintln!("[tray] failed to change autostart state: {error}");
                }
                refresh_autostart_check(app, &menu_autostart_item);
            }
            MENU_QUIT => {
                shutdown_hook(app);
                app.exit(0);
            }
            _ => {}
        })
        .build(app)?;

    Ok(())
}

fn shutdown_hook(app: &AppHandle) {
    if let Some(controller) = app.try_state::<HookController>() {
        if let Err(error) = controller.shutdown() {
            eprintln!("[hook] failed to shut down cleanly: {error}");
        }
    }
}

pub fn run() {
    diagnostics::init();
    let launched_by_autostart = std::env::args_os()
        .any(|argument| argument.to_string_lossy() == "--autostart");

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                    let app_handle = window.app_handle();
                    if let Some(lifecycle) = app_handle.try_state::<WebViewLifecycle>() {
                        lifecycle.on_hidden(&app_handle, ManagedWindow::Main);
                    }
                }
            }
        })
        .setup(move |app| {
            diagnostics::write(format_args!(
                "app.start version={} autostart={} log_path={:?}",
                env!("CARGO_PKG_VERSION"),
                launched_by_autostart,
                diagnostics::log_path()
            ));

            let elevated_wechat = platform_info::elevated_wechat_processes();
            if !elevated_wechat.is_empty()
                && platform_info::current_process_is_elevated() == Some(false)
            {
                diagnostics::write(format_args!(
                    "WECHAT_UIPI_WARNING: elevated Weixin process detected={:?}; run EmailAutocomplete as administrator if the hook does not fire",
                    elevated_wechat
                ));
            }

            let lifecycle = WebViewLifecycle::new();
            app.manage(lifecycle.clone());
            let settings = SettingsStore::load(app.handle());
            app.manage(settings.clone());

            for label in ["main", "bubble"] {
                if let Some(window) = app.get_webview_window(label) {
                    apply_window_icon(&window).map_err(std::io::Error::other)?;
                }
            }

            if launched_by_autostart {
                if let Some(main) = app.get_webview_window("main") {
                    let _ = main.hide();
                }
                if let Some(bubble) = app.get_webview_window("bubble") {
                    let _ = bubble.hide();
                }
            }

            // Both windows start hidden, so immediately enter Low memory mode
            // and schedule delayed suspension (main 120s, bubble 30s).
            lifecycle.on_hidden(app.handle(), ManagedWindow::Main);
            lifecycle.on_hidden(app.handle(), ManagedWindow::Bubble);

            setup_tray(app, lifecycle.clone())?;

            let bubble_state = BubbleState::new();
            let selection_state = bubble_state.clone();
            let selection_app = app.handle().clone();
            let selection_lifecycle = lifecycle.clone();
            let selection_settings = settings.clone();
            app.listen(CANDIDATE_SELECTED_EVENT, move |event| {
                match serde_json::from_str::<CandidateSelectedPayload>(event.payload()) {
                    Ok(payload) => {
                        let updated =
                            selection_state.update_selected(payload.index, &payload.suffix);
                        diagnostics::write(format_args!(
                            "candidate.selected index={} suffix={}",
                            payload.index, payload.suffix
                        ));
                        if updated {
                            bubble_window::schedule_auto_close_for_active(
                                &selection_app,
                                &selection_state,
                                &selection_lifecycle,
                                &selection_settings,
                            );
                        }
                    }
                    Err(error) => {
                        eprintln!("[selection] invalid candidate-selected payload: {error}");
                    }
                }
            });

            let context_reader = ContextReader::start(
                app.handle().clone(),
                bubble_state.clone(),
                lifecycle.clone(),
                settings.clone(),
            )
            .map_err(std::io::Error::other)?;
            let adoption_writer =
                AdoptionWriter::start(app.handle().clone(), bubble_state.clone(), lifecycle.clone())
                    .map_err(std::io::Error::other)?;

            let click_state = bubble_state.clone();
            let click_writer = adoption_writer.clone();
            let click_app = app.handle().clone();
            let click_lifecycle = lifecycle.clone();
            let click_settings = settings.clone();
            app.listen(CANDIDATE_CLICKED_EVENT, move |event| {
                match serde_json::from_str::<CandidateSelectedPayload>(event.payload()) {
                    Ok(payload) => {
                        if let Some(request) =
                            click_state.on_candidate_clicked(payload.index, &payload.suffix)
                        {
                            bubble_window::cancel_auto_close();
                            let session_id = request.session_id;
                            if let Err(error) = click_writer.submit(request) {
                                click_state.abort_tab_handling(session_id);
                                bubble_window::schedule_auto_close_for_active(
                                    &click_app,
                                    &click_state,
                                    &click_lifecycle,
                                    &click_settings,
                                );
                                diagnostics::write(format_args!(
                                    "candidate.click.submit_failed error={error}"
                                ));
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("[selection] invalid candidate-clicked payload: {error}");
                    }
                }
            });

            let hook_bubble_state = bubble_state.clone();
            let hook_adoption_writer = adoption_writer.clone();
            let hook_app = app.handle().clone();
            let hook_lifecycle = lifecycle.clone();
            let hook_settings = settings.clone();
            let on_tab_key_down = Arc::new(move || match hook_bubble_state.on_tab_key_down() {
                TabKeyAction::PassThrough => false,
                TabKeyAction::InterceptOnly => true,
                TabKeyAction::StartAdoption(request) => {
                    bubble_window::cancel_auto_close();
                    let session_id = request.session_id;
                    if let Err(error) = hook_adoption_writer.submit(request) {
                        hook_bubble_state.abort_tab_handling(session_id);
                        bubble_window::schedule_auto_close_for_active(
                            &hook_app,
                            &hook_bubble_state,
                            &hook_lifecycle,
                            &hook_settings,
                        );
                        eprintln!("[selection] failed to submit adoption request: {error}");
                    }
                    true
                }
            });

            let controller = keyboard_hook::start(
                context_reader.raw_key_sink(),
                context_reader.raw_mouse_sink(),
                context_reader.foreground_sink(),
                on_tab_key_down,
            )
            .map_err(std::io::Error::other)?;

            app.manage(bubble_state);
            app.manage(context_reader);
            app.manage(adoption_writer);
            app.manage(controller);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            set_hook_enabled,
            read_context,
            set_diagnostics_enabled,
            diagnostics_enabled,
            get_settings,
            update_settings,
            set_bubble_position_mode,
            set_bubble_auto_close_seconds
        ])
        .build(tauri::generate_context!())
        .expect("error while building EmailAutocomplete");

    app.run(|app_handle, event| {
        if matches!(event, RunEvent::Exit) {
            shutdown_hook(app_handle);
        }
    });
}
