//! The Windows service behind `guard`. It exists only while an administrator allows it.

use crate::guard::{self, Clients, Event, Report};
use crate::net::Key;
use crate::{install, log, update};
use std::fs::File;
use std::io;
use std::net::TcpListener;
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::SeqCst};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use windows::core::{s, w, Result, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Registry::*;
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::*;

const NAME: PCWSTR = w!("GlideProtected");
const SECRETS: PCWSTR = w!("SOFTWARE\\Glide\\Protected");
const POLICY: PCWSTR = w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System");
const POLICY_VALUE: PCWSTR = w!("SoftwareSASGeneration");
const ABSENT: u32 = u32::MAX;

// ---- registry ----

fn read_value<T: Default>(path: PCWSTR, name: PCWSTR, kind: REG_ROUTINE_FLAGS) -> Option<T> {
    let (mut value, mut size) = (T::default(), size_of::<T>() as u32);
    let read = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, path, name, kind, None, Some(&mut value as *mut T as *mut _), Some(&mut size)) };
    (read.is_ok() && size as usize == size_of::<T>()).then_some(value)
}

fn write_value<T>(path: PCWSTR, name: PCWSTR, kind: REG_VALUE_TYPE, value: &T) -> Result<()> {
    unsafe { RegSetKeyValueW(HKEY_LOCAL_MACHINE, path, name, kind.0, Some(value as *const T as *const _), size_of::<T>() as u32) }.ok()
}

fn stored_key() -> Option<Key> {
    read_value(SECRETS, w!("Key"), RRF_RT_REG_BINARY)
}

/// Creates the registry key that only administrators and the system can open.
fn create_secrets() -> Result<()> {
    unsafe {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(w!("O:BAD:P(A;OICI;KA;;;SY)(A;OICI;KA;;;BA)"), SDDL_REVISION_1, &mut descriptor, None)?;
        let access = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: descriptor.0, ..Default::default() };
        let mut key = HKEY::default();
        let created = RegCreateKeyExW(HKEY_LOCAL_MACHINE, SECRETS, 0, None, REG_OPTION_NON_VOLATILE, KEY_ALL_ACCESS, Some(&access), &mut key, None);
        let _ = LocalFree(HLOCAL(descriptor.0));
        created.ok()?;
        RegCloseKey(key).ok()
    }
}

// ---- allowing and forbidding, as administrator ----

fn manager() -> Result<SC_HANDLE> {
    unsafe { OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS) }
}

/// Allows control of protected screens. Returns the key to hand to a controlling PC.
pub fn allow() -> Result<Key> {
    create_secrets()?;
    let key = match stored_key() {
        Some(key) => key,
        None => {
            let mut key: Key = [0; 32];
            getrandom::getrandom(&mut key).map_err(|_| E_FAIL)?;
            write_value(SECRETS, w!("Key"), REG_BINARY, &key)?;
            key
        }
    };
    // Windows ignores Ctrl+Alt+Del from services unless this policy has bit 1.
    let before = read_value::<u32>(POLICY, POLICY_VALUE, RRF_RT_REG_DWORD);
    if before.unwrap_or(0) & 1 == 0 {
        write_value(SECRETS, w!("PolicyBefore"), REG_DWORD, &before.unwrap_or(ABSENT))?;
        write_value(POLICY, POLICY_VALUE, REG_DWORD, &(before.unwrap_or(0) | 1))?;
    }
    unsafe {
        let manager = manager()?;
        let command = HSTRING::from(format!("\"{}\" --service", install::program().display()));
        let service = OpenServiceW(manager, NAME, SERVICE_ALL_ACCESS).or_else(|_| {
            CreateServiceW(
                manager, NAME, w!("Glide protected screens"), SERVICE_ALL_ACCESS, SERVICE_WIN32_OWN_PROCESS, SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL, &command, None, None, None, None, None,
            )
        })?;
        let started = StartServiceW(service, None);
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(manager);
        started.or_else(|e| if e.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() { Ok(()) } else { Err(e) })?;
    }
    Ok(key)
}

pub fn exists() -> bool {
    unsafe {
        let Ok(manager) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else { return false };
        let service = OpenServiceW(manager, NAME, SERVICE_QUERY_STATUS);
        let _ = CloseServiceHandle(manager);
        service.map(|s| CloseServiceHandle(s)).is_ok()
    }
}

unsafe fn stop_service(service: SC_HANDLE) {
    let mut status = SERVICE_STATUS::default();
    let _ = ControlService(service, SERVICE_CONTROL_STOP, &mut status);
    for _ in 0..50 {
        if QueryServiceStatus(service, &mut status).is_err() || status.dwCurrentState == SERVICE_STOPPED {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Makes the service use a replaced program file.
pub fn restart() -> Result<()> {
    unsafe {
        let manager = manager()?;
        if let Ok(service) = OpenServiceW(manager, NAME, SERVICE_ALL_ACCESS) {
            stop_service(service);
            StartServiceW(service, None)?;
            let _ = CloseServiceHandle(service);
        }
        CloseServiceHandle(manager)
    }
}

/// Forbids it again: removes the service and the key, so every PC that had it is shut out.
pub fn forbid() -> Result<()> {
    unsafe {
        let manager = manager()?;
        if let Ok(service) = OpenServiceW(manager, NAME, SERVICE_ALL_ACCESS) {
            stop_service(service);
            DeleteService(service)?;
            let _ = CloseServiceHandle(service);
        }
        let _ = CloseServiceHandle(manager);
        match read_value::<u32>(SECRETS, w!("PolicyBefore"), RRF_RT_REG_DWORD) {
            Some(ABSENT) => RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, POLICY, POLICY_VALUE).ok()?,
            Some(before) => write_value(POLICY, POLICY_VALUE, REG_DWORD, &before)?,
            None => {}
        }
        let deleted = RegDeleteTreeW(HKEY_LOCAL_MACHINE, SECRETS);
        if deleted == ERROR_FILE_NOT_FOUND { Ok(()) } else { deleted.ok() }
    }
}

// ---- the service itself ----

static STATUS: AtomicIsize = AtomicIsize::new(0);
static STOP: AtomicBool = AtomicBool::new(false);

fn set_state(state: SERVICE_STATUS_CURRENT_STATE) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
        ..Default::default()
    };
    unsafe {
        let _ = SetServiceStatus(SERVICE_STATUS_HANDLE(STATUS.load(SeqCst) as *mut _), &status);
    }
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut core::ffi::c_void, _: *mut core::ffi::c_void) -> u32 {
    if code == SERVICE_CONTROL_STOP || code == SERVICE_CONTROL_SHUTDOWN {
        STOP.store(true, SeqCst);
    }
    0
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    let Ok(handle) = RegisterServiceCtrlHandlerExW(NAME, Some(control), None) else { return };
    STATUS.store(handle.0 as isize, SeqCst);
    set_state(SERVICE_RUNNING);
    log::open(install::folder().join("service.log"));
    log!("service {} started", env!("CARGO_PKG_VERSION"));
    if let Err(e) = work() {
        log!("service failed: {e}");
    }
    set_state(SERVICE_STOPPED);
}

pub fn run() -> Result<()> {
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(NAME.0 as *mut _), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
}

/// Installs updates that the user's Glide hands over. It may be anyone's program, so only the
/// signature counts.
fn take_updates(listener: TcpListener) {
    for stream in listener.incoming().flatten() {
        match update::receive(stream, install::put_in_place) {
            Ok(()) => {
                log!("installed an update");
                // The new program does it, because a service cannot start itself again.
                if let Err(e) = std::process::Command::new(install::program()).arg("--restart-service").spawn() {
                    log!("the service still runs the old version: {e}");
                }
            }
            Err(e) => log!("refused an update: {e}"),
        }
    }
}

fn work() -> io::Result<()> {
    let key = stored_key().ok_or_else(|| io::Error::other("no key; allow protected screens again"))?;
    let listener = TcpListener::bind(("0.0.0.0", guard::PORT))?;
    let clients = Arc::new(Mutex::new(Clients::default()));
    let (tx, rx) = channel();
    let shared = clients.clone();
    thread::spawn(move || {
        guard::host(listener, key, shared, move |event| {
            if event == Event::SecureAttention {
                secure_attention();
            } else {
                let _ = tx.send(event);
            }
        })
    });
    match update::receiver() {
        Ok(listener) => drop(thread::spawn(move || take_updates(listener))),
        Err(e) => log!("updates cannot be installed without asking: {e}"),
    }
    while !STOP.load(SeqCst) {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        // No session while users are being switched.
        if session == u32::MAX {
            thread::sleep(Duration::from_millis(500));
            continue;
        }
        let (process, mut stdin, mut stdout) = match unsafe { start_agent(session) } {
            Ok(started) => started,
            Err(e) => {
                log!("agent did not start: {e}");
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };
        log!("agent runs in session {session}");
        let listening = clients.clone();
        thread::spawn(move || {
            while let Ok(report) = guard::read_pipe::<Report>(&mut stdout) {
                guard::tell(&listening, report);
            }
        });
        loop {
            if let Ok(event) = rx.recv_timeout(Duration::from_millis(200)) {
                if guard::write_pipe(&mut stdin, &event).is_err() {
                    break;
                }
            }
            let ended = unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0;
            if ended || STOP.load(SeqCst) || unsafe { WTSGetActiveConsoleSessionId() } != session {
                break;
            }
        }
        // The agent lets go of everything and ends when its input closes.
        drop(stdin);
        unsafe {
            if WaitForSingleObject(process, 2000) != WAIT_OBJECT_0 {
                let _ = TerminateProcess(process, 1);
            }
            let _ = CloseHandle(process);
        }
        thread::sleep(Duration::from_millis(200));
    }
    log!("service ended");
    Ok(())
}

/// Starts the agent as SYSTEM in the session that is on the screen.
unsafe fn start_agent(session: u32) -> Result<(HANDLE, File, File)> {
    let mut own = HANDLE::default();
    OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own)?;
    let mut token = HANDLE::default();
    let copied = DuplicateTokenEx(own, TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut token);
    let _ = CloseHandle(own);
    copied?;
    let result = start_with(token, session);
    let _ = CloseHandle(token);
    result
}

unsafe fn start_with(token: HANDLE, session: u32) -> Result<(HANDLE, File, File)> {
    SetTokenInformation(token, TokenSessionId, &session as *const u32 as *const _, 4)?;
    let inherit = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, bInheritHandle: TRUE, ..Default::default() };
    let (mut in_read, mut in_write, mut out_read, mut out_write) = Default::default();
    CreatePipe(&mut in_read, &mut in_write, Some(&inherit), 0)?;
    CreatePipe(&mut out_read, &mut out_write, Some(&inherit), 0)?;
    // Our ends stay ours: a copy inside the agent would keep its input open for ever.
    SetHandleInformation(in_write, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))?;
    SetHandleInformation(out_read, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))?;
    let desktop = HSTRING::from("winsta0\\default");
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_ptr() as *mut _),
        dwFlags: STARTF_USESTDHANDLES,
        hStdInput: in_read,
        hStdOutput: out_write,
        hStdError: out_write,
        ..Default::default()
    };
    let program = HSTRING::from(install::program().as_path());
    let mut command: Vec<u16> = format!("\"{}\" --agent\0", install::program().display()).encode_utf16().collect();
    let mut process = PROCESS_INFORMATION::default();
    let created = CreateProcessAsUserW(
        token, &program, PWSTR(command.as_mut_ptr()), None, None, true, CREATE_NO_WINDOW, None, None, &startup, &mut process,
    );
    let _ = CloseHandle(in_read);
    let _ = CloseHandle(out_write);
    let (stdin, stdout) = (File::from_raw_handle(in_write.0), File::from_raw_handle(out_read.0));
    created?;
    let _ = CloseHandle(process.hThread);
    Ok((process.hProcess, stdin, stdout))
}

fn secure_attention() {
    unsafe {
        let send = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok().and_then(|dll| GetProcAddress(dll, s!("SendSAS")));
        match send {
            Some(send) => std::mem::transmute::<_, unsafe extern "system" fn(BOOL)>(send)(FALSE),
            None => log!("this Windows cannot send Ctrl+Alt+Del"),
        }
    }
}
