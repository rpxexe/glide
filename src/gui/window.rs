//! The main window. Every change is saved at once, so there is nothing to confirm.

use super::*;
use crate::settings::{self, Settings};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Heading,
    Check,
    /// A few choices in words, each with the value it stands for.
    Choice(&'static [(&'static str, &'static str)]),
    /// A shortcut, recorded by pressing it.
    Keys,
    /// Text box of this width.
    Text(i32),
    /// One of the four screen sides, shown together in `layout`.
    Side(usize),
}
use Kind::*;

struct Row {
    page: usize,
    key: &'static str,
    label: &'static str,
    kind: Kind,
    hint: &'static str,
}

const PAGES: [&str; 4] = ["My PCs", "Mouse and keyboard", "Sharing", "Advanced"];

const fn row(page: usize, key: &'static str, label: &'static str, kind: Kind, hint: &'static str) -> Row {
    Row { page, key, label, kind, hint }
}

const SPEED: Kind = Choice(&[("50", "Slow"), ("100", "Normal"), ("125", "A little faster"), ("150", "Fast"), ("200", "Very fast")]);

const ROWS: &[Row] = &[
    row(0, "left", "PC on the left", Side(0), ""),
    row(0, "right", "PC on the right", Side(1), ""),
    row(0, "top", "PC above", Side(2), ""),
    row(0, "bottom", "PC below", Side(3), ""),
    row(0, "autostart", "Start Glide together with Windows", Check, ""),

    row(1, "", "Moving to another PC", Heading, ""),
    row(1, "edge_switching", "Push the mouse out of the screen to move to the next PC", Check, ""),
    row(1, "edge_delay", "Move over", Choice(&[("0", "Right away"), ("250", "After a short push"), ("700", "After a long push")]), ""),
    row(1, "skip_fullscreen", "Stay here during full-screen games and videos", Check, ""),
    row(1, "skip_corners", "Stay here in the corners of the screen", Check, ""),
    row(1, "", "On the other PC", Heading, ""),
    row(1, "cursor_speed", "Mouse speed", SPEED, ""),
    row(1, "scroll_speed", "Scrolling speed", SPEED, ""),
    row(1, "smooth_scroll", "Smooth scrolling", Check, "Turn this off if a program scrolls too far or in jumps."),
    row(1, "reverse_scroll", "Scroll in the opposite direction", Check, ""),
    row(1, "", "Shortcuts", Heading, "Click a box, then press the keys you want. Delete removes a shortcut."),
    row(1, "switch_key", "Switch to the other PC and back", Keys, ""),
    row(1, "pause_key", "Keep the mouse on this PC", Keys, ""),
    row(1, "lock_key", "Lock all PCs", Keys, ""),
    row(1, "secure_key", "Ctrl+Alt+Del on the other PC", Keys, ""),

    row(2, "", "Between your PCs", Heading, ""),
    row(2, "clipboard", "Copy on one PC, paste on another", Check, "Works with text, pictures and files."),
    row(2, "drag_drop", "Drag files and text from one PC to another", Check, ""),
    row(2, "sync_lock_keys", "Keep Caps Lock and Num Lock the same", Check, ""),
    row(2, "", "Follow the other PCs", Heading, ""),
    row(2, "follow_lock", "Lock this PC when another one is locked", Check, ""),
    row(2, "follow_screensaver", "Start and stop the screensaver together", Check, ""),
    row(2, "follow_shutdown", "Shut down this PC when another one shuts down", Check, "You get 30 seconds to cancel."),
    row(2, "", "Saving light", Heading, ""),
    row(2, "dim", "Darken this screen when I leave", Choice(&[("0", "No"), ("30", "A little"), ("50", "Half"), ("80", "Almost black")]), ""),

    row(3, "name", "Name of this PC", Text(230), ""),
    row(3, "edge_modifier", "Move over only while I hold", Choice(&[("", "Nothing"), ("Ctrl", "Ctrl"), ("Alt", "Alt"), ("Shift", "Shift"), ("Win", "Windows key")]), ""),
    row(3, "skip_programs", "Stay here while I use", Text(230), "Program names with commas between them, such as game.exe"),
    row(3, "jump_keys", "Shortcuts to certain PCs", Text(230), "Such as OFFICE=Ctrl+Alt+1, LAPTOP=Ctrl+Alt+2"),
    row(3, "monitor_input", "When I come here, set the monitor to", Choice(&[("0", "No change"), ("17", "HDMI 1"), ("18", "HDMI 2"), ("15", "DisplayPort 1"), ("16", "DisplayPort 2"), ("3", "DVI"), ("1", "VGA")]), ""),
    row(3, "dim_backlight", "Darken with the brightness of the monitor itself", Check, ""),
    row(3, "discovery", "Find my PCs on the network by themselves", Check, ""),
    row(3, "addresses", "Addresses of PCs that are not found", Text(230), ""),
    row(3, "port", "Network port", Text(80), "Must be the same on all PCs. Restart Glide after a change."),
    row(3, "updates", "Get new versions of Glide from my other PCs", Check, ""),
    row(3, "update_url", "Get new versions from a website too", Text(230), ""),
];

const FIRST_ROW: i32 = 1000;
const ID_TITLE: i32 = 100;
const ID_STATUS: i32 = 101;
const ID_LAYOUT: i32 = 102;
const ID_NOTE: i32 = 103;
const ID_PROTECTED: i32 = 104;
const ID_LOG: i32 = 105;
const ID_EXTRA: i32 = 106;
const ID_CHECK: i32 = 107;
const ID_FOUND: i32 = 108;
const ID_ADD: i32 = ID_PRIMARY;

thread_local! {
    static WINDOW: Cell<HWND> = Cell::default();
    static PAGE: Cell<usize> = Cell::default();
    /// What each row showed when it was last saved. Empty while the window is being built or closed.
    static SHOWN: RefCell<Vec<String>> = RefCell::default();
    /// Seconds until the note at the bottom disappears, and whether it reports a problem.
    static NOTE: Cell<(u32, bool)> = Cell::default();
}

pub fn handle() -> HWND {
    WINDOW.get()
}

/// Applies edits to `s`. The error names the row at fault.
fn apply(s: &mut Settings, edits: &[(usize, String)]) -> std::result::Result<(), (usize, String)> {
    for (index, text) in edits {
        s.set(ROWS[*index].key, text).map_err(|e| (*index, e))?;
    }
    let me = if s.name.is_empty() { std::env::var("COMPUTERNAME").unwrap_or_default() } else { s.name.clone() };
    for (index, row) in ROWS.iter().enumerate().filter(|(_, r)| matches!(r.kind, Side(_))) {
        let name = s.show(row.key);
        if name.is_empty() {
            continue;
        }
        if name == me {
            return Err((index, "this is the name of this PC itself".into()));
        }
        if s.edges().iter().filter(|n| ***n == name).count() > 1 {
            return Err((index, format!("{name} can only be on one side")));
        }
    }
    Ok(())
}
const SIDE_BAR: i32 = 190;
const LEFT: i32 = SIDE_BAR + 30;
const CONTENT: i32 = 510;
const WIDTH: i32 = LEFT + CONTENT + 30;
const HEIGHT: i32 = 680;
/// Where the boxes begin, right of their labels.
const BOXES: i32 = 270;

pub unsafe fn open() -> Result<()> {
    let open = WINDOW.get();
    if IsWindow(open).as_bool() {
        let _ = ShowWindow(open, SW_RESTORE);
        let _ = SetForegroundWindow(open);
        return Ok(());
    }
    let window = open_window(w!("GlideSettings"), w!("Glide"), Some(proc))?;
    WINDOW.set(window);
    let b = Builder::new(window);
    let current = settings::get();
    layout::fill(&current);
    layout::register();
    keys::register();

    for (i, name) in PAGES.iter().enumerate() {
        b.button(name, BS_OWNERDRAW, ID_NAV + i as i32, (0, 24 + 44 * i as i32, SIDE_BAR, 40));
    }
    b.styled(b.font, "", ID_NOTE, (LEFT, HEIGHT - 34, CONTENT, 22));
    // Belongs to all pages.
    mark(window, -1);

    b.styled(b.title, "", ID_TITLE, (LEFT, 22, CONTENT, 34));
    b.styled(b.font, "", ID_STATUS, (LEFT, 60, CONTENT, 44));
    b.add(layout::CLASS, "", WS_TABSTOP.0, ID_LAYOUT, (LEFT, 118, layout::WIDTH, layout::HEIGHT));
    b.primary("Add a PC", ID_ADD, (LEFT, 350, 150, 38));
    b.button("", BS_PUSHBUTTON, ID_EXTRA, (LEFT + 164, 350, 190, 38));
    b.button("Check for updates", BS_PUSHBUTTON, ID_CHECK, (LEFT, 494, 150, 32));
    b.styled(b.font, "", ID_FOUND, (LEFT + 164, 500, CONTENT - 164, 44));
    if current.switch_key.is_some() {
        let tip = format!("Tip: {} always brings the mouse back.", current.show("switch_key"));
        b.hint(&tip, (LEFT, 448, CONTENT, 22));
    }
    mark(window, 0);
    for page in 1..PAGES.len() {
        b.styled(b.title, PAGES[page], -1, (LEFT, 22, CONTENT, 34));
        mark(window, page as isize);
    }

    let mut y = [412, 68, 68, 104];
    b.hint("Most people never need these.", (LEFT, 64, CONTENT, 22));
    mark(window, 3);
    for (index, row) in ROWS.iter().enumerate() {
        let id = FIRST_ROW + index as i32;
        let y = &mut y[row.page];
        let label = |y: i32| b.label(row.label, (LEFT, y + 4, BOXES - 10, 22));
        match row.kind {
            Heading => {
                // More room above, except at the top of the page.
                *y += if *y > 68 { 14 } else { 0 };
                b.styled(b.heading, row.label, -1, (LEFT, *y, CONTENT, 24));
                *y += 30;
            }
            Check => {
                b.button(row.label, BS_AUTOCHECKBOX, id, (LEFT, *y, CONTENT, 24));
                *y += 30;
            }
            Choice(_) => {
                label(*y);
                b.add(WC_COMBOBOXW, "", WS_TABSTOP.0 | WS_VSCROLL.0 | CBS_DROPDOWNLIST as u32, id, (LEFT + BOXES, *y, 170, 300));
                *y += 36;
            }
            Keys => {
                label(*y);
                b.add(keys::CLASS, "", WS_TABSTOP.0, id, (LEFT + BOXES, *y, 230, 28));
                *y += 34;
            }
            Text(width) => {
                label(*y);
                b.edit(id, (LEFT + BOXES, *y, width, 27));
                *y += 34;
            }
            Side(_) => {}
        }
        if !row.hint.is_empty() {
            let x = match row.kind {
                Heading => 0,
                Check => 20,
                _ => BOXES,
            };
            // Under a box there is less room, so long hints start further left.
            let x = if x == BOXES && row.hint.len() > 34 { 0 } else { x };
            b.hint(row.hint, (LEFT + x, *y - 4, CONTENT - x, 22));
            *y += 24;
        }
        show_value(window, index, &current.show(row.key));
        mark(window, row.page as isize);
    }
    b.button("Sign-in and administrator screens…", BS_PUSHBUTTON, ID_PROTECTED, (LEFT, y[3] + 8, 270, 32));
    b.button("Show the log", BS_PUSHBUTTON, ID_LOG, (LEFT + 282, y[3] + 8, 120, 32));
    mark(window, 3);
    SHOWN.set((0..ROWS.len()).map(|i| row_value(window, i)).collect());
    NOTE.set((0, false));
    show_page(window, 0);
    refresh(window);
    SetTimer(window, 1, 1000, None);
    b.show(WIDTH, HEIGHT);
    let _ = SetFocus(item(window, ID_ADD));
    Ok(())
}

/// Checks for updates where the result can be seen.
pub unsafe fn check_updates() -> Result<()> {
    open()?;
    show_page(WINDOW.get(), 0);
    update::check_now();
    refresh(WINDOW.get());
    Ok(())
}

/// Assigns the controls created since the last call to a page.
unsafe fn mark(window: HWND, page: isize) {
    let mut control = GetWindow(window, GW_CHILD).unwrap_or_default();
    while !control.is_invalid() {
        if GetWindowLongPtrW(control, GWLP_USERDATA) == 0 {
            SetWindowLongPtrW(control, GWLP_USERDATA, if page < 0 { -1 } else { page + 1 });
        }
        control = GetWindow(control, GW_HWNDNEXT).unwrap_or_default();
    }
}

unsafe fn show_page(window: HWND, page: usize) {
    PAGE.set(page);
    let mut control = GetWindow(window, GW_CHILD).unwrap_or_default();
    while !control.is_invalid() {
        let owner = GetWindowLongPtrW(control, GWLP_USERDATA);
        if owner > 0 {
            let _ = ShowWindow(control, if owner == page as isize + 1 { SW_SHOW } else { SW_HIDE });
        }
        control = GetWindow(control, GW_HWNDNEXT).unwrap_or_default();
    }
    show_extra(window);
    let _ = InvalidateRect(window, None, true);
}

fn alone() -> bool {
    !layout::known().is_empty() && input::reachable().is_empty()
}

/// The second button: an update, or help, or installing, or nothing. Returns its text and action.
fn extra() -> (String, fn()) {
    match update::available() {
        Some(version) => (format!("Update to {version}"), update_now),
        None if alone() => ("How to fix this".into(), connection_guide),
        None if !install::installed() => ("Install on this PC".into(), install_now),
        None => (String::new(), || {}),
    }
}

unsafe fn show_extra(window: HWND) {
    let (text, _) = extra();
    let button = item(window, ID_EXTRA);
    set_text(button, &text);
    let _ = ShowWindow(button, if !text.is_empty() && PAGE.get() == 0 { SW_SHOW } else { SW_HIDE });
}

unsafe fn row_value(window: HWND, index: usize) -> String {
    let control = item(window, FIRST_ROW + index as i32);
    match ROWS[index].kind {
        Heading => String::new(),
        Check => if SendMessageW(control, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 == 1 { "yes" } else { "no" }.into(),
        Choice(choices) => {
            let chosen = SendMessageW(control, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0 as usize;
            match choices.get(chosen) {
                Some((value, _)) => value.to_string(),
                // An entry for a value from the settings file, which carries its number.
                None => text_of(control),
            }
        }
        Side(side) => layout::side(side),
        Text(_) | Keys => text_of(control).trim().to_string(),
    }
}

unsafe fn show_value(window: HWND, index: usize, value: &str) {
    let control = item(window, FIRST_ROW + index as i32);
    match ROWS[index].kind {
        Heading => {}
        Check => {
            SendMessageW(control, BM_SETCHECK, WPARAM((value == "yes") as usize), LPARAM(0));
        }
        Choice(choices) => {
            SendMessageW(control, CB_RESETCONTENT, WPARAM(0), LPARAM(0));
            let other = choices.iter().all(|(v, _)| *v != value).then_some(value);
            for name in choices.iter().map(|(_, name)| *name).chain(other) {
                SendMessageW(control, CB_ADDSTRING, WPARAM(0), LPARAM(HSTRING::from(name).as_ptr() as isize));
            }
            let chosen = choices.iter().position(|(v, _)| *v == value).unwrap_or(choices.len());
            SendMessageW(control, CB_SETCURSEL, WPARAM(chosen), LPARAM(0));
        }
        Side(side) => layout::set_side(side, value),
        Text(_) | Keys => {
            set_text(control, value);
            let _ = InvalidateRect(control, None, true);
        }
    }
}

unsafe fn note(window: HWND, text: &str, problem: bool) {
    NOTE.set((if problem { 15 } else { 3 }, problem));
    set_text(item(window, ID_NOTE), text);
    let _ = InvalidateRect(item(window, ID_NOTE), None, true);
}

/// Saves what was changed. False, with a note, if something needs correcting.
unsafe fn save(window: HWND) -> bool {
    let shown = SHOWN.with_borrow(Vec::clone);
    if shown.is_empty() {
        return true;
    }
    let changed = |i: &usize| row_value(window, *i) != shown[*i];
    let edits: Vec<_> = (0..ROWS.len()).filter(changed).map(|i| (i, row_value(window, i))).collect();
    if edits.is_empty() {
        return true;
    }
    if let Err((index, problem)) = apply(&mut (*settings::get()).clone(), &edits) {
        note(window, &format!("Not saved. {}: {problem}.", ROWS[index].label), true);
        return false;
    }
    if let Err(e) = settings::update(|s| { let _ = apply(s, &edits); }, crate::settings_changed) {
        note(window, &format!("Not saved: {e}"), true);
        return false;
    }
    // Shows values the way they are stored, such as "ctrl+1" as "Ctrl+1".
    let current = settings::get();
    for (index, _) in &edits {
        show_value(window, *index, &current.show(ROWS[*index].key));
    }
    SHOWN.set((0..ROWS.len()).map(|i| row_value(window, i)).collect());
    note(window, "Saved", false);
    true
}

/// What is going on, and what to do next.
fn situation() -> (String, &'static str) {
    let (reachable, known) = (input::reachable(), layout::known());
    if input::paused() {
        return ("Paused".into(), "The mouse stays on this PC. To go on, right-click the Glide icon next to the clock and click \u{201c}Keep the mouse on this PC\u{201d}.");
    }
    if known.is_empty() {
        return ("One mouse for all your PCs".into(), "Open Glide on your other PC too. Then click Add a PC on both.");
    }
    if reachable.is_empty() {
        return (format!("{} not connected", known.join(", ")), "Is it switched on, is Glide open there, and are both PCs on the same network?");
    }
    let connected = format!("Connected to {}", reachable.join(", "));
    if reachable.iter().any(|name| (0..4).all(|side| layout::side(side) != *name)) {
        return (connected, "Drag the picture of the other PC to the side where it really stands.");
    }
    (connected, "Push the mouse out of the screen towards the other PC to use it. You can drag files across too.")
}

/// Shows what changed elsewhere, for example on another PC, in rows the user is not editing.
unsafe fn refresh(window: HWND) {
    let current = settings::get();
    for (index, row) in ROWS.iter().enumerate() {
        let (stored, before) = (current.show(row.key), SHOWN.with_borrow(|s| s[index].clone()));
        if stored != before && row_value(window, index) == before {
            show_value(window, index, &stored);
            SHOWN.with_borrow_mut(|s| s[index] = stored);
        }
    }
    layout::refresh(item(window, ID_LAYOUT));
    let (title, advice) = situation();
    set_text(item(window, ID_TITLE), &title);
    set_text(item(window, ID_STATUS), advice);
    set_text(item(window, ID_FOUND), &update::found());
    show_extra(window);
    let (left, problem) = NOTE.get();
    if left == 1 {
        set_text(item(window, ID_NOTE), "");
    }
    NOTE.set((left.saturating_sub(1), problem));
}

unsafe fn close(window: HWND) {
    // A mistake keeps the window open once, so it is seen. Closing again gives it up.
    let warned = NOTE.get().1 && NOTE.get().0 > 0;
    if save(window) || warned {
        // Boxes lose focus while they are destroyed, which must not save half a window.
        SHOWN.set(Vec::new());
        let _ = DestroyWindow(window);
    }
}

unsafe extern "system" fn proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let (id, code) = ((wp.0 & 0xFFFF) as i32, (wp.0 >> 16) as u32);
            match id {
                // Enter key.
                1 => {
                    save(window);
                }
                2 => close(window),
                ID_ADD => {
                    if let Err(e) = pair::open() {
                        log!("window problem: {e}");
                    }
                }
                ID_EXTRA => extra().1(),
                ID_CHECK => {
                    update::check_now();
                    refresh(window);
                }
                ID_PROTECTED => allow_protected(),
                ID_LOG => open_log(),
                ID_LAYOUT => {
                    save(window);
                    refresh(window);
                }
                _ if (ID_NAV..ID_NAV + PAGES.len() as i32).contains(&id) => {
                    save(window);
                    show_page(window, (id - ID_NAV) as usize);
                }
                _ if id >= FIRST_ROW && (id - FIRST_ROW) < ROWS.len() as i32 => {
                    let done = match ROWS[(id - FIRST_ROW) as usize].kind {
                        Check => code == BN_CLICKED,
                        Choice(_) => code == CBN_SELCHANGE,
                        Text(_) => code == EN_KILLFOCUS,
                        _ => code == keys::CHANGED,
                    };
                    if done {
                        save(window);
                    }
                }
                _ => {}
            }
        }
        WM_CLOSE => close(window),
        WM_TIMER if !SHOWN.with_borrow(Vec::is_empty) => refresh(window),
        WM_DRAWITEM => {
            let d = &*(lp.0 as *const DRAWITEMSTRUCT);
            draw_button(d, d.CtlID as i32 == ID_NAV + PAGE.get() as i32);
        }
        WM_CTLCOLORSTATIC => {
            let result = label_colors(wp, lp);
            if GetDlgCtrlID(HWND(lp.0 as *mut _)) == ID_NOTE {
                SetTextColor(HDC(wp.0 as *mut _), if NOTE.get().1 { COLORREF(0x2B2BC4) } else { COLORREF(0x3C7D1E) });
            }
            return result;
        }
        WM_ERASEBKGND => {
            let dc = HDC(wp.0 as *mut _);
            let mut r = RECT::default();
            let _ = GetClientRect(window, &mut r);
            FillRect(dc, &r, HBRUSH(GetStockObject(WHITE_BRUSH).0));
            r.right = SIDE_BAR * GetDpiForWindow(window) as i32 / 96;
            let brush = CreateSolidBrush(PANEL);
            FillRect(dc, &r, brush);
            let _ = DeleteObject(brush);
            return LRESULT(1);
        }
        _ => return DefWindowProcW(window, msg, wp, lp),
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_is_in_the_window_exactly_once() {
        let mut shown: Vec<_> = ROWS.iter().filter(|r| r.kind != Heading).map(|r| r.key.to_string()).collect();
        let mut all = settings::keys();
        shown.sort();
        all.sort();
        assert_eq!(shown, all);
    }

    #[test]
    fn mistakes_name_the_row_at_fault() {
        let index = |key: &str| ROWS.iter().position(|r| r.key == key).unwrap();
        let try_edits = |edits: &[(&str, &str)]| {
            let edits: Vec<_> = edits.iter().map(|(k, v)| (index(k), v.to_string())).collect();
            apply(&mut Settings::default(), &edits).map_err(|e| ROWS[e.0].key)
        };
        assert_eq!(try_edits(&[("left", "B"), ("right", "C"), ("dim", "50")]), Ok(()));
        assert_eq!(try_edits(&[("dim", "95")]), Err("dim"));
        assert_eq!(try_edits(&[("name", "A"), ("top", "A")]), Err("top"));
        assert!(try_edits(&[("left", "B"), ("right", "B")]).is_err());
    }

    #[test]
    fn every_choice_is_a_valid_value() {
        for row in ROWS {
            if let Choice(choices) = row.kind {
                for (value, _) in choices {
                    let mut s = Settings::default();
                    s.set(row.key, value).unwrap();
                    assert_eq!(s.show(row.key), *value, "{}", row.key);
                }
                assert!(choices.iter().any(|c| c.0 == Settings::default().show(row.key)), "{}", row.key);
            }
        }
    }
}
