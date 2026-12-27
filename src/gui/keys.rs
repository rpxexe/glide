//! A box that records a keyboard shortcut when it is pressed.

use super::{instance, text_of, ACCENT, DIM_TEXT};
use crate::{input, settings};
use std::cell::{Cell, RefCell};
use windows::core::{w, PCWSTR, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const CLASS: PCWSTR = w!("GlideKeys");
/// Notification code sent to the parent.
pub const CHANGED: u32 = 1;

thread_local! {
    static FONT: Cell<HFONT> = Cell::default();
    /// Why the last keys in the focused box were not taken.
    static REFUSED: RefCell<String> = RefCell::default();
}

pub unsafe fn register() {
    RegisterClassW(&WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(proc),
        hInstance: instance(),
        lpszClassName: CLASS,
        hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
        ..Default::default()
    });
}

unsafe fn paint(window: HWND, dc: HDC) {
    let mut r = RECT::default();
    let _ = GetClientRect(window, &mut r);
    let focused = GetFocus() == window;
    let pen = CreatePen(PS_SOLID, if focused { 2 } else { 1 }, if focused { ACCENT } else { COLORREF(0xA8A099) });
    let (old_pen, old_brush) = (SelectObject(dc, pen), SelectObject(dc, GetStockObject(WHITE_BRUSH)));
    let old_font = SelectObject(dc, FONT.get());
    let _ = Rectangle(dc, r.left, r.top, r.right, r.bottom);
    let refused = REFUSED.with_borrow(String::clone);
    let (text, color) = match text_of(window) {
        _ if focused && !refused.is_empty() => (refused, COLORREF(0x2B2BC4)),
        keys if !keys.is_empty() => (keys.replace('+', " + "), COLORREF(0x2A211B)),
        _ if focused => ("Press the keys now".into(), DIM_TEXT),
        _ => ("None".into(), DIM_TEXT),
    };
    SetBkMode(dc, TRANSPARENT);
    SetTextColor(dc, color);
    r.left += 8;
    let mut text: Vec<u16> = text.encode_utf16().collect();
    DrawTextW(dc, &mut text, &mut r, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
    SelectObject(dc, old_font);
    SelectObject(dc, old_brush);
    SelectObject(dc, old_pen);
    let _ = DeleteObject(pen);
}

unsafe fn pressed(window: HWND, vk: u8) {
    let held = |key: VIRTUAL_KEY| GetKeyState(key.0 as i32) < 0;
    let mods = settings::Mods { ctrl: held(VK_CONTROL), alt: held(VK_MENU), shift: held(VK_SHIFT), win: held(VK_LWIN) || held(VK_RWIN) };
    // Modifiers alone: the key is still to come.
    if [0x10, 0x11, 0x12, 0x5B, 0x5C].contains(&vk) {
        return;
    }
    let clear = mods == settings::Mods::default() && [VK_DELETE.0, VK_BACK.0].contains(&(vk as u16));
    let keys = if clear { Ok(String::new()) } else { settings::keys_text(mods, vk) };
    match keys {
        Ok(keys) => {
            REFUSED.set(String::new());
            let _ = SetWindowTextW(window, &HSTRING::from(keys));
            let id = GetDlgCtrlID(window) as usize;
            SendMessageW(GetParent(window).unwrap_or_default(), WM_COMMAND, WPARAM(id | (CHANGED as usize) << 16), LPARAM(window.0 as isize));
        }
        Err(problem) => REFUSED.set(problem.into()),
    }
}

unsafe extern "system" fn proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let _ = SetFocus(window);
        }
        WM_SETFOCUS | WM_KILLFOCUS => {
            // Existing shortcuts would otherwise act instead of being recorded.
            input::set_recording(msg == WM_SETFOCUS);
            REFUSED.set(String::new());
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => pressed(window, wp.0 as u8),
        WM_KEYUP | WM_SYSKEYUP | WM_SYSCHAR | WM_CHAR => return LRESULT(0),
        WM_GETDLGCODE => {
            // Everything but Tab, which goes on to the next box.
            let tab = lp.0 != 0 && (*(lp.0 as *const MSG)).wParam.0 == VK_TAB.0 as usize;
            return LRESULT(if tab { 0 } else { DLGC_WANTALLKEYS as isize });
        }
        WM_SETFONT => {
            FONT.set(HFONT(wp.0 as *mut _));
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PRINTCLIENT => {
            paint(window, HDC(wp.0 as *mut _));
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(window, &mut ps);
            paint(window, dc);
            let _ = EndPaint(window, &ps);
            return LRESULT(0);
        }
        _ => return DefWindowProcW(window, msg, wp, lp),
    }
    let _ = InvalidateRect(window, None, true);
    LRESULT(0)
}
