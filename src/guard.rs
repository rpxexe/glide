//! Controlling screens a normal program cannot touch: UAC prompts, administrator windows, and the
//! login screen.
//!
//! On the controlled PC a service (`service.rs`) listens here and passes input to an agent running
//! as SYSTEM on whichever desktop is showing. It has a key of its own that only administrators can
//! read. The normal group key would not do: every program of the user can read that one, and could
//! then approve its own administrator prompts.
//!
//! On the controlling PC, `route` picks the way for each event: through here while the other PC
//! shows a protected screen or runs no normal Glide, and through `link` otherwise.

use crate::core::{Area, Point, EDGES};
use crate::net::{self, bad, Edge, Key, Msg, Role};
use crate::motion::{self, Motion};
use crate::{input, install, link, log, settings};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Security::*;
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::System::Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::WindowsAndMessaging::*;

pub const PORT: u16 = 24811;
const PAIR_PORT: u16 = 24812;
const TIMEOUT: Duration = Duration::from_secs(4);

/// Controlling PC to service to agent.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Event {
    Ping,
    /// The cursor arrives at this side of the controlled screen.
    Enter { edge: Option<Edge>, frac: f32 },
    Release,
    Move { dx: i32, dy: i32 },
    Button { button: u8, down: bool },
    Wheel { delta: i32, horizontal: bool },
    Key { vk: u8, scan: u16, extended: bool, down: bool },
    /// Ctrl+Alt+Del.
    SecureAttention,
}

/// Agent to service to controlling PC.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Report {
    Ping,
    /// Whether a screen is showing that normal programs cannot control.
    Protected(bool),
    /// The cursor was pushed out through this side.
    Out { edge: Edge, frac: f32 },
}

// ---- controlling PC ----

#[derive(Clone, Copy, PartialEq)]
enum Way {
    None,
    Link,
    Guard,
}

struct Guard {
    tx: Sender<Event>,
    protected: bool,
    /// The side its cursor was last pushed out of, on the way to a third PC.
    pushed: Option<Edge>,
    /// Which way each held button and key went down, so its release follows.
    buttons: [Way; 5],
    keys: [Way; 256],
}

impl Guard {
    fn new(tx: Sender<Event>) -> Guard {
        Guard { tx, protected: false, pushed: None, buttons: [Way::None; 5], keys: [Way::None; 256] }
    }

    /// Sends `msg` if it belongs here. `linked` is whether a normal Glide runs over there too.
    fn route(&mut self, msg: &Msg, side: Option<Edge>, linked: bool) -> bool {
        let way = if self.protected || !linked { Way::Guard } else { Way::Link };
        fn held(slot: &mut Way, down: bool, way: Way) -> Way {
            let used = if *slot == Way::None { way } else { *slot };
            *slot = if down { used } else { Way::None };
            used
        }
        let (way, event) = match *msg {
            Msg::Enter { frac, .. } => {
                (self.buttons, self.keys) = ([Way::None; 5], [Way::None; 256]);
                if way == Way::Guard {
                    let _ = self.tx.send(Event::Enter { edge: side, frac });
                }
                return false;
            }
            Msg::Release => {
                let _ = self.tx.send(Event::Release);
                return false;
            }
            // A drag or selection stays with the program it began in.
            Msg::Move { dx, dy } => {
                let started = self.buttons.iter().copied().find(|b| *b != Way::None);
                (started.unwrap_or(way), Event::Move { dx, dy })
            }
            Msg::Button { button, down } => (held(&mut self.buttons[button as usize % 5], down, way), Event::Button { button, down }),
            Msg::Key { vk, scan, extended, down } => (held(&mut self.keys[vk as usize], down, way), Event::Key { vk, scan, extended, down }),
            Msg::Wheel { delta, horizontal } => (way, Event::Wheel { delta, horizontal }),
            Msg::SecureAttention => (Way::Guard, Event::SecureAttention),
            _ => return false,
        };
        way == Way::Guard && self.tx.send(event).is_ok()
    }
}

static GUARDS: Mutex<BTreeMap<String, Guard>> = Mutex::new(BTreeMap::new());

pub fn connected(peer: &str) -> bool {
    GUARDS.lock().unwrap().contains_key(peer)
}

pub fn peers() -> Vec<String> {
    GUARDS.lock().unwrap().keys().cloned().collect()
}

/// Takes `msg` if it has to go the protected way.
pub fn route(peer: &str, msg: &Msg) -> bool {
    let linked = link::connected(peer);
    let side = EDGES.into_iter().zip(settings::get().edges()).find(|(_, n)| *n == peer).map(|(e, _)| e.opposite());
    GUARDS.lock().unwrap().get_mut(peer).is_some_and(|g| {
        let side = match msg {
            // Coming back from a third PC. Without a known side it starts in the middle.
            Msg::Enter { from, .. } if *from != settings::my_name() => g.pushed,
            _ => side,
        };
        if let Msg::Hop { to, .. } = msg {
            g.pushed = Edge::named(to);
        }
        g.route(msg, side, linked)
    })
}

/// A PC that allows us to control its protected screens.
#[derive(Clone, PartialEq, Debug)]
struct Grant {
    name: String,
    key: Key,
    address: SocketAddr,
}

fn read_grants(text: &str) -> Vec<Grant> {
    let line = |l: &str| {
        let mut parts = l.splitn(3, ' ');
        let (key, address) = (link::parse_key(parts.next()?)?, parts.next()?.parse().ok()?);
        Some(Grant { name: parts.next()?.to_string(), key, address })
    };
    text.lines().filter_map(line).collect()
}

fn grants_file() -> std::path::PathBuf {
    settings::dir().join("protected.txt")
}

static GRANTS: Mutex<Vec<Grant>> = Mutex::new(Vec::new());

fn save_grant(grant: Grant) -> io::Result<()> {
    let mut grants = GRANTS.lock().unwrap();
    grants.retain(|g| g.name != grant.name);
    grants.push(grant);
    let text: String = grants.iter().map(|g| format!("{} {} {}\n", link::key_text(&g.key), g.address, g.name)).collect();
    let temporary = settings::dir().join("protected.tmp");
    std::fs::write(&temporary, text)?;
    std::fs::rename(temporary, grants_file())
}

/// Keeps a connection to every PC that granted us one.
pub fn start() {
    *GRANTS.lock().unwrap() = std::fs::read_to_string(grants_file()).map(|t| read_grants(&t)).unwrap_or_default();
    thread::spawn(|| {
        let dialing = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        loop {
            let grants = GRANTS.lock().unwrap().clone();
            for grant in grants {
                if connected(&grant.name) || !dialing.lock().unwrap().insert(grant.name.clone()) {
                    continue;
                }
                let dialing = dialing.clone();
                thread::spawn(move || {
                    let name = grant.name.clone();
                    let _ = control(grant);
                    dialing.lock().unwrap().remove(&name);
                });
            }
            thread::sleep(Duration::from_secs(3));
        }
    });
}

/// Tries the known address, where `link` sees that PC now, and its name on the network.
fn dial(grant: &Grant) -> io::Result<TcpStream> {
    let mut addresses = vec![grant.address];
    addresses.extend(link::address(&grant.name).map(|ip| SocketAddr::new(ip, grant.address.port())));
    if let Ok(found) = (grant.name.as_str(), grant.address.port()).to_socket_addrs() {
        addresses.extend(found.filter(SocketAddr::is_ipv4));
    }
    addresses.dedup();
    let mut last = bad("no address");
    for address in addresses {
        match TcpStream::connect_timeout(&address, Duration::from_secs(2)) {
            Ok(stream) => {
                if address != grant.address {
                    let _ = save_grant(Grant { address, ..grant.clone() });
                }
                return Ok(stream);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn control(grant: Grant) -> io::Result<()> {
    let stream = dial(&grant)?;
    let (mut conn, _) = net::connect(stream, &grant.key, &settings::my_name(), crate::random_u64(), Role::Control)
        .inspect_err(|e| log!("protected screens of {}: {e}", grant.name))?;
    let name = grant.name;
    let (tx, rx) = channel();
    let mut guard = Guard::new(tx);
    // Nothing goes this way before the first report, unless there is no other way.
    guard.protected = false;
    GUARDS.lock().unwrap().insert(name.clone(), guard);
    log!("protected screens of {name} can be controlled");
    thread::spawn(move || pump(conn.tx, rx, Event::Ping));
    while let Ok(report) = conn.rx.recv::<Report>() {
        match report {
            Report::Ping => {}
            Report::Protected(on) => {
                if let Some(guard) = GUARDS.lock().unwrap().get_mut(&name) {
                    guard.protected = on;
                }
                if !on {
                    input::resync(&name);
                }
            }
            Report::Out { edge, frac } => input::guard_out(&name, edge, frac),
        }
    }
    GUARDS.lock().unwrap().remove(&name);
    log!("protected screens of {name} are out of reach");
    if !link::connected(&name) {
        input::peer_lost(&name);
    }
    Ok(())
}

/// Sends what arrives in `rx`, and `ping` when there is nothing.
fn pump<T: Serialize>(mut tx: net::Sender, rx: Receiver<T>, ping: T) {
    loop {
        let sent = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(value) => tx.send(&value),
            Err(RecvTimeoutError::Timeout) => tx.send(&ping),
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if sent.is_err() {
            break;
        }
    }
    if let Ok(stream) = tx.stream() {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

/// Uses an 8-digit code shown by "Protected screens" on a connected PC. Returns its name.
pub fn join(code: &str) -> io::Result<String> {
    for name in link::peers() {
        let Some(ip) = link::address(&name) else { continue };
        let Ok(mut stream) = TcpStream::connect_timeout(&(ip, PAIR_PORT).into(), Duration::from_secs(2)) else { continue };
        stream.set_read_timeout(Some(TIMEOUT))?;
        let refused = |_| bad("The code was not accepted. Check it, or get a new one on the other PC.");
        let shared = link::agree(&mut stream, code, true).map_err(refused)?;
        let mut conn = net::handshake(stream, &shared, true).map_err(refused)?;
        conn.tx.send(&())?;
        let (key, port): (Key, u16) = conn.rx.recv().map_err(refused)?;
        save_grant(Grant { name: name.clone(), key, address: (ip, port).into() })?;
        return Ok(name);
    }
    Err(bad("No connected PC is showing an 8-digit code. Pair the PCs with a 6-digit code first."))
}

/// Hands `key` to one PC that knows `code`. Runs in the administrator window that shows the code.
pub fn offer(code: String, key: Key) -> io::Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", PAIR_PORT))?;
    // Few attempts per code, so guessing is hopeless.
    for stream in listener.incoming().take(3) {
        let hand_over = |mut stream: TcpStream| -> io::Result<()> {
            stream.set_read_timeout(Some(TIMEOUT))?;
            let shared = link::agree(&mut stream, &code, false)?;
            let mut conn = net::handshake(stream, &shared, false)?;
            // Reading first proves the other side knows the code.
            conn.rx.recv::<()>()?;
            conn.tx.send(&(key, PORT))
        };
        if stream.and_then(hand_over).is_ok() {
            return Ok(());
        }
    }
    Err(bad("too many wrong codes"))
}

// ---- controlled PC: service ----

/// The controlling PCs connected to the service, and the last state they were told.
#[derive(Default)]
pub struct Clients {
    protected: bool,
    list: Vec<(u64, Sender<Report>)>,
}

pub fn tell(clients: &Mutex<Clients>, report: Report) {
    let mut clients = clients.lock().unwrap();
    if let Report::Protected(on) = report {
        clients.protected = on;
    }
    for (_, tx) in &clients.list {
        let _ = tx.send(report.clone());
    }
}

/// Accepts controlling PCs and passes on what they send.
pub fn host(listener: TcpListener, key: Key, clients: Arc<Mutex<Clients>>, handle: impl Fn(Event) + Clone + Send + 'static) {
    for stream in listener.incoming().flatten() {
        let (clients, handle) = (clients.clone(), handle.clone());
        thread::spawn(move || {
            let from = stream.peer_addr().map_or(String::new(), |a| a.to_string());
            let (mut conn, hello) = match net::accept(stream, &key, "") {
                Ok(accepted) => accepted,
                Err(e) => return log!("rejected {from}: {e}"),
            };
            log!("{} connected from {from}", hello.name);
            let (tx, rx) = channel();
            let id = crate::random_u64();
            {
                let mut clients = clients.lock().unwrap();
                let _ = tx.send(Report::Protected(clients.protected));
                clients.list.push((id, tx));
            }
            thread::spawn(move || pump(conn.tx, rx, Report::Ping));
            while let Ok(event) = conn.rx.recv::<Event>() {
                if event != Event::Ping {
                    handle(event);
                }
            }
            clients.lock().unwrap().list.retain(|(i, _)| *i != id);
            handle(Event::Release);
            log!("{} disconnected", hello.name);
        });
    }
}

// ---- pipes between service and agent ----

pub fn write_pipe<T: Serialize>(pipe: &mut impl Write, value: &T) -> io::Result<()> {
    let data = postcard::to_stdvec(value).map_err(bad)?;
    pipe.write_all(&[&[data.len() as u8], &data[..]].concat())?;
    pipe.flush()
}

pub fn read_pipe<T: DeserializeOwned>(pipe: &mut impl Read) -> io::Result<T> {
    let mut length = [0u8];
    pipe.read_exact(&mut length)?;
    let mut data = vec![0u8; length[0] as usize];
    pipe.read_exact(&mut data)?;
    postcard::from_bytes(&data).map_err(bad)
}

// ---- controlled PC: agent ----

/// Decides what the agent does with an event; the effects go through `Hands`.
struct Agent<H: Hands> {
    hands: H,
    pos: Point,
    last_move: Option<Instant>,
    motion: Motion,
    buttons: [bool; 5],
    keys: [Option<(u16, bool)>; 256],
}

trait Hands {
    fn desktop(&self) -> Area;
    fn cursor(&self) -> Point;
    fn clamp(&self, at: Point) -> Point;
    fn warp(&mut self, at: Point);
    fn button(&mut self, button: usize, down: bool);
    fn wheel(&mut self, delta: i32, horizontal: bool);
    fn key(&mut self, vk: u8, scan: u16, extended: bool, down: bool);
    fn report(&mut self, report: Report);
}

impl<H: Hands> Agent<H> {
    fn new(hands: H) -> Self {
        Agent { hands, pos: (0, 0), last_move: None, motion: Motion::default(), buttons: [false; 5], keys: [None; 256] }
    }

    fn release(&mut self) {
        for button in 0..5 {
            if std::mem::take(&mut self.buttons[button]) {
                self.hands.button(button, false);
            }
        }
        for vk in 0..256 {
            if let Some((scan, extended)) = self.keys[vk].take() {
                self.hands.key(vk as u8, scan, extended, false);
            }
        }
    }

    fn go(&mut self, at: Point) {
        self.pos = self.hands.clamp(at);
        self.last_move = Some(Instant::now());
        self.hands.warp(self.pos);
    }

    /// Called every frame while the cursor is on its way.
    fn glide(&mut self) {
        if let Some(at) = self.motion.step(Instant::now()) {
            self.hands.warp(at);
        }
    }

    fn handle(&mut self, event: Event) {
        if !matches!(event, Event::Move { .. }) {
            if let Some(at) = self.motion.land() {
                self.hands.warp(at);
            }
        }
        match event {
            Event::Enter { edge, frac } => {
                let r = self.hands.desktop();
                self.go(edge.map_or(((r.left + r.right) / 2, (r.top + r.bottom) / 2), |e| e.point(r, frac)));
            }
            Event::Move { dx, dy } => {
                // Injection lags, so the position is tracked while moving and re-read after a pause.
                if self.last_move.is_none_or(|t| t.elapsed() > Duration::from_millis(200)) {
                    self.pos = self.hands.cursor();
                }
                let to = (self.pos.0.saturating_add(dx), self.pos.1.saturating_add(dy));
                let r = self.hands.desktop();
                if self.buttons.iter().all(|b| !b) {
                    if let Some(edge) = EDGES.into_iter().find(|e| e.crossed(r, to)) {
                        self.hands.report(Report::Out { edge, frac: edge.frac(r, to) });
                    }
                }
                self.pos = self.hands.clamp(to);
                let now = Instant::now();
                self.last_move = Some(now);
                if let Some(at) = self.motion.aim(now, self.hands.cursor(), self.pos) {
                    self.hands.warp(at);
                }
            }
            Event::Button { button, down } => {
                let button = button as usize;
                if button < 5 && (down || self.buttons[button]) {
                    self.buttons[button] = down;
                    self.hands.button(button, down);
                }
            }
            Event::Wheel { delta, horizontal } => self.hands.wheel(delta, horizontal),
            Event::Key { vk, scan, extended, down } => {
                if down || self.keys[vk as usize].is_some() {
                    self.keys[vk as usize] = down.then_some((scan, extended));
                    self.hands.key(vk, scan, extended, down);
                }
            }
            Event::Release => self.release(),
            Event::Ping | Event::SecureAttention => {}
        }
    }
}

struct RealHands;

impl Hands for RealHands {
    fn desktop(&self) -> Area {
        input::desktop()
    }
    fn cursor(&self) -> Point {
        input::cursor()
    }
    fn clamp(&self, at: Point) -> Point {
        input::clamp(at)
    }
    fn warp(&mut self, at: Point) {
        input::warp(at)
    }
    fn button(&mut self, button: usize, down: bool) {
        input::send_button(button, down)
    }
    fn wheel(&mut self, delta: i32, horizontal: bool) {
        input::send_wheel(delta, horizontal)
    }
    fn key(&mut self, vk: u8, scan: u16, extended: bool, down: bool) {
        input::send_key(vk, scan, extended, down)
    }
    fn report(&mut self, report: Report) {
        if write_pipe(&mut io::stdout(), &report).is_err() {
            std::process::exit(0); // The service is gone.
        }
    }
}

/// Moves this thread to the desktop that is showing. Returns its name.
unsafe fn follow_desktop(current: &mut (HDESK, String)) {
    let Ok(desktop) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0)) else {
        // Not allowed to open it, so it is certainly a protected one.
        current.1 = "unknown".into();
        return;
    };
    let mut name = [0u16; 64];
    let _ = GetUserObjectInformationW(HANDLE(desktop.0), UOI_NAME, Some(name.as_mut_ptr().cast()), 128, None);
    let name = String::from_utf16_lossy(&name).trim_end_matches('\0').to_string();
    if name == current.1 || SetThreadDesktop(desktop).is_err() {
        let _ = CloseDesktop(desktop);
        current.1 = name;
        return;
    }
    let old = std::mem::replace(current, (desktop, name));
    if !old.0.is_invalid() {
        let _ = CloseDesktop(old.0);
    }
}

/// The integrity level of the program that owns `window`; Windows blocks input from lower ones.
unsafe fn integrity(window: HWND) -> Option<u32> {
    let mut id = 0;
    GetWindowThreadProcessId(window, Some(&mut id));
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).ok()?;
    let mut token = HANDLE::default();
    let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
    let _ = CloseHandle(process);
    opened.ok()?;
    let (mut label, mut size) = ([0u64; 16], 0);
    let read = GetTokenInformation(token, TokenIntegrityLevel, Some(label.as_mut_ptr().cast()), 128, &mut size);
    let _ = CloseHandle(token);
    read.ok()?;
    let sid = (*(label.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
    Some(*GetSidSubAuthority(sid, *GetSidSubAuthorityCount(sid) as u32 - 1))
}

unsafe fn protected(desktop: &str) -> bool {
    if desktop != "Default" {
        return true;
    }
    // Compared with the taskbar, because everything is elevated when UAC is off.
    let normal = integrity(GetShellWindow()).unwrap_or(0x2000);
    let (x, y) = input::cursor();
    [GetForegroundWindow(), WindowFromPoint(POINT { x, y })].into_iter().any(|w| !w.is_invalid() && integrity(w).is_some_and(|i| i > normal))
}

/// Whether Windows hides input for `front` from the program that owns `own`.
pub fn above(front: HWND, own: HWND) -> bool {
    // A normal program may not even be allowed to ask about an administrator's.
    !front.is_invalid() && unsafe { integrity(front).is_none_or(|i| integrity(own).is_some_and(|o| i > o)) }
}

// ---- lending the focus ----

fn focus_message() -> u32 {
    unsafe { RegisterWindowMessageW(w!("GlideTakeFocus")) }
}

/// Asks the agent on this PC to move the focus from an administrator window to `window`. False
/// without an agent, which runs only where protected screens are allowed.
pub fn ask_focus(window: HWND) -> bool {
    unsafe {
        let agent = FindWindowW(w!("GlideFocus"), None);
        agent.is_ok_and(|a| PostMessageW(a, focus_message(), WPARAM(window.0 as usize), LPARAM(0)).is_ok())
    }
}

unsafe extern "system" fn focus_proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg != focus_message() {
        return DefWindowProcW(window, msg, wp, lp);
    }
    let to = HWND(wp.0 as *mut _);
    // Any program can send this. The worst it can do is move the focus to Glide's own window.
    let ours = input::program_of(to).is_some_and(|p| p.eq_ignore_ascii_case(&install::program().to_string_lossy()));
    if ours && !input::button_down() && protected("Default") {
        // Windows lets only the program with the latest input move the focus; this moves nothing.
        input::send_mouse(Default::default(), 0, 0, 0);
        let _ = SetForegroundWindow(to);
    }
    LRESULT(0)
}

fn lend_focus() -> windows::core::Result<()> {
    unsafe {
        let window = input::overlay_window(w!("GlideFocus"), focus_proc, WINDOW_EX_STYLE(0))?;
        // Messages from normal programs do not reach SYSTEM otherwise.
        ChangeWindowMessageFilterEx(window, focus_message(), MSGFLT_ALLOW, None)?;
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

/// Runs in the user's session as SYSTEM, started by the service, until the service goes away.
pub fn agent() {
    let (tx, rx) = channel();
    thread::spawn(move || {
        while let Ok(event) = read_pipe::<Event>(&mut io::stdin()) {
            let _ = tx.send(event);
        }
    });
    // A thread of its own: one with a window cannot follow the desktops.
    thread::spawn(lend_focus);
    let mut agent = Agent::new(RealHands);
    let mut desktop = (HDESK::default(), String::new());
    let (mut told, mut checked) = (None, None::<Instant>);
    loop {
        let event = rx.recv_timeout(if agent.motion.moving() { motion::FRAME } else { Duration::from_millis(50) });
        agent.glide();
        if checked.is_none_or(|t| t.elapsed() >= Duration::from_millis(50)) {
            checked = Some(Instant::now());
            unsafe { follow_desktop(&mut desktop) };
            let now = unsafe { protected(&desktop.1) };
            if told != Some(now) {
                if !now {
                    agent.release();
                }
                agent.hands.report(Report::Protected(now));
                told = Some(now);
            }
        }
        match event {
            Ok(event) => agent.handle(event),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return agent.release(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_round_trip() {
        let grant = Grant { name: "MY PC".into(), key: [7; 32], address: "10.0.0.5:24811".parse().unwrap() };
        let text = format!("{} {} {}\nrubbish\n", link::key_text(&grant.key), grant.address, grant.name);
        assert_eq!(read_grants(&text), [grant]);
    }

    #[test]
    fn events_take_the_protected_way_only_when_needed() {
        let (tx, rx) = channel();
        let mut guard = Guard::new(tx);
        let button = |down| Msg::Button { button: 0, down };
        let step = Msg::Move { dx: 1, dy: 0 };
        // Pressed in a normal window: the release goes there too, even if a prompt appeared.
        assert!(!guard.route(&button(true), None, true));
        guard.protected = true;
        assert!(!guard.route(&step, None, true));
        assert!(!guard.route(&button(false), None, true));
        assert!(guard.route(&step, None, true));
        assert!(guard.route(&button(true), None, true));
        guard.protected = false;
        assert!(guard.route(&button(false), None, true));
        assert!(!guard.route(&step, None, true));
        // No normal Glide over there, such as before anyone signed in.
        assert!(guard.route(&step, None, false));
        assert!(guard.route(&Msg::SecureAttention, None, true));
        assert!(!guard.route(&Msg::Ping, None, false));
        assert_eq!(rx.try_iter().count(), 5);
    }

    #[test]
    fn only_the_key_opens_the_service() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let clients = Arc::new(Mutex::new(Clients::default()));
        let (tx, events) = channel();
        let shared = clients.clone();
        thread::spawn(move || host(listener, [3; 32], shared, move |e| tx.send(e).unwrap()));
        let connect = |key| net::connect(TcpStream::connect(address).unwrap(), &key, "B", 1, Role::Control);
        assert!(connect([4; 32]).is_err());
        let (mut conn, _) = connect([3; 32]).unwrap();
        assert_eq!(conn.rx.recv::<Report>().unwrap(), Report::Protected(false));
        tell(&clients, Report::Protected(true));
        assert_eq!(conn.rx.recv::<Report>().unwrap(), Report::Protected(true));
        conn.tx.send(&Event::Move { dx: 3, dy: 4 }).unwrap();
        assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), Event::Move { dx: 3, dy: 4 });
        conn.tx.stream().unwrap().shutdown(Shutdown::Both).unwrap();
        // Whatever was held is let go when the controlling PC disappears.
        assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), Event::Release);
    }

    #[derive(Default)]
    struct Fake {
        at: Point,
        down: Vec<usize>,
        keys: Vec<u8>,
        reports: Vec<Report>,
    }

    impl Hands for Fake {
        fn desktop(&self) -> Area { Area { left: 0, top: 0, right: 1000, bottom: 1000 } }
        fn cursor(&self) -> Point { self.at }
        fn clamp(&self, (x, y): Point) -> Point { (x.clamp(0, 999), y.clamp(0, 999)) }
        fn warp(&mut self, at: Point) { self.at = at }
        fn button(&mut self, b: usize, down: bool) { if down { self.down.push(b) } else { self.down.retain(|d| *d != b) } }
        fn wheel(&mut self, _: i32, _: bool) {}
        fn key(&mut self, vk: u8, _: u16, _: bool, down: bool) { if down { self.keys.push(vk) } else { self.keys.retain(|k| *k != vk) } }
        fn report(&mut self, report: Report) { self.reports.push(report) }
    }

    #[test]
    fn agent_moves_reports_the_edge_and_lets_go() {
        let mut agent = Agent::new(Fake::default());
        agent.handle(Event::Enter { edge: Some(Edge::Left), frac: 0.5 });
        assert_eq!(agent.hands.at, (2, 500));
        agent.handle(Event::Move { dx: 100, dy: -100 });
        assert_eq!(agent.hands.at, (102, 400));
        agent.handle(Event::Button { button: 0, down: true });
        agent.handle(Event::Key { vk: 65, scan: 1, extended: false, down: true });
        agent.handle(Event::Move { dx: -500, dy: 0 });
        assert!(agent.hands.reports.is_empty(), "a held button keeps the cursor here");
        agent.handle(Event::Release);
        assert!(agent.hands.down.is_empty() && agent.hands.keys.is_empty());
        agent.handle(Event::Move { dx: -5, dy: 0 });
        assert_eq!(agent.hands.reports, [Report::Out { edge: Edge::Left, frac: 0.4 }]);
        agent.handle(Event::Button { button: 200, down: true });
    }
}
