//! Clipboard sharing. Runs on its own thread: pasting remote files blocks it on the network,
//! which would freeze the mouse if it happened on the hook thread.

use crate::dnd;
use crate::net::{Msg, Payload};
use crate::{input, link, settings};
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::{w, Result};
use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Ole::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const APP_SET: u32 = WM_APP;

static WINDOW: AtomicIsize = AtomicIsize::new(0);
/// Newest content from the peer that is not on the clipboard yet.
static INCOMING: Mutex<Option<Payload>> = Mutex::new(None);
/// Clipboard sequence number of our own last write, so it is not sent back to the peer.
static OURS: AtomicU32 = AtomicU32::new(0);

pub fn set(payload: Payload) {
    if !settings::get().clipboard {
        return;
    }
    *INCOMING.lock().unwrap() = Some(payload);
    unsafe {
        let _ = PostMessageW(HWND(WINDOW.load(SeqCst) as *mut _), APP_SET, WPARAM(0), LPARAM(0));
    }
}

/// Another application may hold the clipboard for a moment.
fn retry<T>(mut action: impl FnMut() -> Result<T>) -> Result<T> {
    for _ in 0..10 {
        if let Ok(value) = action() {
            return Ok(value);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    action()
}

fn write(payload: Payload) -> Result<()> {
    let files = matches!(payload, Payload::Files { .. });
    let data = dnd::data_object(payload, Arc::default())?;
    unsafe {
        retry(|| OleSetClipboard(&data))?;
        if !files {
            // Hands the content to Windows, so it outlives this program.
            retry(|| OleFlushClipboard())?;
        }
        OURS.store(GetClipboardSequenceNumber(), SeqCst);
    }
    Ok(())
}

fn read() -> Option<Payload> {
    unsafe {
        // Password managers set this to keep secrets out of clipboard tools.
        if IsClipboardFormatAvailable(RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"))).is_ok() {
            return None;
        }
        // Remote files we placed here offer none of these, so they are never sent back.
        if [CF_HDROP, CF_UNICODETEXT, CF_DIB].iter().all(|f| IsClipboardFormatAvailable(f.0 as u32).is_err()) {
            return None;
        }
        retry(|| dnd::payload_of(&OleGetClipboard()?).ok_or(E_FAIL.into())).ok()
    }
}

fn changed() {
    let ours = unsafe { GetClipboardSequenceNumber() } == OURS.load(SeqCst);
    if !ours && settings::get().clipboard && !link::peers().is_empty() {
        if let Some(payload) = read() {
            link::broadcast(Msg::Clipboard(payload));
        }
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        APP_SET => {
            let payload = INCOMING.lock().unwrap().take();
            if let Some(Err(e)) = payload.map(write) {
                crate::log!("clipboard: {e}");
            }
        }
        WM_CLIPBOARDUPDATE => changed(),
        _ => return DefWindowProcW(window, msg, wp, lp),
    }
    LRESULT(0)
}

pub fn run() -> Result<()> {
    unsafe {
        OleInitialize(None)?;
        let window = input::overlay_window(w!("GlideClipboard"), window_proc, WINDOW_EX_STYLE(0))?;
        WINDOW.store(window.0 as isize, SeqCst);
        AddClipboardFormatListener(window)?;
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{tests::pair, Client, Role};

    /// Overwrites the clipboard, so it only runs on request, in a window station of its own.
    #[test]
    #[ignore]
    fn copies_travel_both_ways_without_echo() {
        let (ours, theirs) = pair([1; 32], [1; 32], Role::ConnectorRequests);
        let (theirs, _) = theirs.unwrap();
        std::thread::spawn(move || crate::net::serve(theirs, crate::files::handler()));
        let ours = ours.unwrap();
        let control = ours.tx.stream().unwrap();
        let sent = link::tests::install("PEER", Client::new(ours, control));
        std::thread::spawn(|| run().unwrap());
        while WINDOW.load(SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        unsafe { OleInitialize(None).unwrap() };
        let wait = Duration::from_millis(700);
        // A thread of its own that ends: a clipboard owner that handles no messages blocks everyone.
        let copy = |payload| {
            let copying = std::thread::spawn(move || unsafe {
                OleInitialize(None).unwrap();
                let data = dnd::data_object(payload, Arc::default()).unwrap();
                retry(|| OleSetClipboard(&data)).unwrap();
                retry(|| OleFlushClipboard()).unwrap();
                drop(data);
                OleUninitialize();
            });
            copying.join().unwrap();
        };
        let current = || retry(|| dnd::payload_of(&unsafe { OleGetClipboard() }?).ok_or(E_FAIL.into())).unwrap();

        copy(Payload::Text("from here ü".into()));
        assert_eq!(sent.recv_timeout(wait).unwrap(), Msg::Clipboard(Payload::Text("from here ü".into())));
        while sent.recv_timeout(wait).is_ok() {}

        set(Payload::Text("from there".into()));
        assert!(sent.recv_timeout(wait).is_err(), "echoed");
        assert_eq!(current(), Payload::Text("from there".into()));

        let file = std::env::temp_dir().join(format!("glide-clip-{:x}", crate::random_u64()));
        std::fs::write(&file, b"x").unwrap();
        let id = crate::files::offer(vec![file.clone()]);
        copy(Payload::Files { origin: settings::my_name(), id });
        assert!(matches!(sent.recv_timeout(wait).unwrap(), Msg::Clipboard(Payload::Files { origin, .. }) if origin == settings::my_name()));
        while sent.recv_timeout(wait).is_ok() {}
        set(Payload::Files { origin: "PEER".into(), id });
        assert!(sent.recv_timeout(wait).is_err(), "echoed files");
        assert!(dnd::payload_of(&unsafe { OleGetClipboard() }.unwrap()).is_none(), "remote files must not look local");
        std::fs::remove_file(&file).unwrap();
    }
}
