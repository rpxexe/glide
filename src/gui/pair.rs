//! Adding a PC, one step at a time.

use super::*;

const ID_SHOW: i32 = 210;
const ID_TYPE: i32 = 211;
const ID_ENTER: i32 = 212;
const ID_ADDRESS: i32 = 213;
const ID_BACK: i32 = 215;
const ID_RESULT: i32 = 216;
const ID_GUIDE: i32 = 217;
const ID_JOIN: i32 = ID_PRIMARY;
const ID_DONE: i32 = ID_PRIMARY + 1;
const WIDTH: i32 = 520;
const HEIGHT: i32 = 360;

// Missing from the windows crate; value from commctrl.h.
const BCM_SETNOTE: u32 = 0x1609;

enum Step<'a> {
    Choose,
    ShowCode,
    TypeCode,
    Done(&'a str),
}

pub unsafe fn open() -> Result<()> {
    let open = PAIRING.get();
    if IsWindow(open).as_bool() {
        let _ = SetForegroundWindow(open);
        return Ok(());
    }
    let window = open_window(w!("GlidePairing"), w!("Add a PC"), Some(proc))?;
    PAIRING.set(window);
    go(window, Step::Choose);
    SetTimer(window, 1, 500, None);
    Builder::new(window).show(WIDTH, HEIGHT);
    Ok(())
}

unsafe fn go(window: HWND, step: Step) {
    link::end_invite();
    while let Ok(child) = GetWindow(window, GW_CHILD) {
        let _ = DestroyWindow(child);
    }
    let b = Builder::new(window);
    let title = |text| b.styled(b.title, text, -1, (24, 20, WIDTH - 48, 34));
    let bottom = HEIGHT - 48;
    let focus = match step {
        Step::Choose => {
            title("Which PC is this?");
            b.label("Glide must be open on both, and both on the same network.", (24, 62, WIDTH - 48, 24));
            let choice = |id, y, text, note: PCWSTR| {
                let button = b.button(text, BS_COMMANDLINK, id, (24, y, WIDTH - 48, 76));
                SendMessageW(button, BCM_SETNOTE, WPARAM(0), LPARAM(note.0 as isize));
                button
            };
            let first = choice(ID_SHOW, 100, "Show a code", w!("Choose this on the PC you already use."));
            choice(ID_TYPE, 186, "Type a code", w!("Choose this on the PC you want to add."));
            b.button("Cancel", BS_PUSHBUTTON, IDCANCEL.0, (WIDTH - 124, bottom, 100, 32));
            first
        }
        Step::ShowCode => {
            title("Type this code on the other PC");
            let code = b.add(WC_STATICW, "", SS_CENTER | SS_CENTERIMAGE, ID_CODE, (24, 66, WIDTH - 48, 76));
            SendMessageW(code, WM_SETFONT, WPARAM(b.code.0 as usize), LPARAM(1));
            b.label(
                "1.  Open Glide on the other PC.\n2.  Click Add a PC, then \u{201c}Type a code\u{201d}.\n3.  Type the numbers above.",
                (110, 158, WIDTH - 134, 66),
            );
            b.add(WC_STATICW, "", SS_CENTER, ID_HINT, (24, 246, WIDTH - 48, 24));
            b.button("Back", BS_PUSHBUTTON, ID_BACK, (24, bottom, 100, 32));
            b.button("New code", BS_PUSHBUTTON, ID_NEW_CODE, (WIDTH - 236, bottom, 100, 32));
            let cancel = b.button("Cancel", BS_PUSHBUTTON, IDCANCEL.0, (WIDTH - 124, bottom, 100, 32));
            new_code(window);
            cancel
        }
        Step::TypeCode => {
            title("Type the code from the other PC");
            b.label("On the other PC, click Add a PC, then \u{201c}Show a code\u{201d}.", (24, 62, WIDTH - 48, 24));
            let code = b.add(WC_EDITW, "", WS_TABSTOP.0 | (ES_CENTER | ES_AUTOHSCROLL) as u32, ID_ENTER, (110, 98, WIDTH - 220, 72));
            SendMessageW(code, WM_SETFONT, WPARAM(b.code.0 as usize), LPARAM(1));
            b.styled(b.font, "", ID_RESULT, (24, 184, WIDTH - 48, 44));
            // Only shown when searching failed.
            b.edit(ID_ADDRESS, (24, 252, 220, 27));
            b.button("How to fix this", BS_PUSHBUTTON, ID_GUIDE, (256, 250, 150, 32));
            for id in [ID_ADDRESS, ID_GUIDE] {
                let _ = ShowWindow(item(window, id), SW_HIDE);
            }
            b.button("Back", BS_PUSHBUTTON, ID_BACK, (24, bottom, 100, 32));
            b.button("Cancel", BS_PUSHBUTTON, IDCANCEL.0, (WIDTH - 236, bottom, 100, 32));
            b.primary("Add", ID_JOIN, (WIDTH - 124, bottom, 100, 32));
            code
        }
        Step::Done(text) => {
            title("Done");
            b.styled(b.font, text, ID_RESULT, (24, 66, WIDTH - 48, 100));
            b.primary("Close", ID_DONE, (WIDTH - 124, bottom, 100, 32))
        }
    };
    let _ = SetFocus(focus);
    let _ = InvalidateRect(window, None, true);
}

unsafe fn new_code(window: HWND) {
    let code = link::invite();
    set_text(item(window, ID_CODE), &format!("{} {}", &code[..3], &code[3..]));
    set_text(item(window, ID_HINT), "Waiting for the other PC\u{2026}");
}

unsafe fn join(window: HWND) {
    let code: String = text_of(item(window, ID_ENTER)).chars().filter(|c| !c.is_whitespace()).collect();
    if ![6, 8].contains(&code.len()) || !code.bytes().all(|b| b.is_ascii_digit()) {
        return set_text(item(window, ID_RESULT), "Type all the numbers that the other PC shows.");
    }
    let address = text_of(item(window, ID_ADDRESS)).trim().to_string();
    let _ = EnableWindow(item(window, ID_JOIN), false);
    set_text(item(window, ID_RESULT), "Looking for the other PC\u{2026}");
    let target = window.0 as isize;
    std::thread::spawn(move || {
        let result = match code.len() {
            // From "Sign-in and administrator screens" on a PC that was added before.
            8 => guard::join(&code).map(|name| format!("You can now control the sign-in and administrator screens of {name}.")),
            // Any free side will do: the picture shows it, and the user drags it to the right one.
            _ => link::join(&code, &address, |s, name| {
                if let Some(side) = s.edges_mut().into_iter().find(|side| side.is_empty()) {
                    *side = name;
                }
            })
            .map(|name| format!("{name} was added.\n\nNow drag its picture in the Glide window to the side where it stands.")),
        };
        let result = Box::into_raw(Box::new(result.map_err(|e| e.to_string())));
        // If the window was closed meanwhile, nobody else will free the result.
        if unsafe { PostMessageW(HWND(target as *mut _), APP_JOINED, WPARAM(0), LPARAM(result as isize)) }.is_err() {
            drop(unsafe { Box::from_raw(result) });
        }
    });
}

unsafe extern "system" fn proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => match (wp.0 & 0xFFFF) as i32 {
            2 | ID_DONE => {
                let _ = DestroyWindow(window);
            }
            ID_BACK => go(window, Step::Choose),
            ID_SHOW => go(window, Step::ShowCode),
            ID_TYPE => go(window, Step::TypeCode),
            ID_NEW_CODE => new_code(window),
            ID_GUIDE => connection_guide(),
            // Enter key.
            1 if !item(window, ID_DONE).is_invalid() => {
                let _ = DestroyWindow(window);
            }
            ID_JOIN | 1 if IsWindowEnabled(item(window, ID_JOIN)).as_bool() => join(window),
            _ => {}
        },
        WM_TIMER if !item(window, ID_CODE).is_invalid() => match link::invite_open() {
            // Not renewed by itself: that would give a guesser endless attempts.
            Some(false) => set_text(item(window, ID_HINT), "This code no longer works. Click New code."),
            Some(true) => {}
            None => go(window, Step::Done("The other PC was added.\n\nNow drag its picture in the Glide window to the side where it stands.")),
        },
        APP_JOINED => {
            let result = Box::from_raw(lp.0 as *mut std::result::Result<String, String>);
            // The user may have gone back meanwhile.
            if !item(window, ID_JOIN).is_invalid() {
                match *result {
                    Ok(text) => go(window, Step::Done(&text)),
                    Err(problem) => {
                        if problem == link::NOT_FOUND {
                            for id in [ID_ADDRESS, ID_GUIDE] {
                                let _ = ShowWindow(item(window, id), SW_SHOW);
                            }
                        }
                        set_text(item(window, ID_RESULT), &problem);
                        let _ = EnableWindow(item(window, ID_JOIN), true);
                    }
                }
            }
        }
        WM_CTLCOLORSTATIC => return label_colors(wp, lp),
        WM_DRAWITEM => draw_button(&*(lp.0 as *const DRAWITEMSTRUCT), false),
        // Closing the window also withdraws the code.
        WM_DESTROY => link::end_invite(),
        _ => return DefWindowProcW(window, msg, wp, lp),
    }
    LRESULT(0)
}
