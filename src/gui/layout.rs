//! The picture of the PCs in the settings window. PCs are dragged to the side where they stand.

use super::{instance, set_text};
use crate::settings::{self, Settings};
use crate::input;
use std::cell::{Cell, RefCell};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const CLASS: PCWSTR = w!("GlideLayout");
pub const WIDTH: i32 = 500;
pub const HEIGHT: i32 = 212;

// One screen, in pixels of a 96 DPI display, and the middle of the cross.
const SCREEN: (i32, i32) = (96, 54);
const CELL: (i32, i32) = (108, 68);
const MIDDLE: (i32, i32) = (170, 102);
/// Left end of the shelf for PCs that stand nowhere yet.
const SHELF: i32 = 352;

const NAMES: [&str; 4] = ["left", "right", "above", "below"];
const STEP: [(i32, i32); 4] = [(-1, 0), (1, 0), (0, -1), (0, 1)];

#[derive(Default)]
struct Layout {
    /// Left, right, above, below; as in `Settings::edges`.
    sides: [String; 4],
    /// Every PC the window has seen, so one taken off a side stays available.
    known: Vec<String>,
    /// PC the keyboard moves.
    selected: String,
    /// The PC being dragged, where it was gripped, and where the mouse is.
    drag: Option<(String, (i32, i32), (i32, i32))>,
}

thread_local! {
    static FONT: Cell<HFONT> = Cell::default();
    static LAYOUT: RefCell<Layout> = RefCell::default();
}

/// What dropping at a point means.
#[derive(PartialEq, Debug)]
enum Target {
    Side(usize),
    Shelf,
    /// On this PC itself: put it back.
    Nothing,
}

fn target((x, y): (i32, i32)) -> Target {
    if x >= SHELF - 8 {
        return Target::Shelf;
    }
    let (dx, dy) = (x - MIDDLE.0, y - MIDDLE.1);
    if dx.abs() < SCREEN.0 / 2 && dy.abs() < SCREEN.1 / 2 {
        return Target::Nothing;
    }
    // Compared in cells, so the diagonals between the four sides divide the area.
    if dx.abs() * CELL.1 > dy.abs() * CELL.0 {
        Target::Side((dx > 0) as usize)
    } else {
        Target::Side(2 + (dy > 0) as usize)
    }
}

impl Layout {
    fn shelf(&self) -> Vec<&String> {
        self.known.iter().filter(|n| !self.sides.contains(n)).collect()
    }

    /// Moves a PC. One that was there already takes the old place.
    fn place(&mut self, name: &str, to: Option<usize>) {
        let from = self.sides.iter().position(|s| s == name);
        let other = to.map(|to| std::mem::replace(&mut self.sides[to], name.into()));
        if let Some(from) = from.filter(|f| Some(*f) != to) {
            self.sides[from] = other.unwrap_or_default();
        }
    }

    fn learn(&mut self, names: impl IntoIterator<Item = String>) {
        self.known.extend(names.into_iter().filter(|n| !n.is_empty()));
        self.known.sort();
        self.known.dedup();
    }

    /// Middle of a PC's screen.
    fn spot(&self, name: &str) -> Option<(i32, i32)> {
        if let Some(side) = self.sides.iter().position(|s| s == name) {
            return Some(middle(side));
        }
        let index = self.shelf().iter().position(|n| *n == name)? as i32;
        // shortcut: the shelf shows three PCs, the rest appear as those get placed. Scroll it if groups grow.
        (index < 3).then_some((SHELF + 74, 56 + index * 60))
    }

    fn at(&self, (x, y): (i32, i32)) -> Option<(String, (i32, i32))> {
        self.known.iter().find_map(|name| {
            let (cx, cy) = self.spot(name)?;
            let hit = (x - cx).abs() <= SCREEN.0 / 2 && (y - cy).abs() <= SCREEN.1 / 2;
            hit.then(|| (name.clone(), (x - cx, y - cy)))
        })
    }

    /// The layout in words, for screen readers.
    fn describe(&self) -> String {
        let placed = self.sides.iter().zip(NAMES).filter(|(n, _)| !n.is_empty()).map(|(n, side)| format!("{n} {side}"));
        let free = self.shelf().into_iter().map(|n| format!("{n} not placed"));
        let all: Vec<_> = placed.chain(free).collect();
        if all.is_empty() { "No other PC".into() } else { all.join(", ") }
    }
}

fn middle(side: usize) -> (i32, i32) {
    (MIDDLE.0 + STEP[side].0 * CELL.0, MIDDLE.1 + STEP[side].1 * CELL.1)
}

// ---- for the settings window ----

pub fn fill(s: &Settings) {
    let mut layout = Layout { sides: s.edges().map(String::clone), ..Default::default() };
    layout.learn(layout.sides.clone());
    layout.learn(input::reachable());
    layout.selected = layout.known.first().cloned().unwrap_or_default();
    LAYOUT.set(layout);
}

pub fn side(side: usize) -> String {
    LAYOUT.with_borrow(|l| l.sides[side].clone())
}

pub fn set_side(side: usize, name: &str) {
    LAYOUT.with_borrow_mut(|l| {
        l.sides[side] = name.into();
        l.learn([name.to_string()]);
    });
}

pub unsafe fn refresh(window: HWND) {
    LAYOUT.with_borrow_mut(|l| {
        l.learn(input::reachable());
        if l.selected.is_empty() {
            l.selected = l.known.first().cloned().unwrap_or_default();
        }
    });
    redraw(window);
}

pub fn known() -> Vec<String> {
    LAYOUT.with_borrow(|l| l.known.clone())
}

/// Tells the main window that the user moved a PC.
unsafe fn moved(window: HWND) {
    let id = GetDlgCtrlID(window) as usize;
    SendMessageW(GetParent(window).unwrap_or_default(), WM_COMMAND, WPARAM(id), LPARAM(window.0 as isize));
}

unsafe fn redraw(window: HWND) {
    let words = LAYOUT.with_borrow(Layout::describe);
    set_text(window, &words);
    let _ = InvalidateRect(window, None, false);
}

pub unsafe fn register() {
    // Fails harmlessly when the class exists already.
    RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: instance(), lpszClassName: CLASS, ..Default::default() });
}

// ---- drawing ----

const fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
    COLORREF(r | g << 8 | b << 16)
}

const CONNECTED: COLORREF = rgb(0x2F, 0x80, 0xED);
const AWAY: COLORREF = rgb(0x8A, 0x8F, 0x98);
const THIS: COLORREF = rgb(0x2B, 0x34, 0x40);
const PALE: COLORREF = rgb(0xB9, 0xC0, 0xCA);
const TINT: COLORREF = rgb(0xE6, 0xF0, 0xFD);
const WHITE: COLORREF = rgb(255, 255, 255);

struct Canvas {
    dc: HDC,
    dpi: i32,
}

impl Canvas {
    fn px(&self, value: i32) -> i32 {
        value * self.dpi / 96
    }

    unsafe fn shape(&self, (cx, cy): (i32, i32), (w, h): (i32, i32), round: i32, fill: COLORREF, line: COLORREF, style: PEN_STYLE) {
        let (brush, pen) = (CreateSolidBrush(fill), CreatePen(style, 1, line));
        let (old_brush, old_pen) = (SelectObject(self.dc, brush), SelectObject(self.dc, pen));
        SetBkColor(self.dc, fill);
        let (l, t) = (self.px(cx - w / 2), self.px(cy - h / 2));
        let _ = RoundRect(self.dc, l, t, l + self.px(w), t + self.px(h), self.px(round), self.px(round));
        SelectObject(self.dc, old_brush);
        SelectObject(self.dc, old_pen);
        let _ = DeleteObject(brush);
        let _ = DeleteObject(pen);
    }

    unsafe fn text(&self, text: &str, (cx, cy): (i32, i32), (w, h): (i32, i32), color: COLORREF, format: DRAW_TEXT_FORMAT) {
        // Windows crashes on an empty text with an ellipsis.
        if text.is_empty() {
            return;
        }
        SetTextColor(self.dc, color);
        let (l, t) = (self.px(cx - w / 2), self.px(cy - h / 2));
        let mut r = RECT { left: l, top: t, right: l + self.px(w), bottom: t + self.px(h) };
        let mut text: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(self.dc, &mut text, &mut r, format | DT_NOPREFIX);
    }

    unsafe fn screen(&self, (cx, cy): (i32, i32), name: &str, note: &str, color: COLORREF) {
        let line = DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS;
        self.shape((cx, cy + 21), (10, 10), 0, color, color, PS_SOLID);
        self.shape((cx, cy + 26), (34, 4), 2, color, color, PS_SOLID);
        self.shape((cx, cy - 4), (SCREEN.0, SCREEN.1 - 8), 8, color, color, PS_SOLID);
        self.text(name, (cx, cy - if note.is_empty() { 4 } else { 11 }), (SCREEN.0 - 10, 18), WHITE, line);
        self.text(note, (cx, cy + 5), (SCREEN.0 - 10, 16), WHITE, line);
    }
}

unsafe fn paint(window: HWND, canvas: &Canvas, layout: &Layout) {
    let mut all = RECT::default();
    let _ = GetClientRect(window, &mut all);
    FillRect(canvas.dc, &all, GetSysColorBrush(COLOR_WINDOW));
    SetBkMode(canvas.dc, TRANSPARENT);
    let aim = layout.drag.as_ref().map(|(_, _, at)| target(*at));
    let reachable = input::reachable();
    for side in 0..4 {
        let fill = if aim == Some(Target::Side(side)) { TINT } else { WHITE };
        let line = if aim == Some(Target::Side(side)) { CONNECTED } else { PALE };
        canvas.shape(middle(side), (SCREEN.0 + 4, SCREEN.1 + 4), 8, fill, line, PS_DOT);
        if layout.sides[side].is_empty() {
            canvas.text(NAMES[side], middle(side), SCREEN, AWAY, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
    }
    canvas.screen(MIDDLE, &settings::my_name(), "this PC", THIS);

    let shelf = if aim == Some(Target::Shelf) { TINT } else { rgb(0xF6, 0xF7, 0xF9) };
    canvas.shape((SHELF + 74, HEIGHT / 2), (146, HEIGHT - 2), 8, shelf, PALE, PS_SOLID);
    let hint = match (layout.known.is_empty(), layout.shelf().is_empty()) {
        (true, _) => "Your other PCs\nappear here.",
        (_, true) => "Drag a PC here\nto remove it.",
        _ => "",
    };
    canvas.text(hint, (SHELF + 74, HEIGHT / 2), (134, 40), AWAY, DT_CENTER | DT_WORDBREAK);
    if hint.is_empty() {
        canvas.text("Drag to its place", (SHELF + 74, 14), (134, 20), AWAY, DT_CENTER | DT_SINGLELINE);
    }

    let focused = GetFocus() == window;
    let draw = |name: &str, at: (i32, i32)| {
        let on = reachable.iter().any(|r| r == name);
        if focused && name == layout.selected {
            canvas.shape(at, (SCREEN.0 + 6, SCREEN.1 + 6), 10, WHITE, THIS, PS_SOLID);
        }
        canvas.screen(at, name, if on { "" } else { "not connected" }, if on { CONNECTED } else { AWAY });
    };
    let dragged = layout.drag.as_ref().map(|d| d.0.as_str());
    for name in layout.known.iter().filter(|n| Some(n.as_str()) != dragged) {
        if let Some(at) = layout.spot(name) {
            draw(name, at);
        }
    }
    // Last, so it is on top.
    if let Some((name, grip, at)) = &layout.drag {
        draw(name, (at.0 - grip.0, at.1 - grip.1));
    }
}

unsafe extern "system" fn proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let dpi = GetDpiForWindow(window) as i32;
    let mouse = || ((lp.0 as i16 as i32) * 96 / dpi, ((lp.0 >> 16) as i16 as i32) * 96 / dpi);
    match msg {
        WM_LBUTTONDOWN => {
            let _ = SetFocus(window);
            LAYOUT.with_borrow_mut(|l| {
                if let Some((name, grip)) = l.at(mouse()) {
                    l.selected = name.clone();
                    l.drag = Some((name, grip, mouse()));
                }
            });
            if LAYOUT.with_borrow(|l| l.drag.is_some()) {
                SetCapture(window);
            }
            redraw(window);
        }
        WM_MOUSEMOVE => {
            let dragging = LAYOUT.with_borrow_mut(|l| l.drag.as_mut().map(|d| d.2 = mouse()).is_some());
            if dragging {
                redraw(window);
            }
        }
        WM_LBUTTONUP => {
            LAYOUT.with_borrow_mut(|l| {
                if let Some((name, ..)) = l.drag.take() {
                    match target(mouse()) {
                        Target::Side(side) => l.place(&name, Some(side)),
                        Target::Shelf => l.place(&name, None),
                        Target::Nothing => {}
                    }
                }
            });
            let _ = ReleaseCapture();
            redraw(window);
            moved(window);
        }
        // Interrupted, for example by another window: leave the layout as it was.
        WM_CAPTURECHANGED => {
            LAYOUT.with_borrow_mut(|l| l.drag = None);
            redraw(window);
        }
        WM_SETCURSOR => {
            let mut at = POINT::default();
            let _ = GetCursorPos(&mut at);
            let _ = ScreenToClient(window, &mut at);
            let over = LAYOUT.with_borrow(|l| l.drag.is_some() || l.at((at.x * 96 / dpi, at.y * 96 / dpi)).is_some());
            SetCursor(LoadCursorW(None, if over { IDC_SIZEALL } else { IDC_ARROW }).unwrap_or_default());
            return LRESULT(1);
        }
        // Without a mouse: the arrows place the selected PC, Delete takes it away, Space goes on.
        WM_GETDLGCODE => return LRESULT(DLGC_WANTARROWS as isize),
        WM_KEYDOWN => {
            LAYOUT.with_borrow_mut(|l| {
                let name = l.selected.clone();
                let key = VIRTUAL_KEY(wp.0 as u16);
                if key == VK_SPACE {
                    let next = l.known.iter().position(|n| *n == name).map_or(0, |i| i + 1);
                    l.selected = l.known.get(next).or(l.known.first()).cloned().unwrap_or_default();
                } else if !name.is_empty() {
                    match [VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN].iter().position(|k| *k == key) {
                        Some(side) => l.place(&name, Some(side)),
                        None if key == VK_DELETE => l.place(&name, None),
                        None => {}
                    }
                }
            });
            redraw(window);
            moved(window);
        }
        WM_SETFONT => FONT.set(HFONT(wp.0 as *mut _)),
        WM_SETFOCUS | WM_KILLFOCUS => redraw(window),
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT | WM_PRINTCLIENT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = if msg == WM_PAINT { BeginPaint(window, &mut ps) } else { HDC(wp.0 as *mut _) };
            let mut r = RECT::default();
            let _ = GetClientRect(window, &mut r);
            // Drawn off screen first, so dragging does not flicker.
            let memory = CreateCompatibleDC(dc);
            let bitmap = CreateCompatibleBitmap(dc, r.right, r.bottom);
            let old = SelectObject(memory, bitmap);
            let old_font = SelectObject(memory, FONT.get());
            LAYOUT.with_borrow(|l| paint(window, &Canvas { dc: memory, dpi }, l));
            let _ = BitBlt(dc, 0, 0, r.right, r.bottom, memory, 0, 0, SRCCOPY);
            SelectObject(memory, old_font);
            SelectObject(memory, old);
            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(memory);
            if msg == WM_PAINT {
                let _ = EndPaint(window, &ps);
            }
        }
        _ => return DefWindowProcW(window, msg, wp, lp),
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcs_move_swap_and_leave() {
        let mut l = Layout::default();
        l.learn(["B".to_string(), "C".into()]);
        l.place("B", Some(0));
        l.place("C", Some(1));
        l.place("B", Some(1));
        assert_eq!(l.sides, ["C", "B", "", ""]);
        l.place("B", Some(1));
        assert_eq!(l.sides, ["C", "B", "", ""]);
        l.place("C", None);
        assert_eq!(l.sides, ["", "B", "", ""]);
        assert_eq!(l.shelf(), ["C"]);
        // From the shelf onto an occupied side: the other one goes to the shelf.
        l.place("C", Some(1));
        assert_eq!((l.sides[1].as_str(), l.shelf()), ("C", vec![&"B".to_string()]));
        assert_eq!(l.describe(), "C right, B not placed");
    }

    #[test]
    fn every_side_is_its_own_target() {
        for side in 0..4 {
            assert_eq!(target(middle(side)), Target::Side(side));
        }
        assert_eq!(target(MIDDLE), Target::Nothing);
        assert_eq!(target((SHELF + 50, 50)), Target::Shelf);
        assert_eq!(target((-300, 100)), Target::Side(0));
    }
}
