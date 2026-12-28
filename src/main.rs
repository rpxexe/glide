//! Glide: one mouse and keyboard, drag and drop, and one clipboard across several Windows PCs.
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod clipboard;
mod core;
mod dnd;
mod files;
mod guard;
mod gui;
mod icon;
mod input;
mod install;
mod link;
mod log;
mod motion;
mod net;
mod service;
mod settings;
mod signing;
mod together;
mod update;
mod wheel;

use settings::Settings;
use std::path::PathBuf;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::LibraryLoader::{SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};

pub fn random_u64() -> u64 {
    let mut bytes = [0u8; 8];
    getrandom::getrandom(&mut bytes).expect("system random generator");
    u64::from_le_bytes(bytes)
}

/// Reacts to changed settings, whether from the window, the file, or another PC.
fn settings_changed(old: &Settings, new: &Settings) {
    if old.name != new.name {
        link::name_changed();
    }
    link::layout_changed(old, new);
    if old.autostart != new.autostart {
        if let Err(e) = set_autostart(new.autostart) {
            log!("could not change the start with Windows: {e}");
        }
    }
    input::settings_changed();
}

pub fn set_autostart(on: bool) -> Result<(), Box<dyn std::error::Error>> {
    let key = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    unsafe {
        if on {
            let command = HSTRING::from(format!("\"{}\" --background", std::env::current_exe()?.display()));
            let size = (command.len() as u32 + 1) * 2;
            RegSetKeyValueW(HKEY_CURRENT_USER, key, w!("Glide"), REG_SZ.0, Some(command.as_ptr().cast()), size).ok()?;
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, key, w!("Glide")).ok()?;
        }
    }
    Ok(())
}

fn run() -> Result<(), String> {
    // --dir keeps a second, separate copy; --background starts without opening a window.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let folder = match args.iter().position(|a| a == "--dir").and_then(|i| args.get(i + 1)) {
        Some(folder) => PathBuf::from(folder),
        None => PathBuf::from(std::env::var("APPDATA").map_err(|e| e.to_string())?).join("Glide"),
    };
    let text = folder.to_string_lossy().to_lowercase().replace(['\\', '/', ':'], "_");
    let identity = HSTRING::from(format!("Glide {text}"));
    if let Some(id) = args.iter().position(|a| a == "--wait-for").and_then(|i| args.get(i + 1)?.parse().ok()) {
        install::wait_for(id);
    }
    if args.iter().any(|a| a == "--uninstall") {
        install::ask_uninstall(&identity);
        return Ok(());
    }
    if install::setup(&identity) {
        return Ok(());
    }
    // Released by Windows when the process ends.
    let lock = unsafe { CreateMutexW(None, false, &identity) };
    if lock.is_ok() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        gui::show_running(&identity);
        return Ok(());
    }
    let new = !folder.join("settings.txt").exists();
    settings::init(folder, settings_changed).map_err(|e| format!("The settings cannot be used: {e}"))?;
    log!("Glide {} started as {}", env!("CARGO_PKG_VERSION"), settings::my_name());
    if let Some(folder) = std::env::current_exe().ok().as_deref().and_then(std::path::Path::parent) {
        install::clean(folder);
    }
    // The program may have moved, for example by being installed.
    if settings::get().autostart {
        let _ = set_autostart(true);
    }
    link::start().map_err(|e| e.to_string())?;
    guard::start();
    update::start();
    std::thread::spawn(|| {
        if let Err(e) = clipboard::run() {
            log!("clipboard sharing is off: {e}");
        }
    });
    let open = new || !args.iter().any(|a| a == "--background");
    std::thread::spawn(move || {
        if let Err(e) = gui::run(&identity, open) {
            log!("the tray icon is missing: {e}");
        }
    });
    input::run().map_err(|e| format!("Mouse and keyboard cannot be shared: {e}"))?;
    gui::remove_icon();
    log!("Glide ended");
    Ok(())
}

/// The parts that run on their own, as administrator or as the service.
fn special(args: &[String]) -> Option<Result<(), String>> {
    let text = |e: std::io::Error| e.to_string();
    let result = match args.first()?.as_str() {
        "--service" => service::run().map_err(|e| e.to_string()),
        "--agent" => {
            guard::agent();
            Ok(())
        }
        "--protected" if install::installed() => gui::protected_window().map_err(|e| e.to_string()),
        "--install" => install::install().map_err(text),
        "--uninstall-now" if install::installed() => install::uninstall().map_err(text),
        "--restart-service" if install::installed() => service::restart().map_err(|e| e.to_string()),
        "--apply-update" => install::apply_update(std::path::Path::new(args.get(1)?)).map_err(text),
        _ => return None,
    };
    Some(result)
}

fn main() {
    unsafe {
        // Never pick up a DLL that lies next to the program, such as in Downloads.
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        // Without this, coordinates are scaled on high-DPI screens.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = special(&args).unwrap_or_else(run) {
        gui::error(&e);
        std::process::exit(1);
    }
}
