//! OLE drag and drop on both ends.
//!
//! Receiving: `drag_in` replays the drag as a real local OLE drag whose data object fetches
//! file contents from the peer only when the drop target reads them.
//! Sending: `Catcher` is the drop target shown at the screen edge that captures what is dragged.

use crate::files::{self, is_safe, Entry, CHUNK};
use crate::net::{Payload, Request};
use crate::{input, link, log, settings};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{implement, w, Error, Result, HRESULT, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Text travels on the control connection, so keep it small enough not to delay the mouse.
const MAX_TEXT: usize = 4 << 20;
/// Room for an uncompressed 8K screenshot.
const MAX_IMAGE: usize = 160 << 20;

/// How long a copy waits for a lost connection to return before it fails.
const PATIENCE: Duration = Duration::from_secs(30);

fn fail(text: String) -> Error {
    log!("transfer failed: {text}");
    Error::new(E_FAIL, text)
}

/// Asks the PC that has the content. Requests name exact offsets, so after a lost connection
/// a copy simply carries on where it was.
fn request(origin: &str, request: &Request, patience: Duration) -> Result<Vec<u8>> {
    let deadline = Instant::now() + patience;
    loop {
        if let Some(client) = link::client(origin) {
            if let Ok(reply) = client.lock().unwrap().call(request) {
                return reply.map_err(fail);
            }
        }
        if Instant::now() >= deadline {
            return Err(fail(format!("{origin} is not connected")));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn format(name: PCWSTR) -> u16 {
    unsafe { RegisterClipboardFormatW(name) as u16 }
}

fn formatetc(format: u16, index: i32, tymed: TYMED) -> FORMATETC {
    FORMATETC { cfFormat: format, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: index, tymed: tymed.0 as u32 }
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
pub struct RemoteFiles {
    origin: String,
    drag: u64,
    entries: Mutex<Option<Arc<Vec<Entry>>>>,
    /// True while the drop target copies in the background.
    busy: Arc<AtomicBool>,
}

impl RemoteFiles {
    pub fn new(origin: String, drag: u64, busy: Arc<AtomicBool>) -> Self {
        RemoteFiles { origin, drag, entries: Mutex::new(None), busy }
    }

    fn entries(&self) -> Result<Arc<Vec<Entry>>> {
        let mut cached = self.entries.lock().unwrap();
        if cached.is_none() {
            let data = request(&self.origin, &Request::List { drag: self.drag }, Duration::ZERO)?;
            let list: Vec<Entry> = postcard::from_bytes(&data).map_err(|e| Error::new(E_FAIL, e.to_string()))?;
            if let Some(entry) = list.iter().find(|e| !is_safe(&e.rel)) {
                log!("peer sent an unsafe path: {:?}", entry.rel);
                return Err(E_ACCESSDENIED.into());
            }
            *cached = Some(Arc::new(list));
        }
        Ok(cached.clone().unwrap())
    }

    /// Builds a FILEGROUPDESCRIPTORW: a u32 count followed by packed descriptors.
    fn descriptors(&self) -> Result<HGLOBAL> {
        let entries = self.entries()?;
        unsafe {
            let size = 4 + entries.len() * size_of::<FILEDESCRIPTORW>();
            let memory = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size)?;
            let base = GlobalLock(memory) as *mut u8;
            (base as *mut u32).write_unaligned(entries.len() as u32);
            let first = base.add(4) as *mut FILEDESCRIPTORW;
            for (i, entry) in entries.iter().enumerate() {
                let mut fd = FILEDESCRIPTORW {
                    dwFlags: (FD_ATTRIBUTES.0 | FD_FILESIZE.0 | FD_WRITESTIME.0 | FD_PROGRESSUI.0 | FD_UNICODE.0) as u32,
                    dwFileAttributes: if entry.dir { FILE_ATTRIBUTE_DIRECTORY.0 } else { FILE_ATTRIBUTE_NORMAL.0 },
                    nFileSizeHigh: (entry.size >> 32) as u32,
                    nFileSizeLow: entry.size as u32,
                    ftLastWriteTime: FILETIME { dwLowDateTime: entry.mtime as u32, dwHighDateTime: (entry.mtime >> 32) as u32 },
                    ..Default::default()
                };
                let mut name = [0u16; 260];
                for (slot, unit) in name.iter_mut().zip(entry.rel.encode_utf16()) {
                    *slot = unit;
                }
                fd.cFileName = name;
                first.add(i).write_unaligned(fd);
            }
            let _ = GlobalUnlock(memory);
            Ok(memory)
        }
    }
}

impl IDataObject_Impl for RemoteFiles_Impl {
    fn GetData(&self, wanted: *const FORMATETC) -> Result<STGMEDIUM> {
        let wanted = unsafe { *wanted };
        if self.QueryGetData(&wanted) != S_OK {
            return Err(DV_E_FORMATETC.into());
        }
        let (tymed, u) = if wanted.cfFormat == format(CFSTR_FILEDESCRIPTORW) {
            (TYMED_HGLOBAL, STGMEDIUM_0 { hGlobal: self.descriptors()? })
        } else {
            let entries = self.entries()?;
            // Some targets pass -1 when there is a single file.
            let index = wanted.lindex.max(0) as usize;
            let entry = entries.get(index).filter(|e| !e.dir).ok_or(Error::from(DV_E_LINDEX))?;
            let stream: IStream = RemoteStream {
                origin: self.origin.clone(),
                drag: self.drag,
                index: index as u32,
                size: entry.size,
                state: Mutex::new((0, 0, Vec::new())),
            }
            .into();
            (TYMED_ISTREAM, STGMEDIUM_0 { pstm: ManuallyDrop::new(Some(stream)) })
        };
        Ok(STGMEDIUM { tymed: tymed.0 as u32, u, pUnkForRelease: ManuallyDrop::new(None) })
    }

    fn QueryGetData(&self, wanted: *const FORMATETC) -> HRESULT {
        let wanted = unsafe { *wanted };
        let tymed = if wanted.cfFormat == format(CFSTR_FILEDESCRIPTORW) {
            TYMED_HGLOBAL
        } else if wanted.cfFormat == format(CFSTR_FILECONTENTS) {
            TYMED_ISTREAM
        } else {
            return DV_E_FORMATETC;
        };
        if wanted.tymed & tymed.0 as u32 != 0 { S_OK } else { DV_E_TYMED }
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        unsafe {
            SHCreateStdEnumFmtEtc(&[
                formatetc(format(CFSTR_FILEDESCRIPTORW), -1, TYMED_HGLOBAL),
                formatetc(format(CFSTR_FILECONTENTS), -1, TYMED_ISTREAM),
            ])
        }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        unsafe { (*out).ptd = std::ptr::null_mut() };
        E_NOTIMPL
    }
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Option<&IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// Lets Explorer copy on its own thread with its normal progress and conflict dialogs.
impl IDataObjectAsyncCapability_Impl for RemoteFiles_Impl {
    fn SetAsyncMode(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(TRUE)
    }
    fn StartOperation(&self, _: Option<&IBindCtx>) -> Result<()> {
        self.busy.store(true, SeqCst);
        Ok(())
    }
    fn InOperation(&self) -> Result<BOOL> {
        Ok(self.busy.load(SeqCst).into())
    }
    fn EndOperation(&self, _: HRESULT, _: Option<&IBindCtx>, _: u32) -> Result<()> {
        self.busy.store(false, SeqCst);
        Ok(())
    }
}

#[implement(IStream)]
struct RemoteStream {
    origin: String,
    drag: u64,
    index: u32,
    size: u64,
    /// Read position, offset of the buffered chunk, buffered chunk.
    state: Mutex<(u64, u64, Vec<u8>)>,
}

impl ISequentialStream_Impl for RemoteStream_Impl {
    fn Read(&self, out: *mut c_void, wanted: u32, read: *mut u32) -> HRESULT {
        let mut state = self.state.lock().unwrap();
        let (position, start, buffer) = &mut *state;
        let mut done = 0usize;
        let mut result = S_OK;
        while done < wanted as usize && *position < self.size {
            if *position < *start || *position >= *start + buffer.len() as u64 {
                let len = CHUNK.min((self.size - *position).min(CHUNK as u64) as u32);
                let wanted = Request::Read { drag: self.drag, index: self.index, offset: *position, len };
                match request(&self.origin, &wanted, PATIENCE) {
                    // A short reply means the source shrank: fail instead of writing a truncated copy.
                    Ok(data) if data.len() == len as usize => (*start, *buffer) = (*position, data),
                    Ok(_) => {
                        log!("transfer failed: source file changed while copying");
                        result = STG_E_READFAULT;
                        break;
                    }
                    Err(e) => {
                        result = e.code();
                        break;
                    }
                }
            }
            let available = &buffer[(*position - *start) as usize..];
            let n = available.len().min(wanted as usize - done);
            unsafe { std::ptr::copy_nonoverlapping(available.as_ptr(), (out as *mut u8).add(done), n) };
            done += n;
            *position += n as u64;
        }
        if !read.is_null() {
            unsafe { *read = done as u32 };
        }
        result
    }

    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for RemoteStream_Impl {
    fn Seek(&self, distance: i64, origin: STREAM_SEEK, new_position: *mut u64) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => state.0,
            _ => self.size,
        };
        state.0 = base.checked_add_signed(distance).ok_or(Error::from(STG_E_INVALIDFUNCTION))?;
        if !new_position.is_null() {
            unsafe { *new_position = state.0 };
        }
        Ok(())
    }
    fn Stat(&self, out: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        unsafe { *out = STATSTG { r#type: STGTY_STREAM.0 as u32, cbSize: self.size, ..Default::default() } };
        Ok(())
    }
    fn SetSize(&self, _: u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn CopyTo(&self, _: Option<&IStream>, _: u64, _: *mut u64, _: *mut u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }
    fn Revert(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Clone(&self) -> Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

const IDLE: u8 = 0;
/// The helper window is being set up; the button is not down yet on this machine.
const STARTING: u8 = 1;
const ACTIVE: u8 = 2;
const RELEASED: u8 = 3;
static PHASE: AtomicU8 = AtomicU8::new(IDLE);
/// What the drag running here carries.
static CARRIED: Mutex<Option<Payload>> = Mutex::new(None);
static CANCEL: AtomicBool = AtomicBool::new(false);
static HELPER_PRESSED: AtomicBool = AtomicBool::new(false);

/// The payload of the drag running here, unless it is already being cancelled.
pub fn dragging() -> Option<Payload> {
    if CANCEL.load(SeqCst) { None } else { CARRIED.lock().unwrap().clone() }
}

/// The user let go before the local drag began. Returns true if that ended the drag.
pub fn abort_pending() -> bool {
    PHASE.compare_exchange(STARTING, RELEASED, SeqCst, SeqCst).is_ok()
}

/// The drag loop notices this on its next mouse or key event.
pub fn cancel_drag_in() {
    CANCEL.store(true, SeqCst);
}

#[implement(IDropSource)]
struct Source;

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() || CANCEL.load(SeqCst) {
            DRAGDROP_S_CANCEL
        } else if keys.0 & MK_LBUTTON.0 == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }
    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

unsafe extern "system" fn helper_proc(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_LBUTTONDOWN {
        HELPER_PRESSED.store(true, SeqCst);
        return LRESULT(0);
    }
    DefWindowProcW(window, msg, w, l)
}

/// Continues another PC's drag on this one, with the cursor at `at`.
pub fn drag_in(payload: Payload, at: (i32, i32)) {
    // Its own thread: DoDragDrop is modal, and the thread must then pump COM calls while Explorer copies.
    std::thread::spawn(move || unsafe {
        // A drag that just moved on from here may need a moment to end.
        let started = Instant::now();
        while PHASE.compare_exchange(IDLE, STARTING, SeqCst, SeqCst).is_err() {
            if started.elapsed() > Duration::from_secs(1) {
                return log!("incoming drag ignored: another one is still running");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        CANCEL.store(false, SeqCst);
        HELPER_PRESSED.store(false, SeqCst);
        *CARRIED.lock().unwrap() = Some(payload.clone());
        if let Err(e) = OleInitialize(None).and_then(|_| run_drag(payload, at)) {
            log!("incoming drag failed: {e}");
            finish_drag();
        }
        OleUninitialize();
    });
}

fn finish_drag() {
    *CARRIED.lock().unwrap() = None;
    PHASE.store(IDLE, SeqCst);
}

unsafe fn pump(timeout: Duration, mut keep_going: impl FnMut() -> bool) {
    let deadline = Instant::now().checked_add(timeout);
    while keep_going() && deadline.is_none_or(|d| Instant::now() < d) {
        MsgWaitForMultipleObjectsEx(None, 50, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&msg);
        }
    }
}

unsafe fn run_drag(drag: Payload, at: (i32, i32)) -> Result<()> {
    // DoDragDrop only works on a thread that owns the pressed mouse button, so an invisible
    // full-screen window takes an injected press first.
    let helper = input::overlay_window(w!("GlideDragHelper"), helper_proc, WINDOW_EX_STYLE(0))?;
    input::place_overlay(helper, input::desktop());
    input::warp(at);
    if PHASE.compare_exchange(STARTING, ACTIVE, SeqCst, SeqCst).is_err() || !input::drag_wanted() {
        finish_drag();
        let _ = DestroyWindow(helper);
        return Ok(());
    }
    input::press_for_drag();
    // Released in the meantime: without this the button would stay down.
    if !input::drag_wanted() {
        input::release_for_drag();
    }
    pump(Duration::from_secs(1), || !HELPER_PRESSED.load(SeqCst));
    let _ = ShowWindow(helper, SW_HIDE);
    if !HELPER_PRESSED.load(SeqCst) {
        input::release_for_drag();
        let _ = DestroyWindow(helper);
        return Err(Error::new(E_FAIL, "the mouse press did not reach the drag helper"));
    }
    let busy = Arc::new(AtomicBool::new(false));
    let data = data_object(drag, busy.clone())?;
    let source: IDropSource = Source.into();
    let mut effect = DROPEFFECT_NONE;
    let result = DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect);
    // From here on another drag may start while this one is still copying.
    finish_drag();
    log!("drag {}", if result == DRAGDROP_S_DROP { "dropped" } else { "cancelled" });
    // A lost connection fails the reads, which makes Explorer end the operation.
    pump(Duration::MAX, || busy.load(SeqCst));
    let _ = DestroyWindow(helper);
    Ok(())
}

/// The data object that hands a peer's payload to local applications.
pub fn data_object(payload: Payload, busy: Arc<AtomicBool>) -> Result<IDataObject> {
    let (format, bytes) = match payload {
        // Our own files came back: hand out the originals.
        Payload::Files { origin, id } if origin == settings::my_name() => (CF_HDROP.0, path_list(&files::roots(id))),
        Payload::Files { origin, id } => return Ok(RemoteFiles::new(origin, id, busy).into()),
        Payload::Text(text) => (CF_UNICODETEXT.0, text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()),
        Payload::Image { origin, id, size } => (CF_DIB.0, fetch_image(&origin, id, size)?),
    };
    unsafe {
        let data: IDataObject = SHCreateDataObject(None, None, None)?;
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), GlobalLock(memory) as *mut u8, bytes.len());
        let _ = GlobalUnlock(memory);
        let mut medium = STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: memory }, ..Default::default() };
        // On success the data object owns the memory.
        if let Err(e) = data.SetData(&formatetc(format, -1, TYMED_HGLOBAL), &medium, true) {
            ReleaseStgMedium(&mut medium);
            return Err(e);
        }
        Ok(data)
    }
}

/// A DROPFILES structure followed by the paths.
fn path_list(paths: &[PathBuf]) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    let mut bytes = Vec::new();
    for field in [20u32, 0, 0, 0, 1] {
        bytes.extend(field.to_le_bytes());
    }
    for path in paths {
        bytes.extend(path.as_os_str().encode_wide().chain([0]).flat_map(u16::to_le_bytes));
    }
    bytes.extend([0, 0]);
    bytes
}

fn fetch_image(origin: &str, id: u64, size: u64) -> Result<Vec<u8>> {
    if origin == settings::my_name() {
        return files::image(id, 0, usize::MAX).map_err(|e| fail(e.to_string()));
    }
    if size > MAX_IMAGE as u64 {
        return Err(Error::new(E_FAIL, "image is too large"));
    }
    let mut data = Vec::new();
    while (data.len() as u64) < size {
        let chunk = request(origin, &Request::Image { id, offset: data.len() as u64 }, Duration::ZERO)?;
        if chunk.is_empty() {
            return Err(Error::new(E_FAIL, "image arrived incomplete"));
        }
        data.extend(chunk);
    }
    Ok(data)
}

/// What a local drag or the clipboard holds: files if there are any, else text, else an image.
pub fn payload_of(data: &IDataObject) -> Option<Payload> {
    let origin = settings::my_name();
    let paths = paths_of(data);
    if !paths.is_empty() {
        return Some(Payload::Files { origin, id: files::offer(paths) });
    }
    let Some(text) = text_of(data) else {
        let image = bytes_of(data, CF_DIB.0).filter(|d| !d.is_empty())?;
        if image.len() > MAX_IMAGE {
            log!("image over {} MB is not shared", MAX_IMAGE >> 20);
            return None;
        }
        let size = image.len() as u64;
        return Some(Payload::Image { origin, id: files::offer_image(image), size });
    };
    if text.len() > MAX_TEXT {
        log!("text over {} MB is not shared", MAX_TEXT >> 20);
        return None;
    }
    (!text.is_empty()).then_some(Payload::Text(text))
}

fn text_of(data: &IDataObject) -> Option<String> {
    let bytes = bytes_of(data, CF_UNICODETEXT.0)?;
    let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
    Some(String::from_utf16_lossy(&units))
}

fn bytes_of(data: &IDataObject, format: u16) -> Option<Vec<u8>> {
    unsafe {
        let mut medium = data.GetData(&formatetc(format, -1, TYMED_HGLOBAL)).ok()?;
        let memory = medium.u.hGlobal;
        let start = GlobalLock(memory) as *const u8;
        let bytes = (!start.is_null()).then(|| std::slice::from_raw_parts(start, GlobalSize(memory)).to_vec());
        let _ = GlobalUnlock(memory);
        ReleaseStgMedium(&mut medium);
        bytes
    }
}

fn paths_of(data: &IDataObject) -> Vec<PathBuf> {
    unsafe {
        let Ok(mut medium) = data.GetData(&formatetc(CF_HDROP.0, -1, TYMED_HGLOBAL)) else {
            return Vec::new();
        };
        let drop = HDROP(medium.u.hGlobal.0);
        let paths = (0..DragQueryFileW(drop, u32::MAX, None))
            .map(|i| {
                let mut name = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                let len = DragQueryFileW(drop, i, Some(&mut name)) as usize;
                PathBuf::from(<std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&name[..len]))
            })
            .collect();
        ReleaseStgMedium(&mut medium);
        paths
    }
}

#[implement(IDropTarget)]
pub struct Catcher;

impl IDropTarget_Impl for Catcher_Impl {
    fn DragEnter(&self, data: Option<&IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let payload = data.and_then(payload_of);
        unsafe { *effect &= if payload.is_some() { DROPEFFECT_COPY } else { DROPEFFECT_NONE } };
        if let Some(payload) = payload {
            input::drag_caught(payload);
        }
        Ok(())
    }
    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        // Only ever a copy, so the source application never deletes the originals.
        unsafe { *effect &= DROPEFFECT_COPY };
        Ok(())
    }
    fn DragLeave(&self) -> Result<()> {
        input::drag_ended();
        Ok(())
    }
    fn Drop(&self, _: Option<&IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let taken = input::drag_ended();
        unsafe { *effect &= if taken { DROPEFFECT_COPY } else { DROPEFFECT_NONE } };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{self, Client};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use windows::core::{Interface, HSTRING};

    /// The connected PC is global, so tests that install one take turns.
    static TURN: Mutex<()> = Mutex::new(());

    fn connect_to(handler: impl FnMut(Request) -> std::io::Result<Vec<u8>> + Send + 'static) {
        let (client, server) = net::tests::pair([3; 32], [3; 32], net::Role::ConnectorRequests);
        let client = client.unwrap();
        let control = client.tx.stream().unwrap();
        link::tests::install("PEER", Client::new(client, control));
        std::thread::spawn(move || net::serve(server.unwrap().0, handler));
    }

    fn bind<T: Interface>(path: &Path, handler: &windows::core::GUID) -> T {
        unsafe {
            let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).unwrap();
            item.BindToHandler(None, handler).unwrap()
        }
    }

    fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        let mut found = BTreeMap::new();
        let mut todo = vec![root.to_path_buf()];
        while let Some(dir) = todo.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                if path.is_dir() {
                    found.insert(rel, None);
                    todo.push(path);
                } else {
                    found.insert(rel, Some(fs::read(&path).unwrap()));
                }
            }
        }
        found
    }

    /// Captures paths from a real shell drag object, then drops the remote copy onto a real
    /// shell folder: everything except the mouse and the second machine.
    #[test]
    fn shell_copies_a_dragged_tree() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("glide-test-{:x}", crate::random_u64()));
        let (from, to) = (base.join("from"), base.join("to"));
        fs::create_dir_all(from.join("Ordner ü\\deep")).unwrap();
        fs::create_dir_all(from.join("Ordner ü\\empty")).unwrap();
        fs::create_dir_all(&to).unwrap();
        let big: Vec<u8> = (0..3 * CHUNK + 12345).map(|i| (i * 7 + i / 251) as u8).collect();
        fs::write(from.join("Ordner ü\\deep\\big.bin"), &big).unwrap();
        fs::write(from.join("Ordner ü\\zero.txt"), b"").unwrap();

        unsafe { OleInitialize(None).unwrap() };
        let local: IDataObject = bind(&from.join("Ordner ü"), &BHID_DataObject);
        let paths = paths_of(&local);
        assert_eq!(paths, [from.join("Ordner ü")]);

        connect_to(files::handler());
        let busy = Arc::new(AtomicBool::new(false));
        let data: IDataObject = RemoteFiles::new("PEER".into(), files::offer(paths), busy.clone()).into();
        let folder: IDropTarget = bind(&to, &BHID_SFUIObject);
        let at = POINTL::default();
        let mut effect = DROPEFFECT_COPY;
        unsafe {
            folder.DragEnter(&data, MK_LBUTTON, at, &mut effect).unwrap();
            assert_eq!(effect, DROPEFFECT_COPY);
            folder.Drop(&data, MODIFIERKEYS_FLAGS(0), at, &mut effect).unwrap();
            let expected = tree(&from);
            pump(Duration::from_secs(20), || busy.load(SeqCst) || tree(&to).len() < expected.len());
            assert!(!busy.load(SeqCst), "copy did not finish");
        }
        let same = tree(&from) == tree(&to);
        fs::remove_dir_all(&base).unwrap();
        assert!(same, "copied tree differs");
    }

    #[test]
    fn text_survives_a_data_object() {
        unsafe { OleInitialize(None).unwrap() };
        let text = Payload::Text("Grüße \u{1F600}\r\nline 2".into());
        assert_eq!(payload_of(&data_object(text.clone(), Arc::default()).unwrap()), Some(text));
        assert_eq!(payload_of(&data_object(Payload::Text(String::new()), Arc::default()).unwrap()), None);
    }

    #[test]
    fn image_crosses_the_file_channel() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { OleInitialize(None).unwrap() };
        connect_to(files::handler());
        let image: Vec<u8> = (0..2 * CHUNK + 400).map(|i| (i / 3) as u8).collect();
        let size = image.len() as u64;
        let data = data_object(Payload::Image { origin: "PEER".into(), id: files::offer_image(image.clone()), size }, Arc::default()).unwrap();
        assert_eq!(bytes_of(&data, CF_DIB.0).unwrap()[..image.len()], image);
        assert!(matches!(payload_of(&data), Some(Payload::Image { .. })));
        assert!(data_object(Payload::Image { origin: "PEER".into(), id: 1, size: 10 }, Arc::default()).is_err());
    }

    #[test]
    fn own_files_come_back_as_the_originals() {
        unsafe { OleInitialize(None).unwrap() };
        let paths = vec![PathBuf::from("C:\\a b.txt"), PathBuf::from("C:\\ü")];
        let payload = Payload::Files { origin: settings::my_name(), id: files::offer(paths.clone()) };
        assert_eq!(paths_of(&data_object(payload, Arc::default()).unwrap()), paths);
    }

    /// The connection breaks in the middle of a file and comes back.
    #[test]
    fn copies_resume_after_a_lost_connection() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let path = std::env::temp_dir().join(format!("glide-resume-{:x}", crate::random_u64()));
        let content: Vec<u8> = (0..3 * CHUNK + 7).map(|i| (i / 5) as u8).collect();
        fs::write(&path, &content).unwrap();
        let id = files::offer(vec![path.clone()]);
        connect_to(files::handler());
        let object: IDataObject = RemoteFiles::new("PEER".into(), id, Arc::default()).into();
        unsafe {
            let mut medium = object.GetData(&formatetc(format(CFSTR_FILECONTENTS), 0, TYMED_ISTREAM)).unwrap();
            let stream = (*medium.u.pstm).clone().unwrap();
            let mut copy = vec![0u8; content.len()];
            let (first, second) = copy.split_at_mut(CHUNK as usize + 5);
            assert_eq!(stream.Read(first.as_mut_ptr().cast(), first.len() as u32, None), S_OK);
            link::tests::break_connection("PEER");
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(500));
                connect_to(files::handler());
            });
            assert_eq!(stream.Read(second.as_mut_ptr().cast(), second.len() as u32, None), S_OK);
            assert!(copy == content);
            ReleaseStgMedium(&mut medium);
        }
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn hostile_paths_and_short_reads_fail() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        fn list(rel: &str) -> std::io::Result<Vec<u8>> {
            Ok(postcard::to_stdvec(&vec![Entry { rel: rel.into(), size: 10, mtime: 0, dir: false }]).unwrap())
        }
        let descriptors = formatetc(format(CFSTR_FILEDESCRIPTORW), -1, TYMED_HGLOBAL);
        let contents = formatetc(format(CFSTR_FILECONTENTS), 0, TYMED_ISTREAM);
        let object = || -> IDataObject { RemoteFiles::new("PEER".into(), 1, Arc::default()).into() };

        connect_to(|_| list("..\\evil.exe"));
        assert_eq!(unsafe { object().GetData(&descriptors) }.err().unwrap().code(), E_ACCESSDENIED);

        connect_to(|request| match request {
            Request::List { .. } => list("ok.txt"),
            _ => Ok(vec![0; 4]),
        });
        unsafe {
            let mut medium = object().GetData(&contents).unwrap();
            let stream = (*medium.u.pstm).clone().unwrap();
            let (mut buffer, mut read) = ([0u8; 10], 0);
            assert_eq!(stream.Read(buffer.as_mut_ptr().cast(), 10, Some(&mut read)), STG_E_READFAULT);
            ReleaseStgMedium(&mut medium);
        }
    }
}
