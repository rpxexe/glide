//! Finding newer signed releases, on paired PCs or at a web address, and applying them.

use crate::net::{self, bad, Key};
use crate::signing::{check, parse_version, Version};
use crate::{dnd, files, input, install, link, log, service, settings};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::core::{w, Error, HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

pub const SIGNATURE_FILE: &str = "glide.sig";
const PUBLIC: &str = include_str!("../update.pub");
const LARGEST: usize = 64 << 20;
/// Always leads to the newest release. Contacted only when the user asks for a check.
const GITHUB: &str = "https://github.com/rpxexe/glide/releases/latest/download";
/// How long to leave the website alone, and a paired PC that connects again.
const EVERY: Duration = Duration::from_secs(6 * 3600);
const ASK_AGAIN: Duration = Duration::from_secs(60);
/// How long nobody may have used this PC before Glide restarts by itself.
const QUIET: Duration = Duration::from_secs(5 * 60);
/// Where the service takes updates, from this PC only.
const RECEIVER: u16 = 24813;
/// First byte of a TCP connection that asks for an update, see `link`.
pub const UPDATE: u8 = 2;

/// Version of a checked update that waits to be applied.
static AVAILABLE: Mutex<Option<Version>> = Mutex::new(None);

pub fn available() -> Option<String> {
    AVAILABLE.lock().unwrap().map(|(a, b, c)| format!("{a}.{b}.{c}"))
}

fn mine() -> Version {
    parse_version(env!("CARGO_PKG_VERSION")).expect("version")
}

pub fn verify(program: &[u8], signature: &[u8]) -> Result<Version, String> {
    check(program, signature, PUBLIC)
}

/// Refuses older releases too, which may have holes that were fixed since.
pub fn verify_newer(program: &[u8], signature: &[u8]) -> Result<Version, String> {
    let version = verify(program, signature)?;
    if version > mine() { Ok(version) } else { Err("not newer than this version".into()) }
}

/// Whether it is worth fetching the program. Not trusted before `verify_newer`.
fn claims_newer(signature: &[u8]) -> bool {
    let known = AVAILABLE.lock().unwrap().unwrap_or(mine());
    std::str::from_utf8(signature).ok().and_then(|t| parse_version(t.lines().next()?)).is_some_and(|v| v > known)
}

/// Gets signature and program through `fetch`, checks them, and keeps them for `apply`.
fn collect(mut fetch: impl FnMut(&str) -> io::Result<Vec<u8>>, from: &str) -> io::Result<()> {
    // One at a time, so that program and signature on the disk belong together.
    static TURN: Mutex<()> = Mutex::new(());
    let _turn = TURN.lock().unwrap();
    let signature = fetch(SIGNATURE_FILE)?;
    if !claims_newer(&signature) {
        return Ok(());
    }
    let program = fetch("glide.exe")?;
    let version = verify_newer(&program, &signature).map_err(io::Error::other)?;
    std::fs::write(settings::dir().join("update.exe"), program)?;
    std::fs::write(settings::dir().join("update.sig"), signature)?;
    *AVAILABLE.lock().unwrap() = Some(version);
    log!("update {version:?} from {from} is ready");
    Ok(())
}

// ---- when the user asks ----

static CHECKING: AtomicBool = AtomicBool::new(false);
/// What the last check found, in words for the user.
static FOUND: Mutex<String> = Mutex::new(String::new());

pub fn found() -> String {
    FOUND.lock().unwrap().clone()
}

/// Asks the connected PCs and GitHub now, in the background. `found` tells how it went.
pub fn check_now() {
    if CHECKING.swap(true, SeqCst) {
        return;
    }
    *FOUND.lock().unwrap() = "Checking\u{2026}".into();
    std::thread::spawn(|| {
        for address in connected() {
            if let Err(e) = collect(|name| ask(address, &link::key(), name), &address.to_string()) {
                log!("no update from {address}: {e}");
            }
        }
        let github = collect(|name| download(&format!("{GITHUB}/{name}")), "GitHub").inspect_err(|e| log!("no update from GitHub: {e}"));
        *FOUND.lock().unwrap() = verdict(available(), github.is_ok());
        CHECKING.store(false, SeqCst);
    });
}

fn verdict(version: Option<String>, github: bool) -> String {
    match version {
        Some(version) => format!("Version {version} is ready. Click \u{201c}Update to {version}\u{201d}."),
        None if github => format!("You have the newest version ({}).", env!("CARGO_PKG_VERSION")),
        // The other PCs alone cannot tell what the newest version is.
        None => "Could not check on GitHub. Is this PC online? The log has the details.".into(),
    }
}

// ---- from paired PCs ----

fn connected() -> Vec<SocketAddr> {
    let port = settings::get().port.0 as u16;
    link::peers().iter().filter_map(|p| link::address(p)).map(|ip| (ip, port).into()).collect()
}

/// Asks a PC of our group, at most once a minute.
pub fn consider(address: SocketAddr, key: Key) {
    static ASKED: Mutex<BTreeMap<SocketAddr, Instant>> = Mutex::new(BTreeMap::new());
    if !settings::get().updates {
        return;
    }
    let mut asked = ASKED.lock().unwrap();
    if asked.get(&address).is_some_and(|t| t.elapsed() < ASK_AGAIN) {
        return;
    }
    asked.insert(address, Instant::now());
    std::thread::spawn(move || {
        if let Err(e) = collect(|name| ask(address, &key, name), &address.to_string()) {
            log!("no update from {address}: {e}");
        }
    });
}

/// Does not depend on `net::VERSION`, so PCs that no longer understand each other can still update.
fn ask(address: SocketAddr, key: &Key, name: &str) -> io::Result<Vec<u8>> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(4))?;
    stream.write_all(&[UPDATE])?;
    let mut conn = net::handshake(stream, key, true)?;
    conn.tx.send(&name)?;
    let mut data = Vec::new();
    loop {
        let part = conn.rx.recv_raw()?;
        if part.is_empty() {
            return Ok(data);
        }
        data.extend(part);
        if data.len() > LARGEST {
            return Err(bad("the update is too large"));
        }
    }
}

/// Sends our own program or signature. An empty reply means there is none.
pub fn serve(stream: TcpStream, key: &Key) -> io::Result<()> {
    let mut conn = net::handshake(stream, key, false)?;
    let name: String = conn.rx.recv()?;
    let program = std::env::current_exe()?;
    let path = match name.as_str() {
        "glide.exe" => program,
        SIGNATURE_FILE => program.with_file_name(SIGNATURE_FILE),
        _ => return Err(bad("unknown file")),
    };
    for part in std::fs::read(path).unwrap_or_default().chunks(1 << 20) {
        conn.tx.send_raw(part)?;
    }
    conn.tx.send_raw(&[])
}

// ---- from the web ----

pub fn start() {
    std::thread::spawn(|| loop {
        let s = settings::get();
        if s.updates && !s.update_url.is_empty() {
            let base = s.update_url.trim_end_matches('/');
            if let Err(e) = collect(|name| download(&format!("{base}/{name}")), base) {
                log!("no update from {base}: {e}");
            }
        }
        std::thread::sleep(EVERY);
    });
    std::thread::spawn(|| {
        for round in 1u32.. {
            std::thread::sleep(Duration::from_secs(30));
            // PCs that stay connected would otherwise never be asked again.
            if round % 20 == 0 {
                connected().into_iter().for_each(|address| consider(address, link::key()));
            }
            if available().is_some() && automatic() && quiet() {
                log!("installing the update");
                if let Err(e) = hand_over(RECEIVER).and_then(|_| restart()) {
                    log!("the update was not installed: {e}");
                    REFUSED.store(true, SeqCst);
                }
            }
        }
    });
}

/// Closes WinHTTP handles on every way out.
struct Handle(*mut core::ffi::c_void);

impl Handle {
    fn new(handle: *mut core::ffi::c_void) -> io::Result<Handle> {
        if handle.is_null() { Err(Error::from_win32().into()) } else { Ok(Handle(handle)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn download(url: &str) -> io::Result<Vec<u8>> {
    let rest = url.strip_prefix("https://").ok_or_else(|| bad("the address must start with https://"))?;
    let (host, path) = rest.split_once('/').ok_or_else(|| bad("incomplete address"))?;
    let (host, port) = match host.split_once(':') {
        Some((host, port)) => (host, port.parse().map_err(bad)?),
        None => (host, 443),
    };
    unsafe {
        let session = Handle::new(WinHttpOpen(w!("Glide"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, None, None, 0))?;
        let connection = Handle::new(WinHttpConnect(session.0, &HSTRING::from(host), port, 0))?;
        let path = HSTRING::from(format!("/{path}"));
        let request =
            Handle::new(WinHttpOpenRequest(connection.0, w!("GET"), &path, PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE))?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
        let (mut status, mut size) = (0u32, 4u32);
        let what = WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER;
        WinHttpQueryHeaders(request.0, what, PCWSTR::null(), Some(&mut status as *mut _ as *mut _), &mut size, std::ptr::null_mut())?;
        if status != 200 {
            return Err(bad(format!("the server answered {status}")));
        }
        let (mut data, mut buffer) = (Vec::new(), vec![0u8; 1 << 16]);
        loop {
            let mut read = 0;
            WinHttpReadData(request.0, buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut read)?;
            if read == 0 {
                return Ok(data);
            }
            data.extend(&buffer[..read as usize]);
            if data.len() > LARGEST {
                return Err(bad("the update is too large"));
            }
        }
    }
}

// ---- applying without asking, through the service ----

/// The service did not take the update, so the user has to be asked after all.
static REFUSED: AtomicBool = AtomicBool::new(false);

/// Whether an administrator already gave Glide the rights to install updates by itself.
pub fn automatic() -> bool {
    settings::get().updates && !REFUSED.load(SeqCst) && install::installed() && service::exists()
}

fn quiet() -> bool {
    let mut last = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, ..Default::default() };
    let known = unsafe { GetLastInputInfo(&mut last) }.as_bool();
    let idle = unsafe { GetTickCount() }.wrapping_sub(last.dwTime);
    known && idle as u128 >= QUIET.as_millis() && !input::away() && !dnd::copying() && !files::moved_within(QUIET)
}

fn hand_over(port: u16) -> io::Result<()> {
    let folder = settings::dir();
    send(port, &std::fs::read(folder.join("update.exe"))?, &std::fs::read(folder.join("update.sig"))?)
}

fn send(port: u16, program: &[u8], signature: &[u8]) -> io::Result<()> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    for part in [signature, program] {
        stream.write_all(&(part.len() as u32).to_le_bytes())?;
        stream.write_all(part)?;
    }
    let mut taken = [0];
    stream.read_exact(&mut taken)?;
    if taken == [1] { Ok(()) } else { Err(bad("the service refused it, see service.log")) }
}

pub fn receiver() -> io::Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, RECEIVER))
}

/// Takes one update from `send` and passes it to `install`, which has to check it.
pub fn receive(mut stream: TcpStream, install: impl FnOnce(&[u8], &[u8]) -> io::Result<()>) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut part = |most: usize| -> io::Result<Vec<u8>> {
        let mut size = [0; 4];
        stream.read_exact(&mut size)?;
        let size = u32::from_le_bytes(size) as usize;
        if size > most {
            return Err(bad("the update is too large"));
        }
        let mut data = vec![0; size];
        stream.read_exact(&mut data)?;
        Ok(data)
    };
    let (signature, program) = (part(1024)?, part(LARGEST)?);
    let result = install(&program, &signature);
    let _ = stream.write_all(&[result.is_ok() as u8]);
    result
}

// ---- applying ----

/// Replaces this program by the waiting update and starts it.
pub fn apply() -> io::Result<()> {
    let update = settings::dir().join("update.exe");
    if install::installed() {
        install::run_elevated(&format!("--apply-update \"{}\"", update.display()))?;
    } else {
        install::apply_update(&update)?;
    }
    restart()
}

/// Starts the program file that took the place of this one.
fn restart() -> io::Result<()> {
    let mut arguments: Vec<String> = std::env::args().skip(1).filter(|a| a != "--background").collect();
    if let Some(i) = arguments.iter().position(|a| a == "--wait-for") {
        arguments.drain(i..(i + 2).min(arguments.len()));
    }
    let id = std::process::id().to_string();
    std::process::Command::new(std::env::current_exe()?).args(arguments).args(["--background", "--wait-for", &id]).spawn()?;
    input::quit();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signing::{hex, sign};
    use ed25519_dalek::SigningKey;

    #[test]
    fn only_what_was_signed_is_accepted() {
        let key = SigningKey::from_bytes(&[5; 32]);
        let public = hex(key.verifying_key().as_bytes());
        let signature = sign(b"program", "9.1.2", &key);
        assert_eq!(check(b"program", signature.as_bytes(), &public), Ok((9, 1, 2)));
        assert!(check(b"progran", signature.as_bytes(), &public).is_err());
        assert!(check(b"program", signature.replace("9.1.2", "9.1.3").as_bytes(), &public).is_err());
        assert!(check(b"program", sign(b"program", "9.1.2", &SigningKey::from_bytes(&[6; 32])).as_bytes(), &public).is_err());
        assert!(check(b"program", b"9.1.2\nzz", &public).is_err());
        // The key built into this program is not the one used here.
        assert!(verify(b"program", signature.as_bytes()).is_err());
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert!(parse_version("0.10.0") > parse_version("0.9.9"));
        for bad in ["", "1", "1.2", "1.2.3.4", "a.b.c", "1.2.99999"] {
            assert_eq!(parse_version(bad), None);
        }
        assert!(!claims_newer(b"0.0.1\nxx") && claims_newer(b"999.0.0\nxx"));
    }

    #[test]
    fn a_check_does_not_claim_more_than_it_knows() {
        assert!(verdict(Some("9.0.0".into()), false).contains("Update to 9.0.0"));
        assert!(verdict(None, true).contains("newest"));
        assert!(!verdict(None, false).contains("newest"));
    }

    #[test]
    fn a_paired_pc_hands_out_its_program() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                std::io::Read::read_exact(&mut stream, &mut [0]).unwrap();
                let _ = serve(stream, &[8; 32]);
            }
        });
        let own = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        assert!(ask(address, &[8; 32], "glide.exe").unwrap() == own);
        assert!(ask(address, &[8; 32], SIGNATURE_FILE).unwrap().is_empty());
        assert!(ask(address, &[8; 32], "glide.key").is_err());
        assert!(ask(address, &[9; 32], "glide.exe").is_err());
    }

    #[test]
    fn the_service_takes_only_what_passes_its_check() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let service = std::thread::spawn(move || {
            let next = |install: fn(&[u8], &[u8]) -> io::Result<()>| receive(listener.accept().unwrap().0, install).is_ok();
            let good = next(|program, signature| if (program, signature) == (&[7; 3_000_000], b"sig") { Ok(()) } else { Err(bad("differs")) });
            // The real check: signed with some other key, and then not an update at all.
            let forged = next(|p, s| verify_newer(p, s).map(drop).map_err(io::Error::other));
            (good, forged, next(|_, _| Ok(())))
        });
        assert!(send(port, &[7; 3_000_000], b"sig").is_ok());
        let forged = sign(b"program", "999.0.0", &SigningKey::from_bytes(&[5; 32]));
        assert!(send(port, b"program", forged.as_bytes()).is_err());
        TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap().write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(service.join().unwrap(), (true, false, false));
    }

    /// Needs the internet, so it only runs on request.
    #[test]
    #[ignore]
    fn downloads_over_https() {
        assert!(String::from_utf8_lossy(&download("https://example.com/").unwrap()).contains("Example Domain"));
        assert!(download("https://example.com/none/glide.sig").is_err());
        assert!(download("http://example.com/").is_err());
        assert!(download("https://expired.badssl.com/").is_err());
    }
}
