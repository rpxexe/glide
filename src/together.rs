//! Things several PCs do together: locking, screensaver, shutdown, dimming, monitor input.

use crate::net::{Msg, Power};
use crate::{input, link, log, settings};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::SeqCst};
use std::sync::Mutex;
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_MOVE;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;

/// VCP feature code "input select" of the monitor control standard.
const INPUT_SELECT: u8 = 0x60;

/// Whether the screensaver ran at the last check, and whether the group believes it runs. They
/// differ briefly while one starts, or for good when this PC has none.
static SCREENSAVER_SEEN: AtomicBool = AtomicBool::new(false);
static SCREENSAVER_SHARED: AtomicBool = AtomicBool::new(false);
static DIM_WINDOW: AtomicIsize = AtomicIsize::new(0);
/// Whether this PC had the cursor when monitors were last adjusted.
static WAS_ACTIVE: AtomicBool = AtomicBool::new(true);

pub fn lock_this_pc() {
    if let Err(e) = unsafe { LockWorkStation() } {
        log!("could not lock: {e}");
    }
}

pub fn follow(from: &str, power: Power) {
    let s = settings::get();
    let follow = match power {
        Power::LockAll => true,
        Power::Locked => s.follow_lock,
        Power::ScreensaverOn | Power::ScreensaverOff => s.follow_screensaver,
        Power::ShuttingDown => s.follow_shutdown,
    };
    if !follow {
        return;
    }
    log!("following {from}: {power:?}");
    match power {
        Power::Locked | Power::LockAll => lock_this_pc(),
        Power::ScreensaverOn => {
            SCREENSAVER_SHARED.store(true, SeqCst);
            unsafe {
                let _ = PostMessageW(GetDesktopWindow(), WM_SYSCOMMAND, WPARAM(SC_SCREENSAVE as usize), LPARAM(0));
            }
        }
        Power::ScreensaverOff => {
            SCREENSAVER_SHARED.store(false, SeqCst);
            // Any mouse movement ends it.
            input::send_mouse(MOUSEEVENTF_MOVE, 1, 0, 0);
            input::send_mouse(MOUSEEVENTF_MOVE, -1, 0, 0);
        }
        Power::ShuttingDown => unsafe {
            let arguments = w!("/s /t 30 /c \"Another PC is shutting down. To stay on, press Win+R and run: shutdown /a\"");
            ShellExecuteW(None, w!("open"), w!("shutdown.exe"), arguments, PCWSTR::null(), SW_HIDE);
        },
    }
}

/// Called every few seconds: Windows has no notification for the screensaver.
pub fn watch_screensaver() {
    let mut running = BOOL(0);
    let read = unsafe { SystemParametersInfoW(SPI_GETSCREENSAVERRUNNING, 0, Some(&mut running as *mut _ as *mut _), Default::default()) };
    let running = running.as_bool();
    if read.is_ok() && SCREENSAVER_SEEN.swap(running, SeqCst) != running && SCREENSAVER_SHARED.swap(running, SeqCst) != running {
        link::broadcast(Msg::Power(if running { Power::ScreensaverOn } else { Power::ScreensaverOff }));
    }
}

// ---- dimming and monitor control ----

unsafe extern "system" fn dim_proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_ERASEBKGND {
        let mut r = RECT::default();
        let _ = GetClientRect(window, &mut r);
        FillRect(HDC(wp.0 as *mut _), &r, HBRUSH(GetStockObject(BLACK_BRUSH).0));
        return LRESULT(1);
    }
    DefWindowProcW(window, msg, wp, lp)
}

/// Must run on the window thread.
pub fn create_dim_window() -> Result<()> {
    let window = input::overlay_window(w!("GlideDim"), dim_proc, WS_EX_TRANSPARENT)?;
    DIM_WINDOW.store(window.0 as isize, SeqCst);
    Ok(())
}

/// Brings dimming and monitor input in line with whether this PC has the cursor.
pub fn update(active: bool) {
    let s = settings::get();
    let window = HWND(DIM_WINDOW.load(SeqCst) as *mut _);
    let dim = if active { 0 } else { s.dim.0 };
    unsafe {
        if dim > 0 && !s.dim_backlight {
            let _ = SetLayeredWindowAttributes(window, COLORREF(0), (dim * 255 / 100) as u8, LWA_ALPHA);
            input::place_overlay(window, input::desktop());
        } else {
            let _ = ShowWindow(window, SW_HIDE);
        }
    }
    let was_active = WAS_ACTIVE.swap(active, SeqCst);
    let arrived = active && !was_active;
    let backlight = if s.dim_backlight { dim } else { 0 };
    let source = if arrived { s.monitor_input.0 } else { 0 };
    // Monitors take up to a second to answer.
    std::thread::spawn(move || adjust_monitors(backlight, source));
}

/// Undoes the dimming when the program ends.
pub fn restore() {
    adjust_monitors(0, 0);
}

/// Normal brightness per monitor, kept while they are dimmed.
static BRIGHTNESS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn adjust_monitors(dim: u32, source: u32) {
    let mut saved = BRIGHTNESS.lock().unwrap();
    if source == 0 && (dim > 0) != saved.is_empty() {
        return;
    }
    unsafe {
        let monitors = physical_monitors();
        if source > 0 {
            for monitor in &monitors {
                if SetVCPFeature(*monitor, INPUT_SELECT, source) == 0 {
                    log!("a monitor did not accept the input change");
                }
            }
        }
        if dim > 0 && saved.is_empty() {
            for monitor in &monitors {
                let (mut low, mut now, mut high) = (0, 0, 0);
                if GetMonitorBrightness(*monitor, &mut low, &mut now, &mut high) == 0 {
                    log!("a monitor does not support brightness control");
                }
                saved.push(now);
                if now > low {
                    SetMonitorBrightness(*monitor, low + (now - low) * (100 - dim) / 100);
                }
            }
        } else if dim == 0 {
            for (monitor, brightness) in monitors.iter().zip(saved.drain(..)) {
                if brightness > 0 {
                    SetMonitorBrightness(*monitor, brightness);
                }
            }
        }
        for monitor in monitors {
            let _ = DestroyPhysicalMonitor(monitor);
        }
    }
}

unsafe fn physical_monitors() -> Vec<HANDLE> {
    unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
        (*(list.0 as *mut Vec<HMONITOR>)).push(monitor);
        TRUE
    }
    let mut monitors: Vec<HMONITOR> = Vec::new();
    let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut monitors as *mut _ as isize));
    let mut handles = Vec::new();
    for monitor in monitors {
        let mut count = 0;
        if GetNumberOfPhysicalMonitorsFromHMONITOR(monitor, &mut count).is_ok() {
            let mut found = vec![PHYSICAL_MONITOR::default(); count as usize];
            if GetPhysicalMonitorsFromHMONITOR(monitor, &mut found).is_ok() {
                handles.extend(found.iter().map(|m| m.hPhysicalMonitor));
            }
        }
    }
    handles
}
