//! Pairly for Windows: the tray app. The window shows paired devices and what you can do with
//! them; closing it keeps Pairly running in the tray (Quit from the tray stops it).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod commands;
mod hosts;
mod locked;
mod phone;
mod platform;
mod screen;
mod settings;
mod update;

use std::sync::Arc;

use backend::Backend;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, DragDropEvent, Emitter, Manager, State, WindowEvent};
use tauri_plugin_autostart::ManagerExt;

type Backends<'a> = State<'a, Arc<Backend>>;
type Answer<T = ()> = Result<T, String>;

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Bring the window up (it starts hidden when launched at login).
pub fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

#[tauri::command]
fn refresh(backend: Backends<'_>) {
    backend.emit();
}

#[tauri::command]
async fn pair(backend: Backends<'_>, id: String) -> Answer {
    backend.pair(&id).await.map_err(text)
}

#[tauri::command]
fn confirm_pair(backend: Backends<'_>, id: String, accept: bool) -> Answer {
    backend.confirm_pair(&id, accept).map_err(text)
}

#[tauri::command]
fn start_qr(backend: Backends<'_>) -> Answer {
    backend.start_qr().map_err(text)
}

#[tauri::command]
fn cancel_qr(backend: Backends<'_>) {
    backend.cancel_qr();
}

#[tauri::command]
fn unpair(backend: Backends<'_>, id: String) -> Answer {
    backend.unpair(&id).map_err(text)
}

#[tauri::command]
async fn set_paused(backend: Backends<'_>, id: String, paused: bool) -> Answer {
    backend.set_paused(&id, paused).await.map_err(text)
}

#[tauri::command]
fn ping(backend: Backends<'_>, id: String) -> Answer {
    backend.ping(&id).map_err(text)
}

#[tauri::command]
fn ring(backend: Backends<'_>, id: String, on: bool) -> Answer {
    backend.ring(&id, on).map_err(text)
}

#[tauri::command]
fn send_clipboard(backend: Backends<'_>, id: String) -> Answer {
    backend.send_clipboard(&id).map_err(text)
}

#[tauri::command]
fn send_text(backend: Backends<'_>, id: String, text: String) -> Answer {
    backend.send_text(&id, &text).map_err(self::text)
}

#[tauri::command]
fn send_files(backend: Backends<'_>, id: String, paths: Vec<String>) -> Answer<usize> {
    backend.send_files(&id, &paths).map_err(text)
}

#[tauri::command]
fn cancel_transfer(backend: Backends<'_>, id: u64) -> Answer {
    backend.cancel_transfer(id).map_err(text)
}

#[tauri::command]
async fn phone_power(backend: Backends<'_>, id: String, action: String) -> Answer {
    backend.phone_power(&id, &action).await.map_err(text)
}

#[tauri::command]
fn open_downloads(backend: Backends<'_>) {
    backend.open_downloads();
}

#[tauri::command]
async fn set_enabled(backend: Backends<'_>, on: bool) -> Answer {
    backend.inner().set_enabled(on).await.map_err(text)
}

#[tauri::command]
async fn rename(backend: Backends<'_>, name: String) -> Answer {
    backend.inner().rename(&name).await.map_err(text)
}

#[tauri::command]
fn set_theme(backend: Backends<'_>, theme: String) {
    backend.change_settings(|s| s.theme = theme);
    backend.emit();
}

#[tauri::command]
async fn set_option(backend: Backends<'_>, key: String, on: bool) -> Answer {
    let restart = matches!(key.as_str(), "bluetooth" | "relay_padding");
    backend.change_settings(|s| match key.as_str() {
        "auto_update" => s.auto_update = on,
        "clipboard_auto" => s.clipboard_auto = on,
        "sidebar" => s.sidebar = on,
        "bluetooth" => s.bluetooth = on,
        "relay_padding" => s.relay_padding = on,
        "show_notifications" => s.show_notifications = on,
        "dismiss_on_phone" => s.dismiss_on_phone = on,
        "send_notifications" => s.send_notifications = on,
        "pause_media_for_calls" => s.pause_media_for_calls = on,
        "power_from_phone" => s.power_from_phone = on,
        "share_screen" => s.share_screen = on,
        "stay_awake" => s.stay_awake = on,
        "open_links" => s.open_links = on,
        "share_files" => s.share_files = on,
        "share_changes" => s.share_changes = on,
        _ => {}
    });
    if key == "stay_awake" {
        backend.keep_reachable();
    }
    if restart && backend.settings().enabled {
        backend.inner().restart().await.map_err(text)?;
    }
    backend.emit();
    Ok(())
}

/// Using this PC while it's locked: Windows asks for an administrator.
#[tauri::command]
async fn set_lock_access(backend: Backends<'_>, on: bool) -> Answer {
    let result = tokio::task::spawn_blocking(move || locked::ask(on)).await;
    backend.emit();
    result.map_err(text)?
}

/// The folder paired devices may browse.
#[tauri::command]
fn set_share_folder(backend: Backends<'_>, folder: String) -> Answer {
    if !std::path::Path::new(&folder).is_dir() {
        return Err(format!("{folder} isn't a folder"));
    }
    backend.change_settings(|s| s.share_folder = Some(folder));
    backend.emit();
    Ok(())
}

#[tauri::command]
async fn set_relay(backend: Backends<'_>, address: String) -> Answer {
    backend.inner().set_relay(&address).await.map_err(text)
}

// ----- texts, contacts and calls -------------------------------------------------------------

#[tauri::command]
async fn conversations(
    backend: Backends<'_>,
    id: String,
) -> Answer<Vec<pairly_plugins::sms::Conversation>> {
    backend.conversations(&id).await.map_err(text)
}

#[tauri::command]
async fn messages(
    backend: Backends<'_>,
    id: String,
    thread: i64,
    before: i64,
) -> Answer<Vec<pairly_plugins::sms::Message>> {
    backend.messages(&id, thread, before).await.map_err(text)
}

#[tauri::command]
fn send_sms(
    backend: Backends<'_>,
    id: String,
    addresses: Vec<String>,
    body: String,
    files: Vec<String>,
) -> Answer {
    backend
        .send_sms(&id, addresses, &body, &files)
        .map_err(text)
}

#[tauri::command]
async fn sms_attachment(
    backend: Backends<'_>,
    id: String,
    part: i64,
    name: String,
    mime: String,
) -> Answer<phone::AttachmentView> {
    backend
        .sms_attachment(&id, part, &name, &mime)
        .await
        .map_err(text)
}

#[tauri::command]
async fn contacts(
    backend: Backends<'_>,
    id: String,
) -> Answer<Vec<pairly_plugins::contacts::Contact>> {
    backend.contacts(&id).await.map_err(text)
}

#[tauri::command]
fn dial(backend: Backends<'_>, id: String, number: String) -> Answer {
    backend.dial(&id, &number).map_err(text)
}

#[tauri::command]
fn call_action(backend: Backends<'_>, id: String, action: String) -> Answer {
    backend.call_action(&id, &action).map_err(text)
}

// ----- the phone's files ---------------------------------------------------------------------

#[tauri::command]
async fn files_list(
    backend: Backends<'_>,
    id: String,
    path: String,
) -> Answer<Vec<pairly_plugins::files::Entry>> {
    backend.files_list(&id, &path).await.map_err(text)
}

#[tauri::command]
async fn files_download(
    backend: Backends<'_>,
    id: String,
    path: String,
    size: u64,
) -> Answer<String> {
    backend.files_download(&id, &path, size).await.map_err(text)
}

#[tauri::command]
async fn files_upload(
    backend: Backends<'_>,
    id: String,
    paths: Vec<String>,
    dir: String,
) -> Answer<usize> {
    backend.files_upload(&id, &paths, &dir).await.map_err(text)
}

#[tauri::command]
async fn files_op(
    backend: Backends<'_>,
    id: String,
    op: String,
    path: String,
    to: String,
) -> Answer {
    backend.files_op(&id, &op, &path, &to).await.map_err(text)
}

#[tauri::command]
fn open_path(path: String, folder: bool) {
    if folder {
        platform::show_in_folder(std::path::Path::new(&path));
    } else {
        platform::open(&path);
    }
}

// ----- media ---------------------------------------------------------------------------------

#[tauri::command]
fn media_control(
    backend: Backends<'_>,
    id: String,
    player: String,
    action: String,
    value: i64,
) -> Answer {
    backend
        .media_control(&id, &player, &action, value)
        .map_err(text)
}

#[tauri::command]
fn artwork(backend: Backends<'_>, id: String, key: String) -> Option<String> {
    backend.artwork(&id, &key)
}

// ----- commands phones may run here ----------------------------------------------------------

#[tauri::command]
fn list_commands(backend: Backends<'_>) -> Vec<commands::Command> {
    backend.commands.list()
}

#[tauri::command]
fn add_command(backend: Backends<'_>, name: String, command: String) -> Answer<String> {
    backend.commands.add(&name, &command).map_err(text)
}

#[tauri::command]
fn remove_command(backend: Backends<'_>, id: String) -> Answer {
    backend.commands.remove(&id).map(|_| ()).map_err(text)
}

// ----- this PC's notifications ---------------------------------------------------------------

#[derive(serde::Serialize)]
struct NotificationApps {
    status: String,
    apps: Vec<(String, bool)>,
}

#[tauri::command]
fn notification_apps(backend: Backends<'_>) -> NotificationApps {
    NotificationApps {
        status: platform::listener::status(),
        apps: backend.notification_apps(),
    }
}

#[tauri::command]
fn set_app_muted(backend: Backends<'_>, app: String, muted: bool) {
    backend.change_settings(|s| {
        s.muted_apps.retain(|a| a != &app);
        if muted {
            s.muted_apps.push(app);
        }
    });
}

// ----- screens -------------------------------------------------------------------------------

// Async: a window made from the main thread (where plain commands run) deadlocks on Windows.
#[tauri::command]
async fn screen_open(backend: Backends<'_>, id: String) -> Answer {
    let peer = backend::parse(&id).map_err(text)?;
    let name = backend.device_name(peer);
    let pc = backend.is_pc(peer);
    backend.screens.open_viewer(peer, &name, pc).map_err(text)
}

/// The viewer window asks for the screen (when it opens, and with Try Again).
#[tauri::command]
async fn screen_watch(
    backend: Backends<'_>,
    id: String,
    channel: tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>,
) -> Answer {
    let peer = backend::parse(&id).map_err(text)?;
    if !backend.is_pc(peer) {
        // A phone plugged in with USB debugging gets the screen helper first: it shares without
        // its prompt and takes touches as they happen.
        pairly_plugins::screen_helper::start_helpers(screen::Screens::adb_command).await;
    }
    backend.screens.watch(peer, channel).map_err(text)
}

/// Another resolution was picked in a viewer (none: automatic).
#[tauri::command]
fn screen_resolution(backend: Backends<'_>, id: String, resolution: Option<u16>) -> Answer {
    let peer = backend::parse(&id).map_err(text)?;
    backend
        .screens
        .choose_resolution(peer, resolution)
        .map_err(text)
}

/// Control mode in a viewer: Windows' own shortcuts (the Windows key, Alt+Tab…) go to that
/// PC while the viewer is in front.
#[tauri::command]
async fn screen_control(
    app: tauri::AppHandle,
    backend: Backends<'_>,
    id: String,
    on: bool,
) -> Answer {
    use tauri::Manager;
    let peer = backend::parse(&id).map_err(text)?;
    if !on {
        platform::keyhook::control(None);
        return Ok(());
    }
    let window = app
        .get_webview_window(&screen::label(peer))
        .ok_or("the viewer is closed")?;
    #[cfg(windows)]
    let handle = window.hwnd().map_err(text)?.0 as isize;
    #[cfg(not(windows))]
    let handle = {
        let _ = window;
        0
    };
    let screens = backend.screens.clone();
    platform::keyhook::control(Some((
        handle,
        Box::new(move |input| {
            let _ = screens.viewer_input(peer, input);
        }),
    )));
    Ok(())
}

#[tauri::command]
fn screen_input(
    backend: Backends<'_>,
    id: String,
    input: pairly_plugins::screen::ScreenInput,
) -> Answer {
    let peer = backend::parse(&id).map_err(text)?;
    backend.screens.viewer_input(peer, input).map_err(text)
}

#[tauri::command]
fn stop_cast(backend: Backends<'_>, id: String) -> Answer {
    let peer = backend::parse(&id).map_err(text)?;
    backend.screens.stop_cast(peer, Some("stopped on the PC"));
    Ok(())
}

#[tauri::command]
fn autostart(app: AppHandle, on: Option<bool>) -> Answer<bool> {
    let launcher = app.autolaunch();
    match on {
        Some(true) => launcher.enable().map_err(text)?,
        Some(false) => launcher.disable().map_err(text)?,
        None => {}
    }
    launcher.is_enabled().map_err(text)
}

#[tauri::command]
async fn check_update(app: AppHandle, backend: Backends<'_>, install: bool) -> Answer {
    update::check(&app, backend.inner(), install).await;
    Ok(())
}

fn tray(app: &tauri::App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open Pairly", true, None::<&str>)?;
    let pair = MenuItem::with_id(app, "pair", "Pair a New Device", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Pairly", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[&open, &pair, &PredefinedMenuItem::separator(app)?, &quit],
    )?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    TrayIconBuilder::with_id("pairly")
        .icon(icon)
        .tooltip("Pairly")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "pair" => {
                show_main_window(app);
                let _ = app.emit("show-pairing", ());
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

fn main() {
    // The service for using this PC while it's locked, and what installs it.
    if let Some(code) = locked::special_start() {
        std::process::exit(code);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("PAIRLY_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let background = std::env::args().any(|a| a == "--background");
    // For development: a separate data folder runs a second, independent Pairly (no
    // single-instance lock, no start-with-Windows) beside the installed one.
    let dev_data = std::env::var_os("PAIRLY_DATA_DIR").map(std::path::PathBuf::from);
    let mut builder = tauri::Builder::default();
    if dev_data.is_none() {
        // A second launch (Start menu, notification click) shows the running one.
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app)
        }));
    }
    builder
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--background"]),
        ))
        .setup(move |app| {
            let (data, downloads) = match &dev_data {
                Some(dir) => (dir.clone(), dir.join("Downloads")),
                None => (
                    app.path().app_data_dir()?,
                    app.path().download_dir()?.join("Pairly"),
                ),
            };
            let backend = Backend::new(app.handle().clone(), data.clone(), downloads);
            app.manage(backend.clone());
            tray(app)?;
            // Start with Windows by default, once (the user can turn it off in Settings).
            let marker = data.join(".autostart-set");
            if dev_data.is_none() && !marker.exists() {
                let _ = app.autolaunch().enable();
                let _ = std::fs::create_dir_all(&data);
                let _ = std::fs::write(&marker, b"");
            }
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = backend.start().await {
                    tracing::error!(error = %e, "Pairly didn't start");
                    backend.notify("Pairly didn't start", &format!("{e:#}"));
                }
                update::run(handle, backend).await;
            });
            if !background {
                show_main_window(app.handle());
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            // A phone's screen window closed: the phone stops sharing.
            WindowEvent::Destroyed => {
                if let Some(peer) = window
                    .label()
                    .strip_prefix("screen-")
                    .and_then(|id| backend::parse(id).ok())
                    && let Some(backend) = window.app_handle().try_state::<Arc<Backend>>()
                {
                    backend.screens.viewer_closed(peer);
                }
            }
            // Closing the main window keeps Pairly in the tray.
            WindowEvent::CloseRequested { api, .. } if window.label() == "main" => {
                api.prevent_close();
                let _ = window.hide();
            }
            // Files dropped on the window go to the device on screen (the page decides).
            WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. })
                if window.label() == "main" =>
            {
                let paths: Vec<String> = paths
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let _ = window.emit("files-dropped", paths);
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            refresh,
            pair,
            confirm_pair,
            start_qr,
            cancel_qr,
            unpair,
            set_paused,
            ping,
            ring,
            send_clipboard,
            send_text,
            send_files,
            cancel_transfer,
            phone_power,
            open_downloads,
            set_enabled,
            rename,
            set_theme,
            set_option,
            set_lock_access,
            set_share_folder,
            autostart,
            check_update,
            set_relay,
            conversations,
            messages,
            send_sms,
            sms_attachment,
            contacts,
            dial,
            call_action,
            files_list,
            files_download,
            files_upload,
            files_op,
            open_path,
            media_control,
            artwork,
            list_commands,
            add_command,
            remove_command,
            notification_apps,
            set_app_muted,
            screen_open,
            screen_watch,
            screen_resolution,
            screen_input,
            screen_control,
            stop_cast,
        ])
        .run(tauri::generate_context!())
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "Pairly failed");
            std::process::exit(1);
        });
}
