// Tauri command signatures are inherently wide (every editor parameter the
// frontend passes becomes an argument). The param-struct refactor is tracked
// as review finding F4; until then, don't fail the build on argument count.
#![allow(clippy::too_many_arguments)]

pub mod clipboard;
pub mod diag;
pub mod encoder_cascade;
pub mod export;
pub mod extract;
pub mod ffmpeg;
pub mod helpers;
pub mod library;
pub mod media_server;
pub mod probe;
pub mod project;
pub mod proxy;
pub mod replay;
pub mod state;
pub mod storage;

// Re-exports so `crate::diag`, `crate::ReplaySaveDir`, etc. keep resolving
// from `replay::*` and other call sites that reach in by the original path.
// (Tauri-command items are NOT re-exported — the macro entries below resolve
// each command from its new module path.)
pub use diag::{diag, epoch_to_ymd_for_filename, DiagLog, DiagVerbose};
pub use state::{HideOnClose, InitialPath, ReplaySaveDir};

use axum::routing::get;
use axum::Router;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Manager};
use tokio::sync::Mutex as AsyncMutex;

/// The save hotkey the OS currently has for us, and how the user wrote it.
static SAVE_HOTKEY: Mutex<Option<(tauri_plugin_global_shortcut::Shortcut, String)>> =
    Mutex::new(None);

/// (Re)register the global save-replay hotkey. `Ok(true)` if it changed.
///
/// `shortcut_str` is the Tauri `Shortcut::from_str` format ("Alt+F10",
/// "Ctrl+Shift+S", etc.). Safe to call repeatedly: the binding already in
/// place is left alone.
///
/// The new binding is registered before the old one is let go. The OS
/// refuses a combination another app holds, and the old order (unregister
/// everything, then register) turned that refusal into no save hotkey at
/// all, with nothing but a log line to say so.
fn register_save_hotkey(app: &AppHandle, shortcut_str: &str) -> Result<bool, String> {
    use std::str::FromStr;
    use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

    let parsed = Shortcut::from_str(shortcut_str)
        .map_err(|e| format!("\"{shortcut_str}\" isn't a usable hotkey ({e})"))?;

    let mut current = match SAVE_HOTKEY.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    if current.as_ref().is_some_and(|(sc, _)| *sc == parsed) {
        return Ok(false);
    }

    let app_handle = app.clone();
    let shortcut_label = shortcut_str.to_string();
    app.global_shortcut()
        .on_shortcut(parsed, move |_app, _sc, event| {
            if event.state() != ShortcutState::Pressed {
                return;
            }
            let handle = app_handle.clone();
            // Surface that the OS actually delivered the keypress so we
            // can tell "hotkey didn't register" apart from "hotkey fired
            // but save flow choked" when triaging silent-failure reports.
            diag(
                &handle,
                format!("[replay] save hotkey FIRED ({shortcut_label}) — invoking save"),
            );
            tauri::async_runtime::spawn(async move {
                // save_active emits replay://save-started / save-progress /
                // saved / save-error itself so the in-game overlay window
                // can drive its UI off the events. We just log the outcome
                // for post-mortem diagnostics.
                match replay::save_active(&handle).await {
                    Ok(result) => diag(
                        &handle,
                        format!(
                            "replay save OK — window=\"{}\" → {}",
                            result.window_title, result.path
                        ),
                    ),
                    Err(e) => diag(&handle, format!("replay save FAILED: {e}")),
                }
            });
        })
        .map_err(|e| {
            let kept = match current.as_ref() {
                Some((_, old)) => format!("{old} is still the save hotkey"),
                None => "there is no save hotkey right now".to_string(),
            };
            format!(
                "Couldn't use {shortcut_str} as the save hotkey — another app may hold it ({e}). {kept}."
            )
        })?;
    if let Some((old, _)) = current.take() {
        let _ = app.global_shortcut().unregister(old);
    }
    *current = Some((parsed, shortcut_str.to_string()));
    Ok(true)
}

/// Tauri command: rebind the save-replay global hotkey. An error is meant
/// for the user: it says which binding is in force.
#[tauri::command]
fn replay_set_save_hotkey(app: AppHandle, shortcut: String) -> Result<(), String> {
    match register_save_hotkey(&app, &shortcut) {
        Ok(true) => diag(&app, format!("[replay] save hotkey rebound to {shortcut}")),
        Ok(false) => {}
        Err(e) => {
            diag(&app, format!("[replay] save hotkey rebind FAILED: {e}"));
            return Err(e);
        }
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // MUST be the first plugin — when this fires, the secondary instance
        // exits before doing anything else (binding the media-server port,
        // building the coordinator, registering the save hotkey, creating
        // a tray icon). Without that ordering the second instance still
        // pays all the startup cost before being told it's a duplicate.
        //
        // The callback runs in the *existing* instance with the secondary
        // launch's argv. We surface a video path (if any) via
        // clippy://open-saved — the existing main-window listener routes
        // through loadFile — and bring the main window forward.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            use tauri::Emitter;
            // First arg is the secondary instance's exe path; skip it before
            // running the same heuristic the initial-launch path uses.
            let video = state::pick_video_path(argv.iter().skip(1));
            if let Some(ref path) = video {
                if let Some(slot) = app.try_state::<InitialPath>() {
                    if let Ok(mut g) = slot.0.lock() {
                        *g = Some(path.clone());
                    }
                }
            }
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
                if let Some(path) = video {
                    // The renderer's use-replay-saved-toast hook listens for
                    // this event and calls loadFile(). Reusing the existing
                    // wiring keeps the second-instance hand-off identical
                    // to the in-app "open saved replay" flow.
                    let _ = w.emit("clippy://open-saved", path);
                }
            }
            diag(
                &app.clone(),
                "[startup] second instance attempted — surfaced main window, ignored duplicate launch".to_string(),
            );
        }))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        // window-state restores saved geometry per window label. Exclude
        // "save-overlay" from tracking — its size + position are computed
        // at runtime (per-monitor corner + fixed inner_size), and persisting
        // them across sessions would clobber the builder's inner_size with
        // whatever the plugin restored.
        //
        // StateFlags::all() minus DECORATIONS — the custom title bar means
        // decorations are a build-time decision (off), not user-mutable. The
        // plugin's default would otherwise restore a saved `decorations: true`
        // from before the custom chrome shipped, double-stacking the bars.
        .plugin(
            tauri_plugin_window_state::Builder::new()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all()
                        .difference(tauri_plugin_window_state::StateFlags::DECORATIONS),
                )
                .with_denylist(&["save-overlay"])
                .build(),
        )
        // Intercept the X button so we can hide-to-tray instead of exit when
        // the user opted in (keeps the replay buffer running in background).
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let hide = app
                    .state::<HideOnClose>()
                    .0
                    .load(std::sync::atomic::Ordering::SeqCst);
                if hide {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            // No CLI args — Clippy autodetects state from saved settings.
            None,
        ))
        // Self-updating: checks the configured endpoint for a newer signed
        // installer; the frontend drives check/download/install via the JS
        // plugin. `process` is needed so the app can restart itself after
        // installing the update.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .setup(|app| {
            app.manage(DiagLog::new());
            app.manage(InitialPath(Mutex::new(state::parse_initial_path())));
            app.manage(replay::ReplayState::new());
            replay::load_allowlist_at_startup(app.handle());
            app.manage(HideOnClose(std::sync::atomic::AtomicBool::new(false)));
            app.manage(DiagVerbose(std::sync::atomic::AtomicBool::new(false)));

            // Session-start marker. First line of every session's diag log so
            // multi-session persisted logs are visually splittable. Build
            // flavor + version go on this line so a copy-pasted log opens with
            // "what build is this".
            let log_handle = app.handle().clone();
            diag(
                &log_handle,
                format!(
                    "===== Clippy v{} session started ({}) — {}/{} =====",
                    env!("CARGO_PKG_VERSION"),
                    if cfg!(debug_assertions) { "dev build" } else { "release" },
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                ),
            );

            // Replay save dir — load persisted preference if present, otherwise
            // compute the default and create it on disk so the user's first
            // save doesn't fail on a missing folder.
            {
                let handle = app.handle();
                let save_dir = replay::load_save_dir(&handle.clone());
                if let Err(e) = std::fs::create_dir_all(&save_dir) {
                    diag(
                        &log_handle,
                        format!(
                            "[startup] couldn't create replay save dir {}: {e}",
                            save_dir.display()
                        ),
                    );
                }
                app.manage(ReplaySaveDir(Mutex::new(save_dir)));
            }

            // System tray icon. Left-click shows the window; menu has Show + Quit.
            // Combined with the close-to-tray setting, lets the user keep the
            // replay buffer running in the background after closing the window.
            {
                use tauri::menu::{Menu, MenuEvent, MenuItem};
                use tauri::tray::{
                    MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
                };

                let show_item = MenuItem::with_id(app, "tray-show", "Show Clippy", true, None::<&str>)?;
                let quit_item = MenuItem::with_id(app, "tray-quit", "Quit Clippy", true, None::<&str>)?;
                let menu = Menu::with_items(app, &[&show_item, &quit_item])?;

                let on_menu = |app: &AppHandle, event: MenuEvent| {
                    match event.id().as_ref() {
                        "tray-show" => {
                            if let Some(w) = app.get_webview_window("main") {
                                let _ = w.show();
                                let _ = w.unminimize();
                                let _ = w.set_focus();
                            }
                        }
                        "tray-quit" => app.exit(0),
                        _ => {}
                    }
                };
                let on_icon = |tray: &tauri::tray::TrayIcon, event: TrayIconEvent| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.unminimize();
                            let _ = w.set_focus();
                        }
                    }
                };

                if let Some(icon) = app.default_window_icon() {
                    let _ = TrayIconBuilder::new()
                        .icon(icon.clone())
                        .tooltip("Clippy")
                        .menu(&menu)
                        .show_menu_on_left_click(false)
                        .on_menu_event(on_menu)
                        .on_tray_icon_event(on_icon)
                        .build(app);
                }
            }

            #[cfg(debug_assertions)]
            if let Some(win) = app.get_webview_window("main") {
                win.open_devtools();
            }

            // In-game save-progress overlay window. Created hidden at startup;
            // the frontend (?overlay=1 → OverlayApp.tsx) listens to
            // `replay://save-*` events and shows/hides this window itself.
            // Borderless + transparent + always-on-top + skip-taskbar = a
            // notification-style surface that paints over the game (when it's
            // running in borderless windowed mode; exclusive-fullscreen games
            // suppress all overlays — same failure mode as Windows toasts).
            // The window is only composited when visible; while hidden, DWM
            // doesn't include it in the present chain, so it's zero-cost.
            {
                use tauri::WebviewUrl;
                let _ = tauri::WebviewWindowBuilder::new(
                    app,
                    "save-overlay",
                    WebviewUrl::App("index.html?overlay=1".into()),
                )
                .title("Clippy save overlay")
                .inner_size(400.0, 150.0)
                .decorations(false)
                .resizable(false)
                .skip_taskbar(true)
                .always_on_top(true)
                .visible(false)
                .transparent(true)
                .shadow(false)
                .focused(false)
                .build();
            }

            // Global hotkey for "save replay buffer" — defaults to Alt+F10.
            // Re-registered at runtime by `replay_set_save_hotkey` when the
            // user rebinds via the keybind editor.
            if let Err(e) = register_save_hotkey(&app.handle().clone(), "Alt+F10") {
                diag(&log_handle, format!("[startup] save hotkey init FAILED: {e}"));
            }

            // Auto-prune cache files >30 days untouched. Background thread so a
            // slow disk doesn't block startup. Saved projects used to live in
            // the cache folder; they're moved out first so the sweep only ever
            // sees cache.
            if let Ok(data_dir) = app.path().app_data_dir() {
                let proxies = data_dir.join("proxies");
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    project::migrate_legacy_projects_for(&handle);
                    storage::prune_old_cache(&proxies, 30);
                });
            }

            // Bind the listener synchronously so the port is known before any
            // frontend command can fire, then drive accept/serve on tokio.
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let port = listener.local_addr()?.port();
            let token = media_server::generate_session_token();
            let server_state = media_server::ServerState {
                token,
                port,
                allowlist: Arc::new(AsyncMutex::new(HashSet::new())),
            };
            app.manage(media_server::ServerInfo {
                port,
                state: server_state.clone(),
            });
            let log_for_server = log_handle.clone();
            tauri::async_runtime::spawn(async move {
                let tokio_listener = match tokio::net::TcpListener::from_std(listener) {
                    Ok(l) => l,
                    Err(e) => {
                        diag(&log_for_server, format!("[startup] media server listener convert FAILED: {e} — editor playback will not work"));
                        return;
                    }
                };
                let router = Router::new()
                    .route("/vid", get(media_server::serve_file).options(media_server::serve_options))
                    .with_state(server_state);
                if let Err(e) = axum::serve(tokio_listener, router).await {
                    diag(&log_for_server, format!("[runtime] media server stopped: {e} — editor playback will not work"));
                }
            });

            // ----- Startup probe (G1) ---------------------------------------
            // Single snapshot of the environment so support-ticket reports
            // begin with "what hardware + software was this on". Each line is
            // prefixed `[startup]` so they cluster after the session-start
            // marker. Cheap: all probes here are already invoked elsewhere
            // (sysinfo for the resource calculator, capture/audio enumeration
            // for the replay settings UI).
            {
                let sys = replay::sysinfo::collect();
                let enc_summary = if sys.hw_encoders.is_empty() {
                    "none detected (software fallback only)".to_string()
                } else {
                    sys.hw_encoders.join(", ")
                };
                diag(
                    &log_handle,
                    format!(
                        "[startup] GPU: \"{}\" · VRAM {}MB · RAM {}MB",
                        sys.gpu_name, sys.gpu_vram_mb, sys.ram_total_mb
                    ),
                );
                diag(
                    &log_handle,
                    format!("[startup] HW H.264 encoders: {enc_summary}"),
                );

                let monitors = replay::capture::list_monitors();
                let mon_summary: String = monitors
                    .iter()
                    .map(|m| {
                        format!(
                            "{}({}x{}{})",
                            m.label,
                            m.width,
                            m.height,
                            if m.primary { "*" } else { "" }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" · ");
                diag(
                    &log_handle,
                    format!(
                        "[startup] Monitors: {} detected — {}",
                        monitors.len(),
                        if mon_summary.is_empty() { "(none)".into() } else { mon_summary }
                    ),
                );

                let audio_devs = replay::audio::enumerate_render_devices();
                let default = audio_devs
                    .iter()
                    .find(|d| d.is_default)
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| "(none default)".to_string());
                diag(
                    &log_handle,
                    format!(
                        "[startup] Audio render endpoints: {} (default: \"{}\")",
                        audio_devs.len(),
                        default
                    ),
                );

                diag(
                    &log_handle,
                    format!("[startup] Media server bound on 127.0.0.1:{port}"),
                );
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            probe::probe_video,
            proxy::generate_proxy,
            ffmpeg::export_cancel,
            ffmpeg::set_active_source,
            export::export_clip,
            export::export_clip_sized,
            export::export_concat,
            export::export_concat_sized,
            export::export_clip_audio,
            export::export_concat_audio,
            media_server::register_file_url,
            probe::extract_waveforms,
            probe::probe_keyframes,
            storage::file_size,
            storage::reveal_in_folder,
            state::get_initial_path,
            export::export_clip_gif,
            export::export_concat_gif,
            clipboard::export_frame_png,
            clipboard::copy_frame_to_clipboard,
            clipboard::copy_files_to_clipboard,
            export::quick_export_targets,
            export::numbered_export_targets,
            export::export_get_dir,
            export::export_set_dir,
            export::export_reset_dir,
            export::export_open_dir,
            project::load_project,
            project::save_project,
            extract::extract_track,
            extract::extract_tracks_batch,
            diag::get_diagnostics,
            diag::frontend_diag,
            replay::commands::get_replay_status,
            replay::commands::replay_start,
            replay::commands::replay_stop,
            replay::commands::replay_save,
            replay::commands::replay_list_monitors,
            replay::commands::replay_list_audio_devices,
            replay::commands::replay_list_input_devices,
            replay::commands::replay_set_audio_names,
            replay::commands::replay_set_app_channels,
            replay::commands::replay_list_audio_apps,
            replay::commands::replay_get_system_info,
            replay::commands::replay_list_games,
            replay::commands::replay_rescan_games,
            replay::commands::replay_add_game,
            replay::commands::replay_add_current_game,
            replay::commands::replay_remove_game,
            replay::commands::replay_recent_games,
            replay::commands::replay_get_save_dir,
            replay::commands::replay_set_save_dir,
            replay::commands::replay_reset_save_dir,
            storage::storage_usage,
            storage::storage_list_replays,
            storage::storage_set_starred,
            library::library_clip_meta,
            library::library_rename,
            library::library_trash,
            storage::storage_mark_opened,
            storage::storage_prune,
            diag::clear_diagnostics_log,
            diag::reveal_diagnostics_log,
            replay_set_save_hotkey,
            state::set_hide_on_close,
            diag::set_diag_verbose,
            // PoC pipeline-validation commands are dev-only — gated behind
            // the `poc` cargo feature so a default release build doesn't
            // expose them. Build `cargo build --features poc` (or invoke
            // the matching `pnpm tauri dev` recipe) to enable them.
            #[cfg(feature = "poc")]
            replay::poc::replay_poc_test,
            #[cfg(feature = "poc")]
            replay::poc::replay_poc_gpu_convert,
            #[cfg(feature = "poc")]
            replay::poc::replay_poc_gpu_full
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // Persist the in-memory diag log on graceful exit so a problem
            // report after the fact still has the most-recent 1000 events
            // (DIAG_CAP). Hard crashes that bypass RunEvent::Exit lose this.
            if let tauri::RunEvent::Exit = event {
                diag::persist_diag_log(app);
            }
        });
}
