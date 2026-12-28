//! Tray icon, settings window and pairing window, in plain Win32 on one thread.

use crate::icon::BLUE;
use crate::{guard, input, install, link, log, service, update};
use std::cell::{Cell, RefCell};
use windows::core::{w, Error, Result, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::ApplicationInstallationAndServicing::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, SetFocus};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

mod keys;
mod layout;
mod pair;
mod window;

const TRAY_CLASS: PCWSTR = w!("GlideTray");
const APP_TRAY: u32 = WM_APP;
const APP_OPEN: u32 = WM_APP + 1;
/// Pairing finished; lparam is a boxed `Result<name, problem>`.
const APP_JOINED: u32 = WM_APP + 2;

const APP_EXIT: u32 = WM_APP + 3;
// Shared by the windows. Colors are 0x00BBGGRR.
const ACCENT: COLORREF = COLORREF(0xED802F);
const DIM_TEXT: COLORREF = COLORREF(0x70655C);
const PANEL: COLORREF = COLORREF(0xF9F7F6);
const PRESSED: COLORREF = COLORREF(0xC0621C);

/// Texts with these ids are drawn in grey.
const ID_HINT: i32 = -2;
const ID_CODE: i32 = 200;
const ID_NEW_CODE: i32 = 201;
/// Buttons drawn by `draw_button`: entries of the side bar, and from here on blue ones.
const ID_NAV: i32 = 400;
const ID_PRIMARY: i32 = 500;

thread_local! {
    static PAIRING: Cell<HWND> = Cell::default();
    static TASKBAR_CREATED: Cell<u32> = Cell::default();
    static STATUS: RefCell<String> = RefCell::default();
}

// ---- small Win32 helpers ----

// Missing from the windows crate; values from winuser.h and winbase.h.
const SS_CENTER: u32 = 0x1;
const SS_NOPREFIX: u32 = 0x80;
const SS_CENTERIMAGE: u32 = 0x200;
const ASSEMBLY_DIRECTORY_VALID: u32 = 0x4;
const RESOURCE_NAME_VALID: u32 = 0x8;

fn instance() -> HINSTANCE {
    unsafe { GetModuleHandleW(None) }.unwrap_or_default().into()
}

unsafe fn text_of(window: HWND) -> String {
    let mut buffer = vec![0u16; GetWindowTextLengthW(window) as usize + 1];
    let length = GetWindowTextW(window, &mut buffer) as usize;
    String::from_utf16_lossy(&buffer[..length])
}

/// Leaves unchanged text alone, which avoids flicker.
unsafe fn set_text(window: HWND, text: &str) {
    if text_of(window) != text {
        let _ = SetWindowTextW(window, &HSTRING::from(text));
    }
}

unsafe fn item(window: HWND, id: i32) -> HWND {
    GetDlgItem(window, id).unwrap_or_default()
}

/// Places child controls, in pixels of a 96 DPI screen.
struct Builder {
    window: HWND,
    dpi: i32,
    font: HFONT,
    heading: HFONT,
    title: HFONT,
    code: HFONT,
}

impl Builder {
    unsafe fn new(window: HWND) -> Builder {
        let dpi = GetDpiForWindow(window);
        let mut metrics = NONCLIENTMETRICSW { cbSize: size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
        let _ = SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS.0, metrics.cbSize, Some(&mut metrics as *mut _ as *mut _), 0, dpi);
        // shortcut: fonts live until the program ends, a few handles per opened window. Free them if windows open often.
        let font = |height: i32, weight: i32| {
            let mut font = metrics.lfMessageFont;
            (font.lfHeight, font.lfWeight) = (-height * dpi as i32 / 96, weight);
            CreateFontIndirectW(&font)
        };
        Builder { window, dpi: dpi as i32, font: font(15, 400), heading: font(16, 600), title: font(24, 600), code: font(52, 600) }
    }

    fn px(&self, value: i32) -> i32 {
        value * self.dpi / 96
    }

    unsafe fn add(&self, class: PCWSTR, text: &str, style: u32, id: i32, (x, y, w, h): (i32, i32, i32, i32)) -> HWND {
        let edge = if class == WC_EDITW { WS_EX_CLIENTEDGE } else { WINDOW_EX_STYLE(0) };
        let style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style);
        let (x, y, w, h) = (self.px(x), self.px(y), self.px(w), self.px(h));
        let control = CreateWindowExW(edge, class, &HSTRING::from(text), style, x, y, w, h, self.window, HMENU(id as isize as *mut _), instance(), None)
            .unwrap_or_default();
        SendMessageW(control, WM_SETFONT, WPARAM(self.font.0 as usize), LPARAM(1));
        control
    }

    unsafe fn label(&self, text: &str, at: (i32, i32, i32, i32)) -> HWND {
        self.add(WC_STATICW, text, 0, -1, at)
    }

    unsafe fn styled(&self, font: HFONT, text: &str, id: i32, at: (i32, i32, i32, i32)) -> HWND {
        let control = self.add(WC_STATICW, text, SS_NOPREFIX, id, at);
        SendMessageW(control, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
        control
    }

    unsafe fn hint(&self, text: &str, at: (i32, i32, i32, i32)) -> HWND {
        self.add(WC_STATICW, text, SS_NOPREFIX, ID_HINT, at)
    }

    /// The main thing to do in a window, in blue.
    unsafe fn primary(&self, text: &str, id: i32, at: (i32, i32, i32, i32)) -> HWND {
        self.button(text, BS_OWNERDRAW, id, at)
    }

    unsafe fn button(&self, text: &str, style: i32, id: i32, at: (i32, i32, i32, i32)) -> HWND {
        self.add(WC_BUTTONW, text, WS_TABSTOP.0 | style as u32, id, at)
    }

    unsafe fn edit(&self, id: i32, at: (i32, i32, i32, i32)) -> HWND {
        self.add(WC_EDITW, "", WS_TABSTOP.0 | ES_AUTOHSCROLL as u32, id, at)
    }

    /// Sizes the window around its content and shows it centred.
    unsafe fn show(&self, width: i32, height: i32) {
        let mut r = RECT { right: self.px(width), bottom: self.px(height), ..Default::default() };
        let style = WINDOW_STYLE(GetWindowLongW(self.window, GWL_STYLE) as u32);
        let _ = AdjustWindowRectExForDpi(&mut r, style, false, WINDOW_EX_STYLE(0), self.dpi as u32);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(MonitorFromWindow(self.window, MONITOR_DEFAULTTOPRIMARY), &mut info);
        let (w, h, area) = (r.right - r.left, r.bottom - r.top, info.rcWork);
        let (x, y) = ((area.left + area.right - w) / 2, (area.top + area.bottom - h) / 2);
        let _ = SetWindowPos(self.window, None, x, y, w, h, SWP_NOZORDER);
        let _ = ShowWindow(self.window, SW_SHOW);
        let _ = SetForegroundWindow(self.window);
    }
}

unsafe fn open_window(class: PCWSTR, title: PCWSTR, proc: WNDPROC) -> Result<HWND> {
    // Fails harmlessly when the class exists already.
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: proc,
        hInstance: instance(),
        lpszClassName: class,
        hCursor: LoadCursorW(None, IDC_ARROW)?,
        hbrBackground: GetSysColorBrush(COLOR_WINDOW),
        hIcon: icon(BLUE)?,
        ..Default::default()
    });
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    CreateWindowExW(WINDOW_EX_STYLE(0), class, title, style, 0, 0, 100, 100, None, None, instance(), None)
}

/// Draws the buttons that are not plain Windows ones.
unsafe fn draw_button(d: &DRAWITEMSTRUCT, chosen: bool) {
    let id = d.CtlID as i32;
    let has = |state: ODS_FLAGS| d.itemState.0 & state.0 != 0;
    let mut r = d.rcItem;
    let fill = |r: &RECT, color: COLORREF| {
        let brush = CreateSolidBrush(color);
        FillRect(d.hDC, r, brush);
        let _ = DeleteObject(brush);
    };
    SetBkMode(d.hDC, TRANSPARENT);
    let format = if id < ID_PRIMARY {
        fill(&r, if chosen { COLORREF(0xFFFFFF) } else { PANEL });
        if chosen {
            fill(&RECT { right: r.left + (r.bottom - r.top) / 10, ..r }, ACCENT);
        }
        SetTextColor(d.hDC, COLORREF(0x2A211B));
        r.left += (r.bottom - r.top) / 2;
        DT_LEFT
    } else {
        fill(&r, if has(ODS_DISABLED) { COLORREF(0xCAC0B9) } else if has(ODS_SELECTED) { PRESSED } else { ACCENT });
        SetTextColor(d.hDC, COLORREF(0xFFFFFF));
        DT_CENTER
    };
    let mut text: Vec<u16> = text_of(d.hwndItem).encode_utf16().collect();
    DrawTextW(d.hDC, &mut text, &mut r, format | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
    if has(ODS_FOCUS) && !has(ODS_NOFOCUSRECT) {
        let mut r = d.rcItem;
        let _ = InflateRect(&mut r, -3, -3);
        let _ = DrawFocusRect(d.hDC, &r);
    }
}

/// Text on white, grey for hints.
unsafe fn label_colors(wp: WPARAM, lp: LPARAM) -> LRESULT {
    let dc = HDC(wp.0 as *mut _);
    SetBkColor(dc, COLORREF(0xFFFFFF));
    SetTextColor(dc, if GetDlgCtrlID(HWND(lp.0 as *mut _)) == ID_HINT { DIM_TEXT } else { COLORREF(0x2A211B) });
    LRESULT(GetStockObject(WHITE_BRUSH).0 as isize)
}

unsafe fn message(owner: HWND, text: &str, icon: MESSAGEBOX_STYLE) {
    MessageBoxW(owner, &HSTRING::from(text), w!("Glide"), MB_OK | icon);
}

/// For problems that keep Glide from starting.
pub fn error(text: &str) {
    unsafe { message(HWND::default(), text, MB_ICONERROR) }
}

pub fn inform(text: &str) {
    unsafe { message(HWND::default(), text, MB_ICONINFORMATION) }
}

pub fn ask(question: &str) -> bool {
    unsafe { MessageBoxW(None, &HSTRING::from(question), w!("Glide"), MB_YESNO | MB_ICONQUESTION) == IDYES }
}

/// Ends the copy that is already running, if any, and waits for it.
pub fn stop_running(identity: &HSTRING) {
    unsafe {
        if let Ok(window) = FindWindowW(TRAY_CLASS, identity) {
            let mut process = 0;
            GetWindowThreadProcessId(window, Some(&mut process));
            let _ = PostMessageW(window, APP_EXIT, WPARAM(0), LPARAM(0));
            install::wait_for(process);
        }
    }
}

/// Asks the copy that is already running to show its settings.
pub fn show_running(identity: &HSTRING) {
    unsafe {
        if let Ok(window) = FindWindowW(TRAY_CLASS, identity) {
            let mut process = 0;
            GetWindowThreadProcessId(window, Some(&mut process));
            let _ = AllowSetForegroundWindow(process);
            let _ = PostMessageW(window, APP_OPEN, WPARAM(0), LPARAM(0));
        }
    }
}

// ---- tray icon ----

const GREY: u32 = 0xFF8A8F98;
const AMBER: u32 = 0xFFE59A17;

fn icon(color: u32) -> Result<HICON> {
    let pixels = crate::icon::pixels(32, color);
    let mut mask = [0u8; 32 * 4];
    for (i, _) in pixels.iter().enumerate().filter(|(_, p)| **p == 0) {
        mask[i / 8] |= 0x80 >> (i % 8);
    }
    unsafe { CreateIcon(instance(), 32, 32, 1, 32, mask.as_ptr(), pixels.as_ptr().cast()) }
}

fn status() -> String {
    let peers = input::reachable();
    match (input::paused(), peers.is_empty()) {
        (_, true) => "No other PC connected".into(),
        (true, _) => format!("Paused. Connected to {}", peers.join(", ")),
        _ => format!("Connected to {}", peers.join(", ")),
    }
}

unsafe fn update_tray(window: HWND, action: NOTIFY_ICON_MESSAGE) -> bool {
    let status = status();
    let color = match (input::paused(), input::reachable().is_empty()) {
        (true, _) => AMBER,
        (_, true) => GREY,
        _ => BLUE,
    };
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: APP_TRAY,
        hIcon: icon(color).unwrap_or_default(),
        ..Default::default()
    };
    let tip = data.szTip.len() - 1;
    for (to, from) in data.szTip[..tip].iter_mut().zip(format!("Glide\n{status}").encode_utf16()) {
        *to = from;
    }
    let done = Shell_NotifyIconW(action, &data).as_bool();
    let _ = DestroyIcon(data.hIcon);
    done
}

/// Tells the user once that an update waits. Clicking the message installs it.
unsafe fn announce_update(window: HWND) {
    thread_local! {
        static ANNOUNCED: RefCell<Option<String>> = const { RefCell::new(None) };
    }
    let Some(version) = update::available().filter(|v| ANNOUNCED.with_borrow(|a| a.as_ref() != Some(v))) else { return };
    if update::automatic() {
        return;
    }
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_INFO,
        ..Default::default()
    };
    let put = |to: &mut [u16], text: &str| to.iter_mut().zip(text.encode_utf16()).for_each(|(to, from)| *to = from);
    put(&mut data.szInfoTitle, &format!("Glide {version} is ready"));
    put(&mut data.szInfo, "Click here to update this PC.");
    if Shell_NotifyIconW(NIM_MODIFY, &data).as_bool() {
        ANNOUNCED.set(Some(version));
    }
}

fn update_now() {
    std::thread::spawn(|| {
        if let Err(e) = update::apply() {
            error(&format!("Glide was not updated: {e}"));
        }
    });
}

fn install_now() {
    std::thread::spawn(|| {
        if let Err(e) = install::install_and_switch() {
            error(&format!("Glide was not installed: {e}"));
        }
    });
}

/// Its service needs a program file that only administrators can change, so Glide must be installed.
fn allow_protected() {
    std::thread::spawn(|| {
        if !install::installed() {
            return inform("Install Glide on this PC first. The button is under My PCs.");
        }
        if let Err(e) = install::run_elevated("--protected") {
            log!("protected screens: {e}");
        }
    });
}

/// What to check when PCs do not find each other.
fn connection_guide() {
    std::thread::spawn(|| {
        let open = ask(
            "Check this on both PCs:\n\n\
             1.  The PC is on and Glide is open.\n\n\
             2.  Both PCs use the same Wi-Fi or network. Guest Wi-Fi often keeps PCs apart.\n\n\
             3.  Windows treats the network as Private. On a Public network it blocks your other PCs:\n\
             \u{2022}  Open Settings > Network & Internet.\n\
             \u{2022}  Click Properties at the network you are connected to.\n\
             \u{2022}  Under Network profile, choose Private.\n\n\
             Choose Private only on a network you trust, such as at home or in the office, never in a caf\u{e9} or hotel.\n\n\
             PCs you added before then connect by themselves within a few seconds.\n\n\
             Open the Windows network settings now?",
        );
        if open {
            unsafe { ShellExecuteW(None, w!("open"), w!("ms-settings:network-status"), None, None, SW_SHOWNORMAL) };
        }
    });
}

unsafe fn open_log() {
    ShellExecuteW(None, w!("open"), &HSTRING::from(log::path().as_path()), None, None, SW_SHOWNORMAL);
}

unsafe fn show_menu(window: HWND) -> Result<()> {
    let menu = CreatePopupMenu()?;
    let add = |id: usize, text: &str, flags| AppendMenuW(menu, flags, id, &HSTRING::from(text));
    add(0, &status(), MF_GRAYED)?;
    add(0, "", MF_SEPARATOR)?;
    if let Some(version) = update::available() {
        add(6, &format!("Update to {version}…"), MF_STRING)?;
        add(0, "", MF_SEPARATOR)?;
    }
    let peers = input::reachable();
    let guards = guard::peers();
    for (i, peer) in peers.iter().enumerate() {
        add(100 + i, &format!("Use {}", peer.replace('&', "&&")), MF_STRING)?;
    }
    if !peers.is_empty() {
        for (i, peer) in guards.iter().enumerate() {
            add(200 + i, &format!("Ctrl+Alt+Del on {}", peer.replace('&', "&&")), MF_STRING)?;
        }
        add(0, "", MF_SEPARATOR)?;
    }
    add(1, "Open Glide", MF_STRING)?;
    add(2, "Add a PC…", MF_STRING)?;
    add(3, "Keep the mouse on this PC", if input::paused() { MF_CHECKED } else { MF_STRING })?;
    add(7, "Check for updates", MF_STRING)?;
    add(0, "", MF_SEPARATOR)?;
    add(5, "Exit", MF_STRING)?;
    SetMenuDefaultItem(menu, 1, 0)?;
    let mut at = POINT::default();
    GetCursorPos(&mut at)?;
    // Without this the menu stays open when the user clicks elsewhere.
    let _ = SetForegroundWindow(window);
    let choice = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, at.x, at.y, 0, window, None).0 as usize;
    DestroyMenu(menu)?;
    match choice {
        1 => window::open()?,
        2 => pair::open()?,
        3 => input::toggle_pause(),
        5 => input::quit(),
        6 => update_now(),
        7 => window::check_updates()?,
        n if n >= 200 => input::secure_attention(&guards[n - 200]),
        n if n >= 100 => input::jump(&peers[n - 100]),
        _ => {}
    }
    update_tray(window, NIM_MODIFY);
    Ok(())
}

unsafe extern "system" fn tray_proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let result = match msg {
        APP_TRAY if lp.0 as u32 == WM_RBUTTONUP => show_menu(window),
        APP_TRAY if lp.0 as u32 == WM_LBUTTONUP => window::open(),
        APP_TRAY if lp.0 as u32 == NIN_BALLOONUSERCLICK => {
            update_now();
            Ok(())
        }
        APP_OPEN => window::open(),
        APP_EXIT => {
            input::quit();
            Ok(())
        }
        WM_TIMER => {
            let now = status();
            // At sign-in the taskbar may not be ready for the first attempt, so failures repeat.
            if STATUS.with_borrow(|s| *s != now) && (update_tray(window, NIM_MODIFY) || update_tray(window, NIM_ADD)) {
                STATUS.set(now);
            }
            announce_update(window);
            Ok(())
        }
        WM_DESTROY => {
            update_tray(window, NIM_DELETE);
            Ok(())
        }
        // Explorer restarted and lost the icon.
        _ if msg != 0 && msg == TASKBAR_CREATED.get() => {
            update_tray(window, NIM_ADD);
            Ok(())
        }
        _ => return DefWindowProcW(window, msg, wp, lp),
    };
    if let Err(e) = result {
        log!("window problem: {e}");
    }
    LRESULT(0)
}
/// Without a manifest, controls look like Windows 95. Borrow the one inside shell32.
unsafe fn modern_controls() {
    let mut folder = [0u16; 260];
    GetSystemDirectoryW(Some(&mut folder));
    let context = ACTCTXW {
        cbSize: size_of::<ACTCTXW>() as u32,
        dwFlags: RESOURCE_NAME_VALID | ASSEMBLY_DIRECTORY_VALID,
        lpSource: w!("shell32.dll"),
        lpAssemblyDirectory: PCWSTR(folder.as_ptr()),
        lpResourceName: PCWSTR(124 as *const u16),
        ..Default::default()
    };
    let mut cookie = 0;
    if let Ok(context) = CreateActCtxW(&context) {
        let _ = ActivateActCtx(context, &mut cookie);
    }
    let _ = LoadLibraryW(w!("comctl32.dll"));
}

// ---- protected screens window, as administrator ----

const ID_FORBID: i32 = 300;
const ID_ALLOW: i32 = ID_PRIMARY;

unsafe extern "system" fn protected_proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND if (wp.0 & 0xFFFF) as i32 == IDCANCEL.0 => {
            let _ = DestroyWindow(window);
        }
        WM_COMMAND if (wp.0 & 0xFFFF) as i32 == ID_FORBID => {
            match service::forbid() {
                Ok(()) => message(window, "Protected screens can no longer be controlled from other PCs.", MB_ICONINFORMATION),
                Err(e) => message(window, &format!("This could not be turned off: {e}"), MB_ICONERROR),
            }
            let _ = DestroyWindow(window);
        }
        WM_COMMAND if (wp.0 & 0xFFFF) as i32 == ID_ALLOW => {
            let _ = EnableWindow(item(window, ID_ALLOW), false);
            allow_one(window);
        }
        APP_JOINED => {
            let taken = lp.0 == 1;
            set_text(item(window, ID_CODE), if taken { "Done" } else { "" });
            set_text(item(window, ID_HINT), if taken { "The other PC can now control these screens." } else { "That code no longer works. Click Show a code again." });
            let _ = EnableWindow(item(window, ID_ALLOW), true);
        }
        WM_CTLCOLORSTATIC => return label_colors(wp, lp),
        WM_DRAWITEM => draw_button(&*(lp.0 as *const DRAWITEMSTRUCT), false),
        WM_DESTROY => PostQuitMessage(0),
        _ => return DefWindowProcW(window, msg, wp, lp),
    }
    LRESULT(0)
}

/// Turns the service on and shows a code for one PC.
unsafe fn allow_one(window: HWND) {
    let key = match service::allow() {
        Ok(key) => key,
        Err(e) => {
            let _ = EnableWindow(item(window, ID_ALLOW), true);
            return message(window, &format!("This could not be turned on: {e}"), MB_ICONERROR);
        }
    };
    let code = format!("{:08}", crate::random_u64() % 100_000_000);
    set_text(item(window, ID_CODE), &format!("{} {}", &code[..4], &code[4..]));
    set_text(item(window, ID_HINT), "Waiting for the other PC\u{2026}");
    let target = window.0 as isize;
    std::thread::spawn(move || {
        let taken = guard::offer(code, key).is_ok();
        let _ = PostMessageW(HWND(target as *mut _), APP_JOINED, WPARAM(0), LPARAM(taken as isize));
    });
}

pub fn protected_window() -> Result<()> {
    unsafe {
        modern_controls();
        let window = open_window(w!("GlideProtected"), w!("Glide"), Some(protected_proc))?;
        let b = Builder::new(window);
        b.styled(b.title, "Sign-in and administrator screens", -1, (24, 18, 480, 34));
        b.label(
            "Windows keeps these screens away from normal programs. You can let another PC control them too. \
             That PC can then do anything on this one, so allow only a PC you trust. \
             It also lets your mouse leave this PC while Task Manager or another administrator window is open, \
             and Glide installs its updates by itself while nobody uses this PC.\n\n\
             1.  Click Show a code.\n\
             2.  On the other PC click Add a PC, then \u{201c}Type a code\u{201d}, and type it.",
            (24, 60, 480, 180),
        );
        b.primary("Show a code", ID_ALLOW, (24, 250, 130, 36));
        b.styled(b.code, "", ID_CODE, (176, 238, 330, 62));
        b.hint("", (24, 304, 480, 22));
        let stop = b.button("Stop allowing", BS_PUSHBUTTON, ID_FORBID, (24, 338, 130, 30));
        let _ = EnableWindow(stop, service::exists());
        b.button("Close", BS_PUSHBUTTON, IDCANCEL.0, (414, 338, 90, 30));
        b.show(528, 386);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(window, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}

/// Shows the tray icon until the program ends.
pub fn run(identity: &HSTRING, open: bool) -> Result<()> {
    unsafe {
        modern_controls();
        TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(tray_proc), hInstance: instance(), lpszClassName: TRAY_CLASS, ..Default::default() });
        let tray = CreateWindowExW(WS_EX_TOOLWINDOW, TRAY_CLASS, identity, WS_POPUP, 0, 0, 0, 0, None, None, instance(), None)?;
        TRAY.store(tray.0 as isize, std::sync::atomic::Ordering::SeqCst);
        SetTimer(tray, 1, 1000, None);
        SendMessageW(tray, WM_TIMER, WPARAM(1), LPARAM(0));
        if open {
            window::open()?;
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let dialogs = [window::handle(), PAIRING.get()];
            if !dialogs.iter().any(|d| !d.is_invalid() && IsDialogMessageW(*d, &msg).as_bool()) {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    Err(Error::from_win32())
}

static TRAY: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Takes the icon away; Windows would otherwise leave it until the mouse passes over it.
pub fn remove_icon() {
    let window = HWND(TRAY.load(std::sync::atomic::Ordering::SeqCst) as *mut _);
    if !window.is_invalid() {
        unsafe { update_tray(window, NIM_DELETE) };
    }
}

