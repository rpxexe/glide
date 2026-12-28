//! The Windows side of input: global hooks, injection, and the overlay window. `core` decides
//! what happens; this module reports to it and carries out its `Act`s.
//!
//! Acts always run on the window thread, in order, and never while `CORE` is locked: our own
//! hooks see injected events too.

use crate::core::{Act, Area, Core, Host, KeyEvent, Mode, Mouse, Point, Reach};
use crate::dnd::{self, Catcher};
use crate::motion::{self, Motion};
use crate::net::{Edge, Msg, Payload, Power};
use crate::settings::{self, Hotkey, Settings};
use crate::{guard, link, log, together, wheel};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicIsize, Ordering::SeqCst};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{w, Result, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{IDropTarget, OleInitialize, RegisterDragDrop};
use windows::Win32::System::RemoteDesktop::{WTSRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION};
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Marks events we injected so the hooks let them through.
const TAG: usize = 0x474C_4944;
const APP_ACTS: u32 = WM_APP;
const APP_LIFT: u32 = WM_APP + 1;
const APP_QUIT: u32 = WM_APP + 2;
const APP_GLIDE: u32 = WM_APP + 3;
const CATCH_TIMER: usize = 1;
const SLOW_TIMER: usize = 2;
const FRONT_TIMER: usize = 3;

static CORE: Mutex<Core> = Mutex::new(Core::new());
static ACTS: Mutex<VecDeque<Act>> = Mutex::new(VecDeque::new());
static WINDOW: AtomicIsize = AtomicIsize::new(0);

struct Win;

/// Runs `action` on the core. The acts it causes follow on the window thread.
fn with<R>(action: impl FnOnce(&mut Core, &mut dyn Host) -> R) -> R {
    action(&mut CORE.lock().unwrap(), &mut Win)
}

fn window() -> HWND {
    HWND(WINDOW.load(SeqCst) as *mut _)
}

fn post(msg: u32) {
    unsafe {
        let _ = PostMessageW(window(), msg, WPARAM(0), LPARAM(0));
    }
}

impl Host for Win {
    fn settings(&self) -> Arc<Settings> {
        settings::get()
    }
    fn name(&self) -> String {
        settings::my_name()
    }
    fn desktop(&self) -> Area {
        desktop()
    }
    fn clamp(&self, (x, y): Point) -> Point {
        clamp((x, y))
    }
    fn cursor(&self) -> Point {
        cursor()
    }
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn locks(&self) -> u8 {
        lock_keys()
    }
    fn key_down(&self, vk: u8) -> bool {
        is_down(VIRTUAL_KEY(vk as u16))
    }
    fn button_down(&self) -> bool {
        button_down()
    }
    fn blocked(&self, settings: &Settings) -> bool {
        foreground_blocks(settings)
    }
    fn dragging(&self) -> Option<Payload> {
        dnd::dragging()
    }
    fn abort_pending_drag(&mut self) -> bool {
        dnd::abort_pending()
    }
    fn connected(&self, peer: &str) -> bool {
        link::connected(peer) || guard::connected(peer)
    }
    fn peers(&self) -> Vec<String> {
        reachable()
    }
    fn send(&mut self, peer: &str, msg: Msg) {
        if !guard::route(peer, &msg) {
            link::send(peer, msg)
        }
    }
    fn act(&mut self, act: Act) {
        ACTS.lock().unwrap().push_back(act);
        post(APP_ACTS);
    }
}

// ---- following another PC's movements ----

thread_local! {
    /// A frame is under way.
    static TICKING: Cell<bool> = const { Cell::new(false) };
    /// Lives on the window's thread, like the hooks, so nothing can move the cursor in between.
    static MOTION: RefCell<Motion> = RefCell::default();
}

/// Moves the cursor. Not while `MOTION` is borrowed: injecting calls our own hook.
fn go(to: Option<Point>) {
    if let Some(at) = to {
        warp(at);
    }
}

/// Has `APP_GLIDE` sent after a frame if the cursor is still on its way. A window timer would be too
/// coarse for even movement.
fn keep_gliding() {
    static CLOCK: OnceLock<Sender<()>> = OnceLock::new();
    if !MOTION.with_borrow(Motion::moving) || TICKING.replace(true) {
        return;
    }
    let clock = CLOCK.get_or_init(|| {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for () in rx {
                std::thread::sleep(motion::FRAME);
                post(APP_GLIDE);
            }
        });
        tx
    });
    let _ = clock.send(());
}

fn run_acts(window: HWND) {
    loop {
        let Some(act) = ACTS.lock().unwrap().pop_front() else { return };
        if !matches!(act, Act::Glide(_) | Act::ActiveChanged) {
            go(MOTION.with_borrow_mut(Motion::land));
        }
        match act {
            Act::Warp(at) => warp(at),
            Act::Glide(at) => {
                go(MOTION.with_borrow_mut(|m| m.aim(Instant::now(), cursor(), at)));
                keep_gliding();
            }
            Act::Button(button, down) => {
                wheel::flush();
                send_button(button, down);
            }
            Act::Wheel(delta, horizontal) => wheel::scroll(delta, horizontal),
            Act::Key { vk, scan, extended, down } => {
                wheel::flush();
                send_key(vk, scan, extended, down);
            }
            // Mid-screen, so movement is never clipped by an edge, and hidden by our window.
            Act::Park => unsafe {
                let (x, y) = (GetSystemMetrics(SM_CXSCREEN) / 2, GetSystemMetrics(SM_CYSCREEN) / 2);
                place_overlay(window, Area { left: x - 20, top: y - 20, right: x + 20, bottom: y + 20 });
                warp((x, y));
            },
            // The focus goes back a little later: until then we still see, and can correct, movements
            // that were under way.
            Act::Hide if TAKEN.get().is_some() => RETURNING.set(Some(Instant::now())),
            Act::Hide => give_focus_back(window),
            Act::Catch(edge) => {
                place_overlay(window, edge.strip(desktop()));
                unsafe { SetTimer(window, CATCH_TIMER, 300, None) };
                // The source's drag loop only looks for a new target when the mouse moves.
                let (x, y) = cursor();
                warp(match edge {
                    Edge::Left => (x + 1, y),
                    Edge::Right => (x - 1, y),
                    Edge::Top => (x, y + 1),
                    Edge::Bottom => (x, y - 1),
                });
                warp((x, y));
            }
            Act::DragIn(payload, at) => dnd::drag_in(payload, at),
            Act::CancelDrag => {
                dnd::cancel_drag_in();
                // The drag loop notices at its next mouse event.
                warp(cursor());
            }
            Act::Locks(wanted) => {
                for (bit, key) in LOCK_KEYS.iter().enumerate() {
                    if (lock_keys() ^ wanted) >> bit & 1 != 0 {
                        send_key(key.0 as u8, 0, *key == VK_NUMLOCK, true);
                        send_key(key.0 as u8, 0, *key == VK_NUMLOCK, false);
                    }
                }
            }
            Act::ActiveChanged => together::update(is_active()),
            Act::LockThisPc => together::lock_this_pc(),
        }
    }
}

// ---- state for the rest of the program ----

pub fn is_active() -> bool {
    let active = CORE.lock().unwrap().active.clone();
    active.is_empty() || active == settings::my_name() || reachable().is_empty()
}

/// Whether the mouse and keyboard of this PC control another one.
pub fn away() -> bool {
    matches!(CORE.lock().unwrap().mode, Mode::Remote(_))
}

/// PCs that can be controlled, with or without a normal Glide running there.
pub fn reachable() -> Vec<String> {
    let mut names = link::peers();
    names.extend(guard::peers().into_iter().filter(|g| !names.contains(g)).collect::<Vec<_>>());
    names
}

pub fn resync(peer: &str) {
    with(|core, h| core.resync(h, peer));
}

pub fn guard_out(peer: &str, edge: Edge, frac: f32) {
    with(|core, h| core.guard_out(h, peer, edge, frac));
}

/// Ctrl+Alt+Del on another PC. Needs its permission for protected screens.
pub fn secure_attention(peer: &str) {
    guard::route(peer, &Msg::SecureAttention);
}

pub fn paused() -> bool {
    CORE.lock().unwrap().paused
}

pub fn set_recording(on: bool) {
    CORE.lock().unwrap().recording = on;
}

pub fn toggle_pause() {
    let mut core = CORE.lock().unwrap();
    core.paused = !core.paused;
}

pub fn jump(peer: &str) {
    with(|core, h| core.jump(h, peer));
}

pub fn on_peer(sender: &str, msg: Msg) {
    with(|core, h| core.peer(h, sender, msg));
}

pub fn peer_lost(peer: &str) {
    with(|core, h| core.peer_lost(h, peer));
}

pub fn settings_changed() {
    Win.act(Act::ActiveChanged);
}

/// Whether the button is still held for a drag that is about to continue here.
pub fn drag_wanted() -> bool {
    CORE.lock().unwrap().drag_wanted()
}

pub fn drag_caught(payload: Payload) {
    if CORE.lock().unwrap().drag_caught(payload) {
        post(APP_LIFT);
    }
}

pub fn drag_ended() -> bool {
    with(|core, h| core.drag_ended(h))
}

pub fn quit() {
    post(APP_QUIT);
}

// ---- administrator windows on this PC ----
//
// While one has the focus, Windows calls no hooks of normal programs, so the mouse could not leave.
// Once the cursor wants to, the agent of `guard` moves the focus to our window for that time.

thread_local! {
    /// The administrator window we took the focus from, and when.
    static TAKEN: Cell<Option<(HWND, Instant)>> = const { Cell::new(None) };
    /// The cursor came home, so the focus goes back soon.
    static RETURNING: Cell<Option<Instant>> = const { Cell::new(None) };
    /// The cursor did not go on; wait until it has left the edge.
    static DECLINED: Cell<bool> = const { Cell::new(false) };
    /// An administrator window had the focus, so keys may have gone up unseen.
    static HIDDEN: Cell<bool> = const { Cell::new(false) };
    static WARNED: Cell<bool> = const { Cell::new(false) };
    /// The shortcuts Windows watches for us meanwhile. Their ids are the positions here.
    static SHORTCUTS: RefCell<Vec<Hotkey>> = const { RefCell::new(Vec::new()) };
}

/// The hooks see no keys then, but shortcuts registered with Windows still arrive.
fn register_shortcuts(window: HWND) {
    if SHORTCUTS.with_borrow(|s| !s.is_empty()) {
        return;
    }
    let s = settings::get();
    let keys: Vec<Hotkey> =
        [s.switch_key, s.pause_key, s.lock_key].into_iter().flatten().chain(s.jump_keys.iter().map(|(_, key)| *key)).collect();
    for (id, key) in keys.iter().enumerate() {
        let mut mods = MOD_NOREPEAT;
        for (held, flag) in [(key.mods.ctrl, MOD_CONTROL), (key.mods.alt, MOD_ALT), (key.mods.shift, MOD_SHIFT), (key.mods.win, MOD_WIN)] {
            if held {
                mods |= flag;
            }
        }
        // Fails when another program has it already; then it stays that program's.
        let _ = unsafe { RegisterHotKey(window, id as i32, mods, key.vk as u32) };
    }
    SHORTCUTS.set(keys);
}

fn unregister_shortcuts(window: HWND) {
    for id in 0..SHORTCUTS.take().len() {
        let _ = unsafe { UnregisterHotKey(window, id as i32) };
    }
}

fn on_shortcut(window: HWND, id: usize) {
    let Some(key) = SHORTCUTS.with_borrow(|s| s.get(id).copied()) else { return };
    let (s, front) = (settings::get(), unsafe { GetForegroundWindow() });
    let stays = s.pause_key == Some(key) || s.lock_key == Some(key) || CORE.lock().unwrap().mode != Mode::Local;
    let take = !stays && TAKEN.get().is_none() && guard::above(front, window);
    if take {
        // Before the cursor goes: with that window in front we could neither move nor read the mouse.
        // Windows lets the program whose shortcut was pressed take the focus.
        let (x, y) = cursor();
        place_overlay(window, Area { left: x, top: y, right: x + 1, bottom: y + 1 });
        unsafe {
            let _ = SetForegroundWindow(window);
            if GetForegroundWindow() != window {
                let _ = ShowWindow(window, SW_HIDE);
                return log!("a shortcut did nothing: the focus could not be moved from an administrator window");
            }
        }
        TAKEN.set(Some((front, Instant::now())));
    }
    with(|core, h| core.shortcut(h, key));
    if take && !matches!(CORE.lock().unwrap().mode, Mode::Remote(_)) {
        give_focus_back(window);
    }
}

fn give_focus_back(window: HWND) {
    RETURNING.set(None);
    unsafe {
        if let Some((from, _)) = TAKEN.take() {
            if GetForegroundWindow() == window {
                let _ = SetForegroundWindow(from);
            }
        }
        let _ = ShowWindow(window, SW_HIDE);
    }
}

unsafe extern "system" fn front_changed(_: HWINEVENTHOOK, event: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    let window = window();
    if guard::above(GetForegroundWindow(), window) {
        HIDDEN.set(true);
        SetTimer(window, FRONT_TIMER, 30, None);
    // Coming back from the desktop of a UAC prompt counts as well.
    } else if HIDDEN.take() || event == EVENT_SYSTEM_DESKTOPSWITCH {
        with(|core, h| core.regained(h));
    }
}

/// Runs while an administrator window has the focus, or has lent it to us.
fn watch_front(window: HWND) {
    let front = unsafe { GetForegroundWindow() };
    let above = guard::above(front, window);
    let reach = with(|core, h| core.reach(h));
    if reach == Reach::Away {
        RETURNING.set(None);
    }
    if let Some(since) = RETURNING.get() {
        if since.elapsed() >= Duration::from_millis(200) {
            give_focus_back(window);
        }
        return;
    }
    if let Some((_, since)) = TAKEN.get() {
        let patience = Duration::from_millis(300 + settings::get().edge_delay.0 as u64);
        match reach {
            _ if front != window && since.elapsed() < Duration::from_millis(300) => {}
            Reach::Away if front == window => {}
            Reach::Edge(_) if front == window && since.elapsed() < patience => {}
            _ => {
                if above && !WARNED.replace(true) {
                    log!("an administrator window keeps the mouse here: the focus could not be moved");
                }
                DECLINED.set(reach != Reach::Nothing);
                if reach == Reach::Away {
                    TAKEN.set(None);
                } else {
                    give_focus_back(window);
                }
            }
        }
        return;
    }
    if !above {
        DECLINED.set(false);
        unsafe {
            let _ = KillTimer(window, FRONT_TIMER);
        }
        unregister_shortcuts(window);
        return;
    }
    register_shortcuts(window);
    match reach {
        Reach::Nothing => DECLINED.set(false),
        Reach::Edge(_) if DECLINED.get() => {}
        _ => {
            if !guard::ask_focus(window) {
                if !WARNED.replace(true) {
                    log!("an administrator window keeps the mouse here: allow sign-in and administrator screens on this PC");
                }
                return;
            }
            if let Reach::Edge(edge) = reach {
                place_overlay(window, edge.strip(desktop()));
            }
            TAKEN.set(Some((front, Instant::now())));
        }
    }
}

// ---- facts about this PC ----

fn is_down(key: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(key.0 as i32) < 0 }
}

pub fn button_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2].into_iter().any(is_down)
}

pub fn clamp((x, y): Point) -> Point {
    match monitor_area(unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) }) {
        Some(r) => (x.clamp(r.left, r.right - 1), y.clamp(r.top, r.bottom - 1)),
        None => (x, y),
    }
}

fn area(r: RECT) -> Area {
    Area { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

pub fn desktop() -> Area {
    unsafe {
        let (left, top) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
        Area {
            left,
            top,
            right: left + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: top + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

fn monitor_area(monitor: HMONITOR) -> Option<Area> {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool().then(|| area(info.rcMonitor))
}

const LOCK_KEYS: [VIRTUAL_KEY; 3] = [VK_CAPITAL, VK_NUMLOCK, VK_SCROLL];

fn lock_keys() -> u8 {
    let on = |key: &VIRTUAL_KEY| (unsafe { GetKeyState(key.0 as i32) } & 1) as u8;
    LOCK_KEYS.iter().enumerate().map(|(bit, key)| on(key) << bit).sum()
}

/// A full-screen or excluded program is in front.
fn foreground_blocks(s: &Settings) -> bool {
    unsafe {
        let front = GetForegroundWindow();
        if front.is_invalid() {
            return false;
        }
        let mut class = [0u16; 32];
        let length = GetClassNameW(front, &mut class) as usize;
        // The desktop itself also covers the whole screen.
        if ["Progman", "WorkerW", "Shell_TrayWnd"].contains(&String::from_utf16_lossy(&class[..length]).as_str()) {
            return false;
        }
        let mut r = RECT::default();
        let monitor = monitor_area(MonitorFromWindow(front, MONITOR_DEFAULTTONEAREST));
        // Maximised windows with a title bar overhang the screen slightly, so ask for one without.
        let captioned = GetWindowLongW(front, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0;
        if s.skip_fullscreen && !captioned && GetWindowRect(front, &mut r).is_ok() && Some(area(r)) == monitor {
            return true;
        }
        if s.skip_programs.is_empty() {
            return false;
        }
        let path = program_of(front).unwrap_or_default();
        let program = path.rsplit('\\').next().unwrap_or_default();
        s.skip_programs.iter().any(|p| p.eq_ignore_ascii_case(program))
    }
}

/// Full path of the program that owns `window`.
pub unsafe fn program_of(window: HWND) -> Option<String> {
    let mut id = 0;
    GetWindowThreadProcessId(window, Some(&mut id));
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).ok()?;
    let (mut path, mut length) = ([0u16; 1024], 1024);
    let result = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut length);
    let _ = CloseHandle(process);
    result.ok()?;
    Some(String::from_utf16_lossy(&path[..length as usize]))
}

// ---- injection ----

pub fn cursor() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

/// SendInput takes 0..65536 across the desktop; rounding up makes Windows land on the exact pixel.
fn normalized(value: i32, start: i32, size: i32) -> i32 {
    (((value - start) as i64 * 65536 + size as i64 - 1) / size as i64) as i32
}

pub fn send_mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) {
    let mi = MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: TAG };
    unsafe { SendInput(&[INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } }], size_of::<INPUT>() as i32) };
}

/// Moves the cursor as real input, so windows and drag loops notice.
pub fn warp((x, y): (i32, i32)) {
    let r = desktop();
    send_mouse(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        normalized(x, r.left, r.right - r.left),
        normalized(y, r.top, r.bottom - r.top),
        0,
    );
}

pub fn send_wheel(delta: i32, horizontal: bool) {
    send_mouse(if horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL }, 0, 0, delta);
}

pub fn send_button(button: usize, down: bool) {
    let (flags, data) = match (button, down) {
        (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (0, false) => (MOUSEEVENTF_LEFTUP, 0),
        (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (n, true) => (MOUSEEVENTF_XDOWN, n as i32 - 2),
        (n, false) => (MOUSEEVENTF_XUP, n as i32 - 2),
    };
    send_mouse(flags, 0, 0, data);
}

pub fn press_for_drag() {
    send_button(0, true);
}

pub fn release_for_drag() {
    send_button(0, false);
}

/// Three keys whose scan code, as the hook reports it, means nothing or another key when injected.
fn injectable(vk: u8, scan: u16, extended: bool) -> (u16, bool) {
    match VIRTUAL_KEY(vk as u16) {
        VK_RSHIFT => (0x36, false),
        VK_NUMLOCK | VK_PAUSE => (0, extended),
        _ => (scan, extended),
    }
}

pub fn send_key(vk: u8, scan: u16, extended: bool, down: bool) {
    let (scan, extended) = injectable(vk, scan, extended);
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if scan != 0 {
        flags |= KEYEVENTF_SCANCODE;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    let ki = KEYBDINPUT { wVk: VIRTUAL_KEY(vk as u16), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: TAG };
    unsafe { SendInput(&[INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }], size_of::<INPUT>() as i32) };
}

// ---- hooks ----

fn on_mouse(msg: u32, info: &MSLLHOOKSTRUCT) -> bool {
    let high = (info.mouseData >> 16) as u16;
    let event = match msg {
        WM_MOUSEMOVE => {
            // This PC's own mouse takes over from here.
            MOTION.with_borrow_mut(Motion::stop);
            Mouse::Move((info.pt.x, info.pt.y))
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => Mouse::Wheel(high as i16 as i32, msg == WM_MOUSEHWHEEL),
        WM_LBUTTONDOWN => Mouse::Button(0, true),
        WM_LBUTTONUP => Mouse::Button(0, false),
        WM_RBUTTONDOWN => Mouse::Button(1, true),
        WM_RBUTTONUP => Mouse::Button(1, false),
        WM_MBUTTONDOWN => Mouse::Button(2, true),
        WM_MBUTTONUP => Mouse::Button(2, false),
        WM_XBUTTONDOWN | WM_XBUTTONUP => Mouse::Button(if high == 1 { 3 } else { 4 }, msg == WM_XBUTTONDOWN),
        _ => return false,
    };
    with(|core, h| core.mouse(h, event))
}

fn on_key(info: &KBDLLHOOKSTRUCT) -> bool {
    let event = KeyEvent {
        vk: info.vkCode as u8,
        scan: info.scanCode as u16,
        extended: info.flags.contains(LLKHF_EXTENDED),
        down: !info.flags.contains(LLKHF_UP),
    };
    with(|core, h| core.key(h, event))
}

unsafe extern "system" fn mouse_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    let info = &*(l.0 as *const MSLLHOOKSTRUCT);
    if code >= 0 && info.dwExtraInfo != TAG && on_mouse(w.0 as u32, info) {
        return LRESULT(1);
    }
    CallNextHookEx(None, code, w, l)
}

unsafe extern "system" fn key_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    let info = &*(l.0 as *const KBDLLHOOKSTRUCT);
    if code >= 0 && info.dwExtraInfo != TAG && on_key(info) {
        return LRESULT(1);
    }
    CallNextHookEx(None, code, w, l)
}

// ---- window ----

/// A practically invisible topmost window that never takes focus.
pub fn overlay_window(
    class: PCWSTR,
    proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    extra: WINDOW_EX_STYLE,
) -> Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        // Fails harmlessly when the class exists already.
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: instance, lpszClassName: class, ..Default::default() });
        let style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | extra;
        let window = CreateWindowExW(style, class, w!("Glide"), WS_POPUP, 0, 0, 1, 1, None, None, instance, None)?;
        SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA)?;
        Ok(window)
    }
}

pub fn place_overlay(window: HWND, r: Area) {
    unsafe {
        let _ = SetWindowPos(window, HWND_TOPMOST, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            SetCursor(None);
            return LRESULT(1);
        }
        // Some touchpad drivers send these straight to the window under the cursor, past the hook.
        // While another PC is controlled, that is this window.
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = (wp.0 >> 16) as i16 as i32;
            with(|core, h| core.mouse(h, Mouse::Wheel(delta, msg == WM_MOUSEHWHEEL)));
        }
        APP_ACTS => run_acts(window),
        WM_HOTKEY => on_shortcut(window, wp.0),
        APP_GLIDE => {
            TICKING.set(false);
            go(MOTION.with_borrow_mut(|m| m.step(Instant::now())));
            keep_gliding();
        }
        APP_LIFT => with(|core, h| core.drag_lifted(h)),
        APP_QUIT => PostQuitMessage(0),
        WM_TIMER if wp.0 == CATCH_TIMER => {
            if !with(|core, h| core.catch_tick(h)) {
                let _ = KillTimer(window, CATCH_TIMER);
            }
        }
        WM_TIMER if wp.0 == FRONT_TIMER => watch_front(window),
        WM_TIMER => together::watch_screensaver(),
        WM_DISPLAYCHANGE => together::update(is_active()),
        WM_WTSSESSION_CHANGE if wp.0 as u32 == WTS_SESSION_LOCK => {
            with(|core, h| core.locked(h));
            link::broadcast(Msg::Power(Power::Locked));
        }
        WM_ENDSESSION if wp.0 != 0 && lp.0 as u32 & (ENDSESSION_LOGOFF | ENDSESSION_CLOSEAPP) == 0 => {
            link::broadcast(Msg::Power(Power::ShuttingDown));
            together::restore();
            // Windows ends this process as soon as we return.
            std::thread::sleep(Duration::from_millis(300));
        }
        _ => return DefWindowProcW(window, msg, wp, lp),
    }
    LRESULT(0)
}

/// Sets up windows and hooks and runs until `quit`.
pub fn run() -> Result<()> {
    unsafe {
        OleInitialize(None)?;
        let window = overlay_window(w!("GlideWindow"), window_proc, WINDOW_EX_STYLE(0))?;
        WINDOW.store(window.0 as isize, SeqCst);
        together::create_dim_window()?;
        let target: IDropTarget = Catcher.into();
        RegisterDragDrop(window, &target)?;
        if let Err(e) = WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) {
            log!("locking together is off: {e}");
        }
        SetTimer(window, SLOW_TIMER, 2000, None);
        let module = GetModuleHandleW(None)?;
        SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0)?;
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), module, 0)?;
        for event in [EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_DESKTOPSWITCH] {
            SetWinEventHook(event, event, None, Some(front_changed), 0, 0, WINEVENT_OUTOFCONTEXT);
        }
        // An administrator window may be in front already.
        SetTimer(window, FRONT_TIMER, 30, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
        // Give the cursor back everywhere before leaving.
        with(|core, h| core.locked(h));
        run_acts(window);
        together::restore();
        std::thread::sleep(Duration::from_millis(200));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injected_scan_codes_mean_the_same_key() {
        let key = |code: u32| unsafe { MapVirtualKeyW(code, MAPVK_VSC_TO_VK_EX) };
        // What the hook reports for Right Shift is no key at all.
        assert_eq!(key(0xE036), 0);
        assert_eq!(injectable(0xA1, 0x36, true), (0x36, false));
        assert_eq!(key(0x36), 0xA1);
        assert_eq!(injectable(0xA3, 0x1D, true), (0x1D, true));
        assert_eq!(key(0xE01D), 0xA3);
        assert_eq!(injectable(0x13, 0x45, false).0, 0);
    }

    #[test]
    fn injected_positions_hit_the_exact_pixel() {
        for size in [1080, 1366, 4480, 7680] {
            for x in 0..size {
                assert_eq!(normalized(x - 1920, -1920, size) as i64 * size as i64 / 65536, x as i64);
            }
        }
    }
}
