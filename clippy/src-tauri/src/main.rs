// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Encoder health-probe child (see replay::encoder_probe): runs before any
    // Tauri setup — no window, no single-instance handoff — and exits.
    #[cfg(windows)]
    if let Some(code) = clippy_lib::replay::encoder_probe::child_entry_from_args() {
        std::process::exit(code);
    }
    clippy_lib::run()
}
